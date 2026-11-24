use std::fs;
use std::os::unix::process::CommandExt;
use std::path::PathBuf;
use std::process::{Command, Stdio};

use anyhow::{Context, Result, ensure};

use crate::protocol::Identity;

pub(crate) struct Manager {
    mount: PathBuf,
    legacy: bool,
}

#[derive(PartialEq, Eq, Debug)]
pub(crate) enum Observation {
    Ended,
    Matching {
        main_pid: u32,
        stored: usize,
        stopping: bool,
    },
    Unknown(&'static str),
}

impl Manager {
    pub(crate) fn new() -> Result<Self> {
        let mounts = fs::read_to_string("/proc/self/mountinfo")?;
        let mut unified = None;
        let mut legacy = None;
        for line in mounts.lines() {
            let Some((left, right)) = line.split_once(" - ") else {
                continue;
            };
            let left: Vec<_> = left.split_whitespace().collect();
            let right: Vec<_> = right.split_whitespace().collect();
            if left.len() < 5 || right.len() < 3 || left[3] != "/" || left[4].contains('\\') {
                continue;
            }
            match right[0] {
                "cgroup" if right[2].split(',').any(|opt| opt == "name=systemd") => {
                    legacy = Some(PathBuf::from(left[4]))
                }
                "cgroup2"
                    if matches!(
                        left[4],
                        "/sys/fs/cgroup" | "/sys/fs/cgroup/unified" | "/sys/fs/cgroup/systemd"
                    ) =>
                {
                    unified = Some(PathBuf::from(left[4]))
                }
                _ => {}
            }
        }
        if let Some(mount) = unified {
            Ok(Self {
                mount,
                legacy: false,
            })
        } else {
            Ok(Self {
                mount: legacy.context("no usable systemd cgroup hierarchy")?,
                legacy: true,
            })
        }
    }

    pub(crate) fn identify(&self, peer: libc::ucred) -> Result<Identity> {
        ensure!(
            peer.uid != 0 && peer.pid > 0,
            "tasks must be submitted from a non-root systemd user service"
        );
        let groups = fs::read_to_string(format!("/proc/{}/cgroup", peer.pid))
            .context("reading worker cgroup")?;
        let group = groups
            .lines()
            .filter_map(|line| line.split_once(':'))
            .filter_map(|(_, rest)| rest.split_once(':'))
            .find(|(controller, _)| {
                if self.legacy {
                    controller.split(',').any(|c| c == "name=systemd")
                } else {
                    controller.is_empty()
                }
            })
            .map(|(_, path)| path)
            .context("worker has no systemd cgroup")?;
        let unit = group.rsplit('/').next().context("missing worker service")?;
        let suffix = unit
            .strip_prefix("npu-lock-")
            .and_then(|unit| unit.strip_suffix(".service"));
        ensure!(
            suffix.is_some_and(|suffix| (6..=32).contains(&suffix.len())
                && suffix.bytes().all(|ch| ch.is_ascii_alphanumeric())),
            "worker is not in a generated npu-lock user service"
        );
        ensure!(
            group.len() <= 512
                && group
                    .split('/')
                    .any(|part| part == format!("user@{}.service", peer.uid)),
            "worker is not in the submitting account's user manager"
        );
        let mut identity = Identity {
            uid: peer.uid,
            gid: peer.gid,
            unit: unit.into(),
            invocation: String::new(),
            group: group.into(),
        };
        let info = self.show(&identity)?;
        ensure!(
            info.get("Id") == Some(unit)
                && info.get("LoadState") == Some("loaded")
                && info.get("ActiveState") == Some("active")
                && info.get("ControlGroup") == Some(group)
                && info.number("MainPID") == Some(peer.pid as usize)
                && info.number("NFileDescriptorStore") == Some(0)
                && info.get("ExitType") == Some("cgroup")
                && info.get("KillMode") == Some("control-group")
                && info.get("Restart") == Some("no"),
            "worker service identity or settings could not be verified"
        );
        ensure!(
            matches!(self.populated(&identity), Ok(true)),
            "worker cgroup is no longer populated"
        );
        let invocation = info
            .get("InvocationID")
            .context("worker has no systemd invocation ID")?;
        ensure!(
            invocation.len() == 32
                && invocation.bytes().all(|b| b.is_ascii_hexdigit())
                && invocation.bytes().any(|b| b != b'0'),
            "invalid systemd invocation ID"
        );
        identity.invocation = invocation.to_ascii_lowercase();
        Ok(identity)
    }

    pub(crate) fn observe(&self, identity: &Identity) -> Observation {
        let info = match self.show(identity) {
            Ok(info) => info,
            Err(_) if matches!(self.populated(identity), Ok(false)) => {
                // A stopped user manager is normal after logout. Absence of both
                // cgroups is independent evidence that the invocation has ended.
                let manager = format!("user@{}.service", identity.uid);
                let parent = identity
                    .group
                    .split('/')
                    .skip(1)
                    .take_while(|part| *part != manager)
                    .chain(std::iter::once(manager.as_str()))
                    .collect::<PathBuf>();
                return if matches!(self.populated_path(parent), Ok(false)) {
                    Observation::Ended
                } else {
                    Observation::Unknown("user systemd manager query failed")
                };
            }
            Err(_) => return Observation::Unknown("user systemd manager query failed"),
        };
        let populated = self.populated(identity);
        if matches!(populated, Ok(false))
            && (info.get("LoadState") == Some("not-found")
                || matches!(info.get("ActiveState"), Some("inactive" | "failed"))
                    && info.number("NFileDescriptorStore") == Some(0))
        {
            return Observation::Ended;
        }
        if matches!(populated, Ok(true))
            && info.get("Id") == Some(&identity.unit)
            && info.get("InvocationID") == Some(&identity.invocation)
            && info.get("ControlGroup") == Some(&identity.group)
            && matches!(
                info.get("ActiveState"),
                Some("active" | "activating" | "deactivating" | "reloading")
            )
        {
            if let (Some(main_pid), Some(stored)) = (
                info.number("MainPID").and_then(|n| n.try_into().ok()),
                info.number("NFileDescriptorStore"),
            ) {
                return Observation::Matching {
                    main_pid,
                    stored,
                    stopping: info.get("ActiveState") == Some("deactivating"),
                };
            }
        }
        Observation::Unknown("systemd invocation or cgroup could not be verified")
    }

    pub(crate) fn stop(&self, identity: &Identity) -> Result<()> {
        ensure!(
            matches!(self.observe(identity), Observation::Matching { .. }),
            "task invocation changed; run status and preview again"
        );
        // This object path is keyed by the invocation, not by the unit's
        // reusable name. If it exits after validation, Stop fails instead
        // of applying to a different invocation.
        let path = invocation_path(&identity.invocation);
        let status = self
            .command(identity, "/usr/bin/busctl")
            .args([
                "--user",
                "call",
                "org.freedesktop.systemd1",
                &path,
                "org.freedesktop.systemd1.Unit",
                "Stop",
                "s",
                "replace",
            ])
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()?;
        ensure!(status.success(), "systemd rejected the stop request");
        Ok(())
    }

    fn command(&self, identity: &Identity, program: &str) -> Command {
        // Always contact the owning user manager as that user. Never execute
        // client-controlled code, environment, paths, or unit names as root.
        let mut cmd = Command::new("/usr/bin/timeout");
        cmd.args(["--kill-after=1s", "3s", program])
            .env_clear()
            .env("PATH", "/usr/bin:/bin")
            .env("LC_ALL", "C")
            .env("XDG_RUNTIME_DIR", format!("/run/user/{}", identity.uid))
            .env(
                "DBUS_SESSION_BUS_ADDRESS",
                format!("unix:path=/run/user/{}/bus", identity.uid),
            )
            .current_dir("/")
            .stdin(Stdio::null())
            .gid(identity.gid)
            .uid(identity.uid);
        cmd
    }

    fn show(&self, identity: &Identity) -> Result<Show> {
        let output = self.command(identity, "/usr/bin/systemctl").args(["--user", "--no-pager", "--no-ask-password", "show", "--all", "-p", "Id,LoadState,ActiveState,InvocationID,MainPID,ControlGroup,NFileDescriptorStore,ExitType,KillMode,Restart", &identity.unit]).output()?;
        ensure!(output.status.success(), "user systemd manager query failed");
        Ok(Show(String::from_utf8(output.stdout)?))
    }

    fn populated(&self, identity: &Identity) -> Result<bool> {
        self.populated_path(PathBuf::from(identity.group.trim_start_matches('/')))
    }

    fn populated_path(&self, relative: PathBuf) -> Result<bool> {
        ensure!(
            relative
                .components()
                .all(|part| matches!(part, std::path::Component::Normal(_))),
            "invalid cgroup path"
        );
        let dir = self.mount.join(relative);
        if self.legacy {
            return populated_v1(&dir);
        }
        match fs::read_to_string(dir.join("cgroup.events")) {
            Ok(events) => events
                .lines()
                .find_map(|line| match line {
                    "populated 0" => Some(false),
                    "populated 1" => Some(true),
                    _ => None,
                })
                .context("missing cgroup population status"),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(false),
            Err(error) => Err(error.into()),
        }
    }
}

fn populated_v1(dir: &std::path::Path) -> Result<bool> {
    let mut pending = vec![dir.to_owned()];
    let mut visited = 0;
    while let Some(dir) = pending.pop() {
        visited += 1;
        ensure!(visited <= 1024, "too many nested cgroups to verify");
        match fs::read_to_string(dir.join("cgroup.procs")) {
            Ok(pids) if !pids.trim().is_empty() => return Ok(true),
            Ok(_) => {}
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => continue,
            Err(error) => return Err(error.into()),
        }
        let children = match fs::read_dir(&dir) {
            Ok(children) => children,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => continue,
            Err(error) => return Err(error.into()),
        };
        for child in children {
            let child = child?;
            if child.file_type()?.is_dir() {
                pending.push(child.path());
            }
        }
    }
    Ok(false)
}

struct Show(String);

impl Show {
    fn get(&self, key: &str) -> Option<&str> {
        self.0
            .lines()
            .filter_map(|line| line.split_once('='))
            .find(|(name, _)| *name == key)
            .map(|(_, value)| value)
    }

    fn number(&self, key: &str) -> Option<usize> {
        self.get(key)?.parse().ok()
    }
}

// systemd escapes an initial digit as `_` followed by its hex ASCII value.
fn invocation_path(id: &str) -> String {
    let first = id.as_bytes()[0];
    if first.is_ascii_digit() {
        format!("/org/freedesktop/systemd1/unit/_{first:02x}{}", &id[1..])
    } else {
        format!("/org/freedesktop/systemd1/unit/{id}")
    }
}

#[cfg(test)]
mod tests {
    use super::invocation_path;

    #[test]
    fn invocation_path_matches_systemd_label_escaping() {
        assert_eq!(
            invocation_path("26d3d637444c44249da1478c5998ef9c"),
            "/org/freedesktop/systemd1/unit/_326d3d637444c44249da1478c5998ef9c"
        );
        assert_eq!(
            invocation_path("a6d3d637444c44249da1478c5998ef9c"),
            "/org/freedesktop/systemd1/unit/a6d3d637444c44249da1478c5998ef9c"
        );
    }
}
