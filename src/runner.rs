use std::io;
use std::os::unix::process::ExitStatusExt;
use std::process::{Command, ExitStatus};

use anyhow::{Context, Result};

pub(crate) fn run(command: &mut Command, mut tick: impl FnMut()) -> Result<u8> {
    // SAFETY: PR_SET_CHILD_SUBREAPER takes a flag and no pointers. The flag
    // applies to this dedicated service process, not to the user command.
    if unsafe { libc::prctl(libc::PR_SET_CHILD_SUBREAPER, 1, 0, 0, 0) } == -1 {
        return Err(io::Error::last_os_error()).context("setting up task supervision");
    }
    for signal in [libc::SIGINT, libc::SIGQUIT, libc::SIGHUP] {
        // SAFETY: the handler does nothing. Unlike an ignored disposition,
        // a caught signal is reset on exec so the command gets normal TTY
        // signals. A terminal signal must not end the supervisor itself.
        unsafe { signal_hook_registry::register(signal, || {})? };
    }

    let child = match command.spawn() {
        Ok(child) => child,
        Err(error) => {
            eprintln!(
                "card-lock: cannot execute {:?}: {error}",
                command.get_program()
            );
            return Ok(if error.kind() == io::ErrorKind::NotFound {
                127
            } else {
                126
            });
        }
    };
    let main_pid = child.id() as libc::pid_t;
    // waitpid below owns reaping. Dropping std::process::Child does not wait.
    drop(child);
    let mut main_status = None;
    loop {
        tick();
        let mut raw = 0;
        // SAFETY: raw is valid writable storage. All children belong to this
        // dedicated supervisor, including detached orphans adopted by Linux.
        let pid = unsafe { libc::waitpid(-1, &mut raw, libc::__WALL | libc::WNOHANG) };
        if pid > 0 {
            if pid == main_pid
                && main_status.is_none()
                && (libc::WIFEXITED(raw) || libc::WIFSIGNALED(raw))
            {
                main_status = Some(ExitStatus::from_raw(raw));
            }
            continue;
        }
        if pid == 0 {
            std::thread::sleep(std::time::Duration::from_millis(25));
            continue;
        }
        let error = io::Error::last_os_error();
        match error.raw_os_error() {
            Some(libc::EINTR) => continue,
            Some(libc::ECHILD) => break,
            _ => return Err(error).context("waiting for task descendants"),
        }
    }

    let status = main_status.context("task exited without a wait status")?;
    status
        .code()
        .or_else(|| status.signal().map(|sig| 128 + sig))
        .and_then(|code| u8::try_from(code).ok())
        .context("invalid task exit status")
}
