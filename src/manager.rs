use crate::cgroup;
use std::fs;
use std::io::Write;
use std::os::fd::{AsRawFd, OwnedFd};
use std::os::unix::fs::OpenOptionsExt;
use std::os::unix::net::UnixStream;
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::time::Duration;

use anyhow::{Context, Result, ensure};

use crate::protocol::{self, Identity};

pub(crate) struct Manager {
    mount: PathBuf,
    legacy: bool,
}

#[derive(PartialEq, Eq, Debug)]
pub(crate) enum Observation {
    Ended,
    Matching { stopping: bool },
    Unknown(&'static str),
}

pub(crate) struct Scope {
    pub(crate) identity: Identity,
    member: ScopeMember,
}

impl Scope {
    pub(crate) fn attachment(&self) -> Option<&fs::File> {
        match &self.member {
            ScopeMember::Native { .. } => None,
            ScopeMember::Pending { attachment, .. } => Some(attachment),
        }
    }
}

enum ScopeMember {
    Native {
        supervisor: protocol::PeerProcess,
        source: String,
        group: cgroup::Group,
    },
    Pending {
        pid: libc::pid_t,
        attachment: fs::File,
        _anchor: Anchor,
    },
}

struct Anchor(Child);
impl Drop for Anchor {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

fn valid_invocation(id: &str) -> bool {
    id.len() == 32 && id.bytes().all(|b| b.is_ascii_hexdigit()) && id.bytes().any(|b| b != b'0')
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

    pub(crate) fn prepare(
        &self,
        peer: libc::ucred,
        socket: &UnixStream,
        name: &str,
    ) -> Result<Scope> {
        ensure!(
            peer.uid != 0 && peer.pid > 0,
            "tasks must be submitted by a non-root user"
        );
        let mut identity = Identity {
            uid: peer.uid,
            gid: peer.gid,
            unit: format!("card-lock-{name}.scope"),
            invocation: String::new(),
            group: String::new(),
            native: None,
        };
        if !self.legacy {
            let supervisor = match protocol::PeerProcess::open(socket, peer)? {
                Some(process) => process,
                None => protocol::PeerProcess::challenged(socket, peer)?,
            };
            supervisor.verify()?;
            let source = self.read_group(&supervisor.read("cgroup")?)?;
            let parent = if source == "/" {
                self.mount.clone()
            } else {
                self.group_path(&source)?
            };
            identity.unit = format!("card-lock-{name}");
            identity.group = format!("{}/{}", source.trim_end_matches('/'), identity.unit);
            identity.invocation = fs::read_to_string("/proc/sys/kernel/random/uuid")?
                .trim()
                .replace('-', "");
            let group = cgroup::Group::create(&self.mount, &parent, &identity.unit)?;
            identity.native = Some(group.handle.clone());
            return Ok(Scope {
                identity,
                member: ScopeMember::Native {
                    supervisor,
                    source,
                    group,
                },
            });
        }

        let anchor = Anchor(
            self.user_command(&identity, Command::new("/usr/bin/systemd-run"))
                .args([
                    "--user",
                    "--scope",
                    "--quiet",
                    "--property=TimeoutStopSec=15s",
                ])
                .arg(format!("--unit={}", identity.unit))
                .args(["--", "/usr/bin/sleep", "35"])
                .stdout(Stdio::null())
                .spawn()
                .context("starting a temporary task scope")?,
        );

        self.await_scope(&mut identity, || self.process_group(anchor.0.id() as i32))?;
        let attachment = self.attachment(&identity)?;
        Ok(Scope {
            identity,
            member: ScopeMember::Pending {
                pid: peer.pid,
                attachment,
                _anchor: anchor,
            },
        })
    }

    pub(crate) fn attach_native(&self, scope: &Scope) -> Result<()> {
        if let ScopeMember::Native {
            supervisor,
            source,
            group,
        } = &scope.member
        {
            let mut procs = group.procs()?;
            supervisor.verify()?;
            ensure!(
                self.read_group(&supervisor.read("cgroup")?)? == *source,
                "supervisor source cgroup changed"
            );
            // The kernel takes a numeric PID, not a pidfd. Never retry this
            // write on another PID or attempt to kill/move a failed attachment.
            let pid = supervisor.pid().to_string();
            ensure!(
                procs.write(pid.as_bytes())? == pid.len(),
                "incomplete cgroup migration"
            );
        }
        Ok(())
    }

    fn await_scope(
        &self,
        identity: &mut Identity,
        member_group: impl Fn() -> Result<String>,
    ) -> Result<()> {
        let expected_parent = format!("user@{}.service", identity.uid);
        let deadline = std::time::Instant::now() + Duration::from_secs(3);
        while std::time::Instant::now() < deadline {
            let info = self.show(identity)?;
            if info.get("ActiveState") == Some("active") {
                let group = info.get("ControlGroup").context("missing task cgroup")?;
                ensure!(
                    info.get("Id") == Some(&identity.unit)
                        && info.get("KillMode") == Some("control-group")
                        && group.rsplit('/').next() == Some(&identity.unit)
                        && group.split('/').any(|part| part == expected_parent)
                        && member_group()? == group,
                    "task scope identity could not be verified"
                );
                identity.group = group.into();
                let invocation = info
                    .get("InvocationID")
                    .context("missing scope invocation")?;
                ensure!(valid_invocation(invocation), "invalid scope invocation");
                identity.invocation = invocation.to_ascii_lowercase();
                return Ok(());
            }
            std::thread::sleep(std::time::Duration::from_millis(25));
        }
        anyhow::bail!("task scope did not become active")
    }

    fn attachment(&self, identity: &Identity) -> Result<fs::File> {
        // Open with the submitter's credentials, not root's. In particular,
        // transferring this descriptor must not delegate any root-only access.
        let path = self.group_path(&identity.group)?.join("cgroup.procs");
        let (local, remote) = UnixStream::pair()?;
        local.set_read_timeout(Some(Duration::from_secs(5)))?;
        let exe = std::env::current_exe()?;
        let exe = exe.to_str().context("daemon executable is not UTF-8")?;
        let mut opener = self
            .command(identity, exe)
            .arg("__open-attachment")
            .arg(path)
            .stdin(Stdio::from(OwnedFd::from(remote)))
            .stdout(Stdio::null())
            .spawn()
            .context("starting unprivileged cgroup opener")?;
        let result = protocol::receive_fds(&local, 1);
        let status = opener.wait()?;
        ensure!(
            status.success(),
            "could not open task cgroup as the submitting user"
        );
        Ok(result?.pop().unwrap())
    }

    pub(crate) fn verify_member(&self, scope: &Scope) -> Result<()> {
        let identity = &scope.identity;
        ensure!(
            self.observe(identity) == Observation::Matching { stopping: false },
            "task scope changed before launch"
        );
        let group = match &scope.member {
            ScopeMember::Native { supervisor, .. } => {
                supervisor.verify()?;
                self.read_group(&supervisor.read("cgroup")?)?
            }
            ScopeMember::Pending { pid, .. } => self.process_group(*pid)?,
        };
        ensure!(
            group == identity.group,
            "supervisor did not join the task scope"
        );
        Ok(())
    }

    fn process_group(&self, pid: i32) -> Result<String> {
        self.read_group(&fs::read_to_string(format!("/proc/{pid}/cgroup"))?)
    }

    fn read_group(&self, groups: &str) -> Result<String> {
        if !self.legacy {
            // A malformed or ambiguous proc entry is not a source of authority
            // for creating a subgroup. In particular don't truncate at a newline.
            let mut unified = None;
            for line in groups.split_terminator('\n') {
                let (id, rest) = line
                    .split_once(':')
                    .context("malformed /proc cgroup entry")?;
                let (controllers, path) = rest
                    .split_once(':')
                    .context("malformed /proc cgroup entry")?;
                ensure!(
                    id.parse::<u32>().is_ok()
                        && path.starts_with('/')
                        && !path.contains(char::is_control),
                    "invalid /proc cgroup entry"
                );
                if controllers.is_empty() {
                    ensure!(
                        id == "0" && unified.replace(path).is_none(),
                        "ambiguous cgroup v2 entry"
                    );
                }
            }
            return Ok(unified.context("process has no cgroup v2 entry")?.into());
        }
        groups
            .lines()
            .filter_map(|line| line.split_once(':'))
            .filter_map(|(_, rest)| rest.split_once(':'))
            .find(|(controller, _)| controller.split(',').any(|c| c == "name=systemd"))
            .map(|(_, path)| path.to_owned())
            .context("process has no systemd cgroup")
    }

    pub(crate) fn observe(&self, identity: &Identity) -> Observation {
        if let Some(handle) = &identity.native {
            return cgroup::observe(&self.mount, handle);
        }
        let populated = self.populated_path(&identity.group);
        let info = match self.show(identity) {
            Ok(info) => info,
            Err(_) if matches!(populated, Ok(false)) => {
                let manager = format!("user@{}.service", identity.uid);
                let parent = identity
                    .group
                    .split('/')
                    .skip(1)
                    .take_while(|part| *part != manager)
                    .chain(std::iter::once(manager.as_str()))
                    .collect::<Vec<_>>()
                    .join("/");
                return if matches!(self.populated_path(&parent), Ok(false)) {
                    Observation::Ended
                } else {
                    Observation::Unknown("user systemd manager query failed")
                };
            }
            Err(_) => return Observation::Unknown("user systemd manager query failed"),
        };
        if matches!(populated, Ok(false))
            && (info.get("LoadState") == Some("not-found")
                || matches!(info.get("ActiveState"), Some("inactive" | "failed")))
        {
            return Observation::Ended;
        }
        if matches!(populated, Ok(true))
            && info.get("Id") == Some(&identity.unit)
            && info.get("InvocationID") == Some(&identity.invocation)
            && info.get("ControlGroup") == Some(&identity.group)
            && matches!(info.get("ActiveState"), Some("active" | "deactivating"))
        {
            return Observation::Matching {
                stopping: info.get("ActiveState") == Some("deactivating"),
            };
        }
        Observation::Unknown("systemd invocation or cgroup could not be verified")
    }

    pub(crate) fn reap(&self, identity: &Identity) -> Result<bool> {
        cgroup::reap(&self.mount, identity)
    }

    pub(crate) fn stop(&self, identity: &Identity) -> Result<()> {
        if let Some(handle) = &identity.native {
            return cgroup::stop(&self.mount, handle);
        }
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
        let mut cmd = Command::new("/usr/bin/timeout");
        cmd.args(["--kill-after=1s", "3s", program]);
        self.user_command(identity, cmd)
    }

    fn user_command(&self, identity: &Identity, mut cmd: Command) -> Command {
        // Always contact the owning user manager as that user. Never execute
        // client-controlled code, environment, paths, or unit names as root.
        cmd.env_clear()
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
        let output = self
            .command(identity, "/usr/bin/systemctl")
            .args([
                "--user",
                "--no-pager",
                "--no-ask-password",
                "show",
                "--all",
                "-p",
                "Id,LoadState,ActiveState,InvocationID,ControlGroup,KillMode",
                &identity.unit,
            ])
            .output()?;
        ensure!(output.status.success(), "user systemd manager query failed");
        Ok(Show(String::from_utf8(output.stdout)?))
    }

    fn group_path(&self, group: &str) -> Result<PathBuf> {
        let relative = std::path::Path::new(group.trim_start_matches('/'));
        ensure!(
            !relative.as_os_str().is_empty()
                && relative
                    .components()
                    .all(|part| matches!(part, std::path::Component::Normal(_))),
            "invalid cgroup path"
        );
        Ok(self.mount.join(relative))
    }

    fn populated_path(&self, group: &str) -> Result<bool> {
        let dir = self.group_path(group)?;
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

pub(crate) fn open_attachment(path: &Path) -> Result<()> {
    // SAFETY: stdin is the socket provided by the daemon; duplicate it so Rust
    // owns the copy, while the original standard descriptor remains untouched.
    use std::os::fd::BorrowedFd;
    let fd = unsafe { BorrowedFd::borrow_raw(0) }.try_clone_to_owned()?;
    let stream = UnixStream::from(fd);
    let file = fs::OpenOptions::new()
        .write(true)
        .custom_flags(libc::O_NOFOLLOW)
        .open(path)
        .context("opening task cgroup for self-attachment")?;
    protocol::send_fds(&stream, b"L", &[file.as_raw_fd()])?;
    Ok(())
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
    fn unified_source_is_unambiguous() {
        let manager = super::Manager {
            mount: "/sys/fs/cgroup".into(),
            legacy: false,
        };
        assert_eq!(manager.read_group("0::/source:a\n").unwrap(), "/source:a");
        assert!(manager.read_group("0::/source\ntruncated\n").is_err());
        assert!(manager.read_group("0::/a\n0::/b\n").is_err());
    }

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
