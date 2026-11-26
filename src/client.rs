use std::fs::File;
use std::io::{self, IsTerminal, Write};
use std::os::unix::net::UnixStream;
use std::time::Duration;

use anyhow::{Context, Result, bail, ensure};

use crate::protocol::{self, Conflict, Reply, Request, RunRequest, Selection};
use crate::ui;

fn connect() -> Result<UnixStream> {
    let stream = UnixStream::connect(protocol::SOCKET)
        .context("connecting to npu-lock.socket; ask an administrator to check the daemon and socket permissions")?;
    // ensure!(
    //     protocol::credentials(&stream)?.uid == 0,
    //     "official socket is not owned by root"
    // );
    stream.set_read_timeout(Some(Duration::from_secs(25)))?;
    stream.set_write_timeout(Some(Duration::from_secs(5)))?;
    Ok(stream)
}

fn reply(stream: &UnixStream) -> Result<Reply> {
    match protocol::read(stream).context("reading daemon response")? {
        Reply::Error(error) => bail!("{error}"),
        reply => Ok(reply),
    }
}

pub(crate) struct Grant {
    stream: UnixStream,
    pub(crate) devices: Vec<u32>,
    pub(crate) files: Vec<File>,
}

impl Grant {
    pub(crate) fn ready(self) -> Result<()> {
        // The manager has its copies. Do not keep a descriptor in the command.
        drop(self.files);
        protocol::write(&self.stream, &Request::Ready)?;
        ensure!(
            matches!(reply(&self.stream)?, Reply::Ready),
            "invalid launch acknowledgement"
        );
        Ok(())
    }
}

pub(crate) enum Acquisition {
    Granted(Grant),
    Unavailable(Conflict),
}

pub(crate) fn acquire(request: RunRequest) -> Result<Acquisition> {
    let stream = connect()?;
    let selection = request.selection.clone();
    protocol::write(&stream, &Request::Acquire(request))?;
    match reply(&stream)? {
        Reply::Grant(devices) => {
            crate::validate_devices(&devices)?;
            ensure!(
                devices.len() == selection.required()
                    && devices.iter().all(|&id| selection.permits(id)),
                "daemon granted unexpected NPU IDs"
            );
            let files = protocol::receive_fds(&stream, devices.len())?;
            Ok(Acquisition::Granted(Grant {
                stream,
                devices,
                files,
            }))
        }
        Reply::Unavailable(conflict) => Ok(Acquisition::Unavailable(conflict)),
        _ => bail!("invalid lock response"),
    }
}

pub(crate) fn available(selection: &Selection) -> Result<bool> {
    let stream = connect()?;
    protocol::write(&stream, &Request::Check(selection.clone()))?;
    match reply(&stream)? {
        Reply::Available => Ok(true),
        Reply::Unavailable(_) => Ok(false),
        _ => bail!("invalid availability response"),
    }
}

pub(crate) fn status() -> Result<()> {
    let stream = connect()?;
    protocol::write(&stream, &Request::Status)?;
    let Reply::Status(cards) = reply(&stream)? else {
        bail!("invalid status response");
    };
    ui::status(&cards)?;
    Ok(())
}

pub(crate) fn purge(devices: Vec<u32>) -> Result<()> {
    // This is only a helpful error; the server independently checks SO_PEERCRED.
    ensure!(
        unsafe { libc::geteuid() } == 0,
        "purge requires root; use sudo npu-lock purge"
    );
    let stream = connect()?;
    stream.set_read_timeout(Some(Duration::from_secs(300)))?;
    protocol::write(&stream, &Request::Purge(devices))?;
    let Reply::Preview(tasks) = reply(&stream)? else {
        bail!("invalid purge preview");
    };
    if tasks.is_empty() {
        println!("No registered tasks to stop.");
        return Ok(());
    }
    ui::preview(&tasks)?;
    ensure!(
        io::stdin().is_terminal(),
        "purge confirmation requires an interactive terminal"
    );
    print!("Type 'yes' to stop the listed tasks: ");
    io::stdout().flush()?;
    let mut answer = String::new();
    io::stdin().read_line(&mut answer)?;
    let confirmed = answer.trim() == "yes";
    protocol::write(&stream, &Request::Confirm(confirmed))?;
    if !confirmed {
        println!("Cancelled. No tasks stopped.");
        return Ok(());
    }
    ensure!(
        matches!(reply(&stream)?, Reply::Stopping),
        "invalid purge response"
    );
    println!(
        "Stop requested. Cards remain unavailable until the workers exit and locks are released."
    );
    Ok(())
}
