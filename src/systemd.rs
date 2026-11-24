use std::ffi::{OsStr, OsString};
use std::fs::{self, File};
use std::io::{self, Write};
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd, RawFd};
use std::os::linux::net::SocketAddrExt;
use std::os::unix::ffi::{OsStrExt, OsStringExt};
use std::os::unix::net::{SocketAddr, UnixDatagram};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicI32, Ordering};
use std::thread;
use std::time::{Duration, Instant};

use anyhow::{Context, Result, ensure};
use base64::{Engine, engine::general_purpose::URL_SAFE_NO_PAD};

use crate::{ERROR, Job};

const UNIT_ENV: &str = "NPU_LOCK_SYSTEMD_UNIT";
static STOP_SIGNAL: AtomicI32 = AtomicI32::new(0);

pub(crate) fn run(job: &Job) -> Result<u8> {
    let runtime = std::env::var_os("XDG_RUNTIME_DIR")
        .context("XDG_RUNTIME_DIR is missing; an active systemd user manager is required")?;
    let mut spec = tempfile::Builder::new()
        .prefix("npu-lock-")
        .tempfile_in(runtime)
        .context("creating a private launch request")?;
    serde_json::to_writer(&mut spec, job)?;
    spec.flush()?;
    let unit = format!(
        "{}.service",
        spec.path().file_name().unwrap().to_string_lossy()
    );
    let executable = std::env::current_exe()?;
    // Only systemd-safe argument text is passed here, including on v250 whose
    // systemd-run cannot disable argument environment expansion. The request
    // preserves the caller's argv, environment and cwd byte for byte.
    let encoded = URL_SAFE_NO_PAD.encode(spec.path().as_os_str().as_bytes());

    for signal in [libc::SIGINT, libc::SIGTERM, libc::SIGHUP] {
        // SAFETY: the handler does only a lock-free atomic store and runs for
        // the lifetime of this process.
        unsafe {
            signal_hook_registry::register(signal, move || {
                STOP_SIGNAL.store(signal, Ordering::Relaxed)
            })?;
        }
    }
    let mut launcher = Command::new("systemd-run")
        .args([
            "--user",
            "--quiet",
            "--wait",
            "--collect",
            "--pipe",
            "--pty",
        ])
        .arg(format!("--unit={unit}"))
        .arg(format!("--description=npu-lock: {}", job.name))
        .args([
            "--property=Type=exec",
            "--property=ExitType=cgroup",
            "--property=KillMode=control-group",
            "--property=Restart=no",
            "--property=TimeoutStopSec=15s",
            "--property=NotifyAccess=main",
        ])
        .arg(format!(
            "--property=FileDescriptorStoreMax={}",
            job.devices.len()
        ))
        .arg(format!("--setenv={UNIT_ENV}={unit}"))
        .arg("--")
        .arg(executable)
        .arg("__worker")
        .arg(encoded)
        .spawn()
        .context("starting systemd-run (requires systemd >= 250 and an active user manager)")?;

    loop {
        let signal = STOP_SIGNAL.load(Ordering::Relaxed);
        if signal != 0 {
            stop(&unit);
            let _ = launcher.wait();
            return Ok(128 + signal as u8);
        }
        if let Some(status) = launcher.try_wait()? {
            return Ok(status
                .code()
                .and_then(|code| u8::try_from(code).ok())
                .unwrap_or(ERROR));
        }
        thread::sleep(Duration::from_millis(25));
    }
}

fn stop(unit: &str) {
    // A terminal signal can arrive while systemd-run is submitting the unit.
    // Retry briefly if the manager did not have a unit to stop yet.
    for _ in 0..20 {
        if Command::new("systemctl")
            .args(["--user", "stop", unit])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .is_ok_and(|status| status.success())
        {
            return;
        }
        thread::sleep(Duration::from_millis(50));
    }
    eprintln!(
        "npu-lock: could not stop {unit}; if it is still active, use `systemctl --user stop {unit}`"
    );
}

pub(crate) fn read_job(encoded: &OsStr) -> Result<Job> {
    let path = PathBuf::from(OsString::from_vec(
        URL_SAFE_NO_PAD
            .decode(encoded.as_bytes())
            .context("decoding launch request path")?,
    ));
    let file = File::open(&path).context("opening private launch request")?;
    fs::remove_file(&path).context("removing private launch request")?;
    serde_json::from_reader(file).context("reading private launch request")
}

pub(crate) struct Service {
    socket: UnixDatagram,
    unit: String,
}

impl Service {
    pub(crate) fn from_environment() -> Result<Self> {
        let path =
            std::env::var_os("NOTIFY_SOCKET").context("missing systemd notification socket")?;
        let address = if let Some(name) = path.as_bytes().strip_prefix(b"@") {
            SocketAddr::from_abstract_name(name)?
        } else {
            SocketAddr::from_pathname(Path::new(&path))?
        };
        let socket = UnixDatagram::unbound()?;
        socket
            .connect_addr(&address)
            .context("connecting to systemd notification socket")?;
        socket.set_write_timeout(Some(Duration::from_secs(5)))?;
        let unit = std::env::var(UNIT_ENV).context("missing systemd unit name")?;
        Ok(Self { socket, unit })
    }

    pub(crate) fn store_locks(&self, files: &[File]) -> Result<()> {
        let fds: Vec<_> = files.iter().map(AsRawFd::as_raw_fd).collect();
        send_fds(&self.socket, b"FDSTORE=1\nFDPOLL=0\nFDNAME=npu-lock", &fds)
            .context("sending lock descriptors to systemd")?;

        let mut pipe = [0; 2];
        // SAFETY: pipe is valid writable storage for two descriptors.
        if unsafe { libc::pipe2(pipe.as_mut_ptr(), libc::O_CLOEXEC) } == -1 {
            return Err(io::Error::last_os_error()).context("creating systemd barrier pipe");
        }
        // SAFETY: successful pipe2 returned two fresh owned descriptors.
        let (read_end, write_end) =
            unsafe { (OwnedFd::from_raw_fd(pipe[0]), OwnedFd::from_raw_fd(pipe[1])) };
        send_fds(&self.socket, b"BARRIER=1", &[write_end.as_raw_fd()])
            .context("sending systemd notification barrier")?;
        drop(write_end);
        wait_for_barrier(&read_end)?;

        // The barrier only acknowledges processing, not successful acceptance.
        let output = Command::new("systemctl")
            .args([
                "--user",
                "show",
                "-p",
                "NFileDescriptorStore",
                "--value",
                &self.unit,
            ])
            .output()
            .context("verifying that systemd holds every lock")?;
        let count = std::str::from_utf8(&output.stdout)?.trim().parse::<usize>();
        ensure!(
            output.status.success() && count.is_ok_and(|count| count == fds.len()),
            "systemd did not retain all {} lock descriptors; command not started",
            fds.len()
        );
        Ok(())
    }
}

fn wait_for_barrier(pipe: &OwnedFd) -> Result<()> {
    let deadline = Instant::now() + Duration::from_secs(5);
    let mut fd = libc::pollfd {
        fd: pipe.as_raw_fd(),
        events: libc::POLLHUP,
        revents: 0,
    };
    loop {
        let remaining = deadline.saturating_duration_since(Instant::now());
        // SAFETY: fd is a live pollfd for the duration of this call.
        match unsafe { libc::poll(&mut fd, 1, remaining.as_millis().try_into()?) } {
            0 => anyhow::bail!("systemd notification barrier timed out; command not started"),
            -1 => {
                let error = io::Error::last_os_error();
                if error.kind() != io::ErrorKind::Interrupted {
                    return Err(error).context("waiting for systemd notification barrier");
                }
            }
            _ => {
                ensure!(
                    fd.revents & libc::POLLHUP != 0,
                    "systemd notification barrier failed"
                );
                return Ok(());
            }
        }
    }
}

fn send_fds(socket: &UnixDatagram, message: &[u8], fds: &[RawFd]) -> io::Result<()> {
    let mut data = libc::iovec {
        iov_base: message.as_ptr().cast_mut().cast(),
        iov_len: message.len(),
    };
    let fd_bytes = std::mem::size_of_val(fds) as libc::c_uint;
    // SAFETY: the libc helpers compute ancillary buffer sizes for this payload.
    let capacity = unsafe { libc::CMSG_SPACE(fd_bytes) } as usize;
    let mut control = vec![0usize; capacity.div_ceil(std::mem::size_of::<usize>())];
    // SAFETY: a zeroed msghdr is valid; the populated pointers refer to live
    // buffers, and the aligned control buffer has CMSG_SPACE bytes available.
    let mut header: libc::msghdr = unsafe { std::mem::zeroed() };
    header.msg_iov = &mut data;
    header.msg_iovlen = 1;
    header.msg_control = control.as_mut_ptr().cast();
    header.msg_controllen = capacity as _;
    unsafe {
        let cmsg = libc::CMSG_FIRSTHDR(&header);
        (*cmsg).cmsg_len = libc::CMSG_LEN(fd_bytes) as _;
        (*cmsg).cmsg_level = libc::SOL_SOCKET;
        (*cmsg).cmsg_type = libc::SCM_RIGHTS;
        std::ptr::copy_nonoverlapping(
            fds.as_ptr().cast::<u8>(),
            libc::CMSG_DATA(cmsg),
            fd_bytes as usize,
        );
    }
    loop {
        // SAFETY: the buffers and descriptors referenced by header are live.
        let sent = unsafe { libc::sendmsg(socket.as_raw_fd(), &header, libc::MSG_NOSIGNAL) };
        if sent >= 0 {
            return if sent as usize == message.len() {
                Ok(())
            } else {
                Err(io::ErrorKind::WriteZero.into())
            };
        }
        let error = io::Error::last_os_error();
        if error.kind() != io::ErrorKind::Interrupted {
            return Err(error);
        }
    }
}
