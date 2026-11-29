use std::fs::{self, File};
use std::io::{self, IsTerminal, Write};
use std::os::fd::{AsRawFd, FromRawFd};
use std::os::unix::fs::FileTypeExt;
use std::os::unix::net::UnixStream;
use std::time::Duration;

use anyhow::{Context, Result, bail, ensure};

use crate::protocol::{self, Conflict, Reply, Request, RunRequest, Selection};
use crate::ui;

fn connect() -> Result<UnixStream> {
    // SAFETY: the path is NUL-terminated and these flags do not take a mode.
    let path = std::ffi::CString::new(protocol::SOCKET)?;
    let fd = unsafe {
        libc::open(
            path.as_ptr(),
            libc::O_PATH | libc::O_NOFOLLOW | libc::O_CLOEXEC,
        )
    };
    if fd < 0 {
        return Err(io::Error::last_os_error()).context("opening card-lock.socket");
    }
    // SAFETY: open returned a new descriptor owned by this caller.
    let endpoint = unsafe { File::from_raw_fd(fd) };
    ensure!(
        endpoint.metadata()?.file_type().is_socket(),
        "card-lock endpoint is not a socket"
    );
    let stream = UnixStream::connect(format!("/proc/self/fd/{}", endpoint.as_raw_fd()))
        .context("connecting to card-lock.socket; check daemon and socket permissions")?;
    let peer = protocol::credentials(&stream)?;
    if peer.uid != 0 {
        let overflow: u32 = fs::read_to_string("/proc/sys/kernel/overflowuid")?
            .trim()
            .parse()?;
        ensure!(peer.uid == overflow, "card-lock peer is not root");
        // Root is unmapped in rootless Apptainer. Only accept the endpoint
        // explicitly supplied by the operator as an individual read-only bind.
        let mounts = fs::read_to_string("/proc/self/mountinfo")?;
        let mount_id = fs::read_to_string(format!("/proc/self/fdinfo/{}", endpoint.as_raw_fd()))?;
        let mount_id = mount_id
            .lines()
            .find_map(|line| line.strip_prefix("mnt_id:"))
            .context("missing socket mount ID")?
            .trim();
        ensure!(
            mounts.lines().any(|line| {
                let fields = line.split_whitespace().take(6).collect::<Vec<_>>();
                fields.len() == 6
                    && fields[0] == mount_id
                    && fields[4] == protocol::SOCKET
                    && fields[5].split(',').any(|flag| flag == "ro")
            }),
            "card-lock peer is not root; bind the host control socket read-only at {}",
            protocol::SOCKET
        );
    }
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

pub(crate) enum Acquisition {
    Granted { devices: Vec<u32>, task_id: String },
    Unavailable(Conflict),
}

pub(crate) fn acquire(request: &RunRequest) -> Result<Acquisition> {
    let stream = connect()?;
    protocol::write(&stream, &Request::Start(request.clone()))?;
    let mut response = reply(&stream)?;
    #[cfg(feature = "cgroup-v2")]
    if let Reply::Challenge(nonce) = response {
        (&stream).write_all(&nonce)?;
        response = reply(&stream)?;
    }
    #[cfg(not(feature = "cgroup-v2"))]
    if matches!(response, Reply::Attach) {
        let mut files = protocol::receive_fds(&stream, 1)?;
        // Zero means the writer itself, irrespective of PID namespace.
        files
            .pop()
            .unwrap()
            .write_all(b"0\n")
            .context("joining task cgroup")?;
        protocol::write(&stream, &Request::Attached)?;
        response = reply(&stream)?;
    }
    let (devices, task_id) = match response {
        Reply::Granted { devices, task_id } => (devices, task_id),
        Reply::Unavailable(conflict) => return Ok(Acquisition::Unavailable(conflict)),
        _ => bail!(
            "invalid task launch permit; check daemon and client versions and cgroup features"
        ),
    };
    crate::validate_devices(&devices)?;
    ensure!(
        devices.len() == request.selection.required()
            && devices.iter().all(|&id| request.selection.permits(id)),
        "daemon granted unexpected card IDs"
    );
    Ok(Acquisition::Granted { devices, task_id })
}

pub(crate) fn stop(task_id: &str) -> Result<()> {
    let stream = connect()?;
    protocol::write(&stream, &Request::StopTask(task_id.to_owned()))?;
    ensure!(
        matches!(reply(&stream)?, Reply::Stopping),
        "invalid stop acknowledgement"
    );
    Ok(())
}

pub(crate) fn check(selection: &Selection) -> Result<Option<Conflict>> {
    let stream = connect()?;
    protocol::write(&stream, &Request::Check(selection.clone()))?;
    match reply(&stream)? {
        Reply::Available => Ok(None),
        Reply::Unavailable(conflict) => Ok(Some(conflict)),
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
        "purge requires root; use sudo card-lock purge"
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
