use std::fs::{File, OpenOptions};
use std::io::{self, Read, Write};
use std::os::fd::AsRawFd;
use std::os::unix::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, ensure};
use chrono::{DateTime, SecondsFormat, Utc};
use serde::{Deserialize, Serialize};

use crate::Job;

const METADATA_LIMIT: u64 = 4096;

#[derive(Deserialize, Serialize)]
pub(crate) struct Owner {
    pub(crate) name: String,
    pub(crate) started: String,
    pub(crate) estimate: String,
}

pub(crate) enum Acquisition {
    Held(Vec<File>),
    Busy { card: u32, owner: Option<Owner> },
}

pub(crate) fn acquire(directory: &Path, job: &Job) -> Result<Acquisition> {
    ensure!(directory.is_absolute(), "lock directory must be absolute");
    // Serialize only bookkeeping (not lock lifetimes) so a contender never
    // reads old metadata during acquisition or observes a partial multi-card claim.
    let gate = open(directory.join("metadata.lock"), false)?;
    lock(&gate, libc::LOCK_EX).context("locking metadata gate")?;

    let mut acquired = Vec::with_capacity(job.devices.len());
    for &card in &job.devices {
        let file = open(directory.join(format!("npu-{card}.lock")), true)?;
        if !lock(&file, libc::LOCK_EX | libc::LOCK_NB)
            .with_context(|| format!("locking NPU {card}"))?
        {
            let mut data = Vec::new();
            let owner = match file.take(METADATA_LIMIT + 1).read_to_end(&mut data) {
                Ok(_) if data.len() as u64 <= METADATA_LIMIT => serde_json::from_slice(&data).ok(),
                _ => None,
            };
            return Ok(Acquisition::Busy { card, owner });
        }
        acquired.push(file);
    }

    let owner = Owner {
        name: job.name.clone(),
        started: DateTime::<Utc>::from(std::time::SystemTime::now())
            .to_rfc3339_opts(SecondsFormat::Secs, true),
        estimate: job.estimate.clone(),
    };
    let record = serde_json::to_vec(&owner)?;
    for (&card, file) in job.devices.iter().zip(&mut acquired) {
        file.set_len(0)
            .and_then(|_| file.write_all(&record))
            .with_context(|| format!("recording owner of NPU {card}"))?;
    }
    Ok(Acquisition::Held(acquired))
}

fn open(path: PathBuf, writable: bool) -> Result<File> {
    let file = OpenOptions::new()
        .read(true)
        .write(writable)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(&path)
        .with_context(|| {
            format!(
                "opening {}; ask the administrator to provision the shared lock files",
                path.display()
            )
        })?;
    ensure!(
        file.metadata()?.is_file(),
        "{} is not a regular file",
        path.display()
    );
    Ok(file)
}

fn lock(file: &File, flags: libc::c_int) -> io::Result<bool> {
    loop {
        // SAFETY: the descriptor belongs to a live File and flags are flock constants.
        if unsafe { libc::flock(file.as_raw_fd(), flags) } == 0 {
            return Ok(true);
        }
        let error = io::Error::last_os_error();
        match error.kind() {
            io::ErrorKind::Interrupted => continue,
            io::ErrorKind::WouldBlock if flags & libc::LOCK_NB != 0 => return Ok(false),
            _ => return Err(error),
        }
    }
}
