use std::fs;
use std::io::Write;
use std::os::unix::net::UnixStream;

use anyhow::{Context, Result, ensure};

use super::{Manager, Observation, Scope};
use crate::cgroup;
use crate::protocol::{self, Identity};

pub(super) const MISSING_HIERARCHY: &str = "this build requires a supported cgroup v2 hierarchy";

pub(super) fn matches_mount(fs_type: &str, path: &str, _options: &str) -> bool {
    fs_type == "cgroup2"
        && matches!(
            path,
            "/sys/fs/cgroup" | "/sys/fs/cgroup/unified" | "/sys/fs/cgroup/systemd"
        )
}

pub(super) struct Member {
    supervisor: protocol::PeerProcess,
    source: String,
    group: cgroup::Group,
}

impl Manager {
    pub(super) fn prepare_scope(
        &self,
        peer: libc::ucred,
        socket: &UnixStream,
        name: &str,
    ) -> Result<Scope> {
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
        let unit = format!("card-lock-{name}");
        let invocation = fs::read_to_string("/proc/sys/kernel/random/uuid")?
            .trim()
            .replace('-', "");
        let group = cgroup::Group::create(&self.mount, &parent, &unit)?;
        let identity = Identity {
            uid: peer.uid,
            gid: peer.gid,
            group: format!("{}/{}", source.trim_end_matches('/'), unit),
            invocation,
            unit,
            native: Some(group.handle.clone()),
        };
        Ok(Scope {
            identity,
            member: Member {
                supervisor,
                source,
                group,
            },
        })
    }

    pub(crate) fn attach_native(&self, scope: &Scope) -> Result<()> {
        let Member {
            supervisor,
            source,
            group,
        } = &scope.member;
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
        Ok(())
    }

    pub(crate) fn verify_member(&self, scope: &Scope) -> Result<()> {
        let identity = &scope.identity;
        ensure!(
            self.observe(identity) == Observation::Matching { stopping: false },
            "task scope changed before launch"
        );
        let supervisor = &scope.member.supervisor;
        supervisor.verify()?;
        ensure!(
            self.read_group(&supervisor.read("cgroup")?)? == identity.group,
            "supervisor did not join the task scope"
        );
        Ok(())
    }

    fn read_group(&self, groups: &str) -> Result<String> {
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
        Ok(unified.context("process has no cgroup v2 entry")?.into())
    }

    pub(crate) fn observe(&self, identity: &Identity) -> Observation {
        match &identity.native {
            Some(handle) => cgroup::observe(&self.mount, handle),
            None => Observation::Unknown("task requires the cgroup-v1 build"),
        }
    }

    pub(crate) fn reap(&self, identity: &Identity) -> Result<bool> {
        cgroup::reap(&self.mount, identity)
    }

    pub(crate) fn stop(&self, identity: &Identity) -> Result<()> {
        let handle = identity
            .native
            .as_ref()
            .context("task requires the cgroup-v1 build")?;
        cgroup::stop(&self.mount, handle)
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn unified_source_is_unambiguous() {
        let manager = super::Manager {
            mount: "/sys/fs/cgroup".into(),
        };
        assert_eq!(manager.read_group("0::/source:a\n").unwrap(), "/source:a");
        assert!(manager.read_group("0::/source\ntruncated\n").is_err());
        assert!(manager.read_group("0::/a\n0::/b\n").is_err());
    }
}
