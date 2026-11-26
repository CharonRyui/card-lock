use std::io::{ErrorKind, Read, Write};
use std::os::unix::net::UnixStream;
use std::process::Command;
use std::sync::atomic::{AtomicI32, Ordering::Relaxed};
use std::thread;
use std::time::{Duration, Instant};

use anyhow::{Context, Result, ensure};

use crate::client::{self, Acquisition};
use crate::protocol::Selection;
use crate::{BUSY, ERROR, Job, runner, ui};

static SIGNAL: AtomicI32 = AtomicI32::new(0);

pub(crate) fn run(job: &Job, wait: bool) -> Result<u8> {
    for signal in [libc::SIGINT, libc::SIGTERM, libc::SIGHUP] {
        // SAFETY: the handler performs only a lock-free atomic store.
        unsafe { signal_hook_registry::register(signal, move || SIGNAL.store(signal, Relaxed))? };
    }
    if !wait {
        if let Some(code) = interrupted() {
            return Ok(code);
        }
        return attempt(job, false).map(|(code, _)| code);
    }
    let mut last_wait = String::new();
    let mut last_warning: Option<Instant> = None;
    loop {
        if let Some(code) = interrupted() {
            return Ok(code);
        }
        let conflict = client::check(&job.request.selection)?;
        if let Some(code) = interrupted() {
            return Ok(code);
        }
        if let Some(conflict) = conflict {
            let reason = ui::wait_reason(&conflict);
            if reason != last_wait {
                let _ = writeln!(
                    std::io::stderr().lock(),
                    "card-lock: waiting for cards: {reason} (Ctrl+C to cancel)"
                );
                last_wait = reason;
            }
        } else {
            let (code, contended) = attempt(job, true)?;
            if !contended {
                return Ok(code);
            }
            if last_warning.is_none_or(|last| last.elapsed() >= Duration::from_secs(5)) {
                let _ = writeln!(
                    std::io::stderr().lock(),
                    "card-lock: warning: cards became unavailable before launch; continuing to wait"
                );
                last_warning = Some(Instant::now());
            }
        }
        thread::sleep(Duration::from_millis(fastrand::u64(850..=1150)));
    }
}

fn interrupted() -> Option<u8> {
    let signal = SIGNAL.load(Relaxed);
    (signal != 0).then_some(128 + signal as u8)
}

fn attempt(job: &Job, wait: bool) -> Result<(u8, bool)> {
    let (mut parent, mut child) = UnixStream::pair()?;
    // SAFETY: the CLI is single-threaded at this point. The daemon never
    // follows this path. The child exits without running inherited destructors.
    let pid = unsafe { libc::fork() };
    ensure!(
        pid >= 0,
        "starting task supervisor: {}",
        std::io::Error::last_os_error()
    );
    if pid == 0 {
        drop(parent);
        let code = supervise(job, &mut child, wait).unwrap_or_else(|error| {
            ui::error(&format!("{error:#}"));
            ERROR
        });
        // SAFETY: the supervisor has finished and owns no pending work.
        unsafe { libc::_exit(code.into()) };
    }
    drop(child);
    let mut terminating = false;
    let mut contended = false;
    let mut launch_decided = false;
    parent.set_nonblocking(true)?;
    let code = loop {
        match SIGNAL.load(Relaxed) {
            libc::SIGHUP => return Ok((129, false)),
            libc::SIGTERM if !terminating => {
                terminating = true;
                // SAFETY: this process owns the unreaped supervisor PID.
                unsafe { libc::kill(pid, libc::SIGTERM) };
            }
            _ => {}
        }
        if !launch_decided {
            let mut launch = [0];
            match parent.read(&mut launch) {
                Ok(1) if launch == *b"G" => {
                    let permit = if interrupted().is_none() { b"+" } else { b"-" };
                    // The supervisor may have exited while we decided.
                    let _ = parent.write_all(permit);
                    launch_decided = true;
                }
                Ok(1) if launch == *b"B" => {
                    launch_decided = true;
                    contended = true;
                }
                Ok(0) => launch_decided = true,
                Ok(_) => anyhow::bail!("invalid task supervisor response"),
                Err(error)
                    if matches!(error.kind(), ErrorKind::WouldBlock | ErrorKind::Interrupted) => {}
                Err(error) => return Err(error).context("reading task supervisor response"),
            }
        }
        let mut status = 0;
        // SAFETY: status is valid storage and pid is our child.
        let result = unsafe { libc::waitpid(pid, &mut status, libc::WNOHANG) };
        if result == pid {
            break if terminating {
                143
            } else if libc::WIFEXITED(status) {
                libc::WEXITSTATUS(status) as u8
            } else {
                128 + libc::WTERMSIG(status) as u8
            };
        }
        if result == -1 {
            let error = std::io::Error::last_os_error();
            if error.kind() != ErrorKind::Interrupted {
                return Err(error).context("waiting for task supervisor");
            }
        }
        thread::sleep(Duration::from_millis(25));
    };
    // If the supervisor exited just after our last nonblocking read, its
    // contention marker may still be buffered on the local socket.
    let mut outcome = [0; 1];
    if !launch_decided && code == BUSY {
        contended = parent.read(&mut outcome)? == 1 && outcome == *b"B";
    }
    Ok((code, contended && code == BUSY))
}

fn supervise(job: &Job, parent: &mut UnixStream, wait: bool) -> Result<u8> {
    let (devices, task_id) = match client::acquire(&job.request)? {
        Acquisition::Unavailable(conflict) => {
            if !wait {
                ui::conflict(&conflict, job.visibility_env.as_deref());
            }
            parent.write_all(b"B")?;
            return Ok(BUSY);
        }
        Acquisition::Granted { devices, task_id } => (devices, task_id),
    };
    if let Some(code) = interrupted() {
        return Ok(code);
    }
    parent.set_read_timeout(Some(Duration::from_secs(5)))?;
    parent
        .write_all(b"G")
        .context("confirming launch with foreground CLI")?;
    let mut permit = [0];
    parent
        .read_exact(&mut permit)
        .context("foreground CLI disconnected before launch")?;
    if permit != *b"+" || interrupted().is_some() {
        return Ok(interrupted().unwrap_or(130));
    }
    let mut command = Command::new(&job.argv[0]);
    command.args(&job.argv[1..]);
    for key in [
        "NOTIFY_SOCKET",
        "LISTEN_PID",
        "LISTEN_FDS",
        "LISTEN_FDNAMES",
    ] {
        command.env_remove(key);
    }
    let devices = crate::format_devices(&devices);
    if matches!(job.request.selection, Selection::Count { .. }) {
        if let Some(name) = &job.visibility_env {
            command.env(name, &devices);
        }
        command.env("CARD_LOCK_ALLOCATED_DEVICES", &devices);
    }
    if wait {
        let _ = writeln!(
            std::io::stderr().lock(),
            "card-lock: starting task {:?} on cards {devices}",
            job.request.name
        );
    }
    let mut stopping = false;
    runner::run(&mut command, || {
        if !stopping && SIGNAL.load(Relaxed) == libc::SIGTERM {
            stopping = true;
            if let Err(error) = client::stop(&task_id) {
                ui::error(&format!("could not stop task {task_id}: {error:#}"));
            }
        }
    })
}
