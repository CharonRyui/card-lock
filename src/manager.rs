use std::fs;
use std::os::unix::net::UnixStream;
use std::path::PathBuf;

use anyhow::{Context, Result, ensure};

use crate::protocol::Identity;

// main.rs enforces exactly one feature; there is no runtime backend selection.
#[cfg_attr(feature = "cgroup-v2", path = "manager/v2.rs")]
#[cfg_attr(not(feature = "cgroup-v2"), path = "manager/v1.rs")]
mod backend;

#[cfg(not(feature = "cgroup-v2"))]
pub(crate) use backend::open_attachment;

pub(crate) struct Manager {
    mount: PathBuf,
}

#[derive(PartialEq, Eq, Debug)]
pub(crate) enum Observation {
    Ended,
    Matching { stopping: bool },
    Unknown(&'static str),
}

pub(crate) struct Scope {
    pub(crate) identity: Identity,
    member: backend::Member,
}

impl Manager {
    pub(crate) fn new() -> Result<Self> {
        let mounts = fs::read_to_string("/proc/self/mountinfo")?;
        let mount = mounts
            .lines()
            .filter_map(|line| {
                let (left, right) = line.split_once(" - ")?;
                let left: Vec<_> = left.split_whitespace().collect();
                let right: Vec<_> = right.split_whitespace().collect();
                if left.len() < 5 || right.len() < 3 || left[3] != "/" || left[4].contains('\\') {
                    return None;
                }
                backend::matches_mount(right[0], left[4], right[2]).then_some(left[4])
            })
            .next_back()
            .context(backend::MISSING_HIERARCHY)?;
        Ok(Self {
            mount: PathBuf::from(mount),
        })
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
        self.prepare_scope(peer, socket, name)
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
}
