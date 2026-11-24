use std::fs::{self, File, OpenOptions};
use std::io;
use std::os::fd::AsRawFd;
use std::os::unix::fs::{MetadataExt, OpenOptionsExt, PermissionsExt};
use std::path::Path;

use anyhow::{Context, Result, ensure};

pub(crate) fn check_directory(path: &Path) -> Result<()> {
    let meta = fs::symlink_metadata(path).with_context(|| format!("opening {}", path.display()))?;
    // SAFETY: geteuid takes no arguments.
    ensure!(
        meta.is_dir()
            && meta.uid() == unsafe { libc::geteuid() }
            && meta.permissions().mode() & 0o022 == 0,
        "{} must be owned by the daemon and not writable by other users",
        path.display()
    );
    Ok(())
}

pub(crate) fn lock(path: &Path, create: bool) -> Result<Option<File>> {
    let file = OpenOptions::new()
        .read(true)
        .write(true)
        .create(create)
        .mode(0o600)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(path)
        .with_context(|| format!("opening {}", path.display()))?;
    let meta = file.metadata()?;
    // SAFETY: geteuid takes no arguments.
    ensure!(
        meta.is_file()
            && meta.uid() == unsafe { libc::geteuid() }
            && meta.permissions().mode() & 0o077 == 0,
        "{} must be a private daemon-owned regular file",
        path.display()
    );
    loop {
        // SAFETY: the descriptor belongs to a live File.
        if unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) } == 0 {
            return Ok(Some(file));
        }
        let error = io::Error::last_os_error();
        match error.kind() {
            io::ErrorKind::Interrupted => continue,
            io::ErrorKind::WouldBlock => return Ok(None),
            _ => return Err(error).with_context(|| format!("locking {}", path.display())),
        }
    }
}
