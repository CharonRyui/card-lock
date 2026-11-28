//! Native cgroup v2 jobs. Paths are for display; a kernfs file handle identifies
//! the actual directory, including after a rename or daemon restart. All writes
//! use a pinned directory fd, never a re-resolved job path.
use std::ffi::{CStr, CString};
use std::fs::{self, File};
use std::io::{self, Read, Write};
use std::os::fd::{AsRawFd, FromRawFd};
use std::os::unix::fs::MetadataExt;
use std::path::Path;

use anyhow::{Context, Result, ensure};
use serde::{Deserialize, Serialize};

use crate::manager::Observation;
use crate::protocol::Identity;

// kernfs encodes its 64-bit node ID in two u32 words. The header and trailing
// bytes must be contiguous to pass a variable-length Linux struct file_handle.
#[repr(C)]
struct RawHandle {
    len: u32,
    kind: i32,
    bytes: [u8; 8],
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub(crate) struct Handle {
    kind: i32,
    bytes: [u8; 8],
}

impl Handle {
    fn capture(dir: &File) -> Result<Self> {
        let mut raw = RawHandle {
            len: 8,
            kind: 0,
            bytes: [0; 8],
        };
        let mut mount_id = 0;
        // SAFETY: raw provides space for the header and the advertised payload.
        if unsafe {
            libc::name_to_handle_at(
                dir.as_raw_fd(),
                c"".as_ptr(),
                (&mut raw as *mut RawHandle).cast(),
                &mut mount_id,
                libc::AT_EMPTY_PATH,
            )
        } < 0
        {
            return Err(io::Error::last_os_error()).context("obtaining task cgroup identity");
        }
        ensure!(raw.len == 8, "unexpected cgroup file handle");
        Ok(Self {
            kind: raw.kind,
            bytes: raw.bytes,
        })
    }

    fn open(&self, mount: &Path) -> io::Result<Option<File>> {
        let mount = File::open(mount)?;
        let mut raw = RawHandle {
            len: 8,
            kind: self.kind,
            bytes: self.bytes,
        };
        let fd = unsafe {
            libc::open_by_handle_at(
                mount.as_raw_fd(),
                (&mut raw as *mut RawHandle).cast(),
                libc::O_RDONLY | libc::O_DIRECTORY | libc::O_CLOEXEC,
            )
        };
        if fd < 0 {
            let error = io::Error::last_os_error();
            return if error.raw_os_error() == Some(libc::ESTALE) {
                Ok(None)
            } else {
                Err(error)
            };
        }
        Ok(Some(unsafe { File::from_raw_fd(fd) }))
    }
}

fn open_at(dir: &File, name: &CStr, flags: i32) -> io::Result<File> {
    let fd = unsafe {
        libc::openat(
            dir.as_raw_fd(),
            name.as_ptr(),
            flags | libc::O_CLOEXEC | libc::O_NOFOLLOW,
        )
    };
    if fd < 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(unsafe { File::from_raw_fd(fd) })
}

pub(crate) struct Group {
    dir: File,
    pub(crate) handle: Handle,
}

impl Group {
    pub(crate) fn create(mount: &Path, parent: &Path, name: &str) -> Result<Self> {
        let parent = File::open(parent)
            .with_context(|| format!("opening source cgroup {}", parent.display()))?;
        let name = CString::new(name)?;
        if unsafe { libc::mkdirat(parent.as_raw_fd(), name.as_ptr(), 0o755) } < 0 {
            return Err(io::Error::last_os_error())
                .context("creating task subgroup in source cgroup");
        }
        let group = (|| {
            let dir = open_at(&parent, &name, libc::O_RDONLY | libc::O_DIRECTORY)?;
            let meta = dir.metadata()?;
            ensure!(
                meta.uid() == 0 && meta.mode() & 0o022 == 0 && !populated(&dir)?,
                "new task cgroup is not an empty daemon-owned directory"
            );
            let handle = Handle::capture(&dir)?;
            // Verify host capabilities and exportfs support before moving any process.
            let reopened = handle
                .open(mount)
                .context("reopening task cgroup by kernel handle")?
                .context("new task cgroup disappeared")?;
            ensure!(
                Handle::capture(&reopened)? == handle,
                "new task cgroup identity mismatch"
            );
            Ok(Self { dir, handle })
        })();
        if group.is_err() {
            unsafe { libc::unlinkat(parent.as_raw_fd(), name.as_ptr(), libc::AT_REMOVEDIR) };
        }
        group
    }

    pub(crate) fn procs(&self) -> io::Result<File> {
        open_at(&self.dir, c"cgroup.procs", libc::O_WRONLY)
    }
}

fn populated(dir: &File) -> Result<bool> {
    let mut events = String::new();
    open_at(dir, c"cgroup.events", libc::O_RDONLY)?.read_to_string(&mut events)?;
    events
        .lines()
        .find_map(|line| match line {
            "populated 1" => Some(true),
            "populated 0" => Some(false),
            _ => None,
        })
        .context("missing cgroup population status")
}

pub(crate) fn observe(mount: &Path, handle: &Handle) -> Observation {
    match handle.open(mount) {
        Ok(None) => Observation::Ended,
        Ok(Some(dir)) => match populated(&dir) {
            Ok(false) => Observation::Ended,
            Ok(true) => Observation::Matching { stopping: false },
            Err(_) => Observation::Unknown("cannot read task cgroup population"),
        },
        Err(_) => Observation::Unknown("cannot reopen registered task cgroup"),
    }
}

pub(crate) fn stop(mount: &Path, handle: &Handle) -> Result<()> {
    let dir = handle
        .open(mount)?
        .context("registered task cgroup disappeared")?;
    open_at(&dir, c"cgroup.kill", libc::O_WRONLY)
        .context("opening cgroup.kill (requires kernel support)")?
        .write_all(b"1")?;
    Ok(())
}

// Only called for jobs without a launch permit or jobs confirmed ended. Never
// kill or move members. rmdir also enforces emptiness in the kernel.
pub(crate) fn reap(mount: &Path, identity: &Identity) -> Result<bool> {
    let handle = identity
        .native
        .as_ref()
        .context("missing native group identity")?;
    let Some(dir) = handle.open(mount)? else {
        return Ok(true);
    };
    if populated(&dir)? {
        return Ok(false);
    }
    let path = fs::read_link(format!("/proc/self/fd/{}", dir.as_raw_fd()))?;
    ensure!(
        path.starts_with(mount)
            && path.file_name().and_then(|v| v.to_str()) == Some(&identity.unit),
        "task cgroup path changed; leaving untouched"
    );
    ensure!(
        Handle::capture(&File::open(&path)?)? == *handle,
        "task cgroup identity changed"
    );
    match fs::remove_dir(path) {
        Ok(()) => Ok(true),
        Err(e) if matches!(e.raw_os_error(), Some(libc::EBUSY | libc::ENOTEMPTY)) => Ok(false),
        Err(e) => Err(e.into()),
    }
}
