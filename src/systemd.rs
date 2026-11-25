use std::ffi::{OsStr, OsString};
use std::fs::{self, File};
use std::io::{self, Read, Write};
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
use std::os::linux::net::SocketAddrExt;
use std::os::unix::ffi::{OsStrExt, OsStringExt};
use std::os::unix::fs::MetadataExt;
use std::os::unix::net::{SocketAddr, UnixDatagram, UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicI32, Ordering};
use std::thread;
use std::time::{Duration, Instant};

use anyhow::{Context, Result, ensure};
use base64::{Engine, engine::general_purpose::URL_SAFE_NO_PAD};

use crate::{BUSY, ERROR, Job, client, protocol};
use protocol::send_fds;

const UNIT_ENV: &str = "NPU_LOCK_SYSTEMD_UNIT";
static STOP_SIGNAL: AtomicI32 = AtomicI32::new(0);

fn runtime_dir() -> Result<PathBuf> {
    if let Some(path) = std::env::var_os("XDG_RUNTIME_DIR").filter(|path| !path.is_empty()) {
        return Ok(PathBuf::from(path));
    }
    // SAFETY: geteuid has no arguments.
    let uid = unsafe { libc::geteuid() };
    let path = PathBuf::from(format!("/run/user/{uid}"));
    let meta = fs::symlink_metadata(&path).with_context(|| {
        format!(
            "{} is unavailable; an active systemd user manager is required",
            path.display()
        )
    })?;
    ensure!(
        meta.is_dir() && meta.uid() == uid && meta.mode() & 0o077 == 0,
        "{} is not a private runtime directory for UID {uid}",
        path.display()
    );
    Ok(path)
}

pub(crate) fn run(job: &Job, wait: bool) -> Result<u8> {
    let runtime = runtime_dir()?;
    for signal in [libc::SIGINT, libc::SIGTERM] {
        // SAFETY: the handler does only a lock-free atomic store and runs for
        // the lifetime of this process.
        unsafe {
            signal_hook_registry::register(signal, move || {
                STOP_SIGNAL.store(signal, Ordering::Relaxed)
            })?;
        }
    }
    let mut announced = false;
    loop {
        if let Some(code) = interrupted() {
            return Ok(code);
        }
        if !wait || client::available(&job.request.selection)? {
            if let Some(code) = interrupted() {
                return Ok(code);
            }
            if let Some(code) = launch(job, &runtime, wait)? {
                return Ok(code);
            }
        }
        if !announced {
            eprintln!("npu-lock: waiting for NPU cards (Ctrl+C to cancel)");
            announced = true;
        }
        let deadline = Instant::now() + Duration::from_millis(fastrand::u64(850..=1150));
        while Instant::now() < deadline && interrupted().is_none() {
            thread::sleep(Duration::from_millis(25));
        }
    }
}

fn interrupted() -> Option<u8> {
    let signal = STOP_SIGNAL.load(Ordering::Relaxed);
    (signal != 0).then_some(128 + signal as u8)
}

// None means a daemon allocation conflict before launch, not an exit status.
fn launch(job: &Job, runtime: &Path, wait: bool) -> Result<Option<u8>> {
    let mut spec = tempfile::Builder::new()
        .prefix("npu-lock-")
        .rand_bytes(16)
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

    let listener = if wait {
        let listener = UnixListener::bind_addr(&wait_address(&encoded)?)?;
        listener.set_nonblocking(true)?;
        Some(listener)
    } else {
        None
    };
    let mut launch = Command::new("/usr/bin/systemd-run");
    if crate::ui::color_disabled() {
        launch.arg("--setenv=NO_COLOR=1");
    }
    launch
        .env("XDG_RUNTIME_DIR", runtime)
        .args([
            "--user",
            "--quiet",
            "--wait",
            "--collect",
            "--pipe",
            "--pty",
        ])
        .arg(format!("--unit={unit}"))
        .arg(format!("--description=npu-lock: {}", job.request.name))
        .args([
            "--property=Type=exec",
            "--property=KillMode=control-group",
            "--property=Restart=no",
            "--property=TimeoutStopSec=15s",
            "--property=NotifyAccess=main",
        ])
        .arg(format!(
            "--property=FileDescriptorStoreMax={}",
            job.request.selection.required()
        ))
        .arg(format!("--setenv={UNIT_ENV}={unit}"))
        .arg("--")
        .arg(executable)
        .arg("__worker")
        .arg(encoded);
    if wait {
        launch.arg(std::process::id().to_string());
    }
    let mut launcher = launch
        .spawn()
        .context("starting systemd-run (requires systemd >= 249 and an active user manager)")?;

    let mut channel = None;
    let mut outcome = None;
    loop {
        if let Some(code) = interrupted() {
            stop(&unit, runtime);
            let _ = launcher.wait();
            return Ok(Some(code));
        }
        if let Some(listener) = listener.as_ref().filter(|_| outcome.is_none()) {
            match read_outcome(listener, &mut channel) {
                Ok(result) => outcome = result,
                Err(error) => {
                    stop(&unit, runtime);
                    let _ = launcher.wait();
                    return Err(error);
                }
            }
        }
        if let Some(status) = launcher.try_wait()? {
            let code = status
                .code()
                .and_then(|code| u8::try_from(code).ok())
                .unwrap_or(ERROR);
            return Ok(if outcome == Some(WaitOutcome::Contended) && code == BUSY {
                None
            } else {
                Some(code)
            });
        }
        thread::sleep(Duration::from_millis(25));
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
#[repr(u8)]
enum WaitOutcome {
    Contended = b'B',
    Launch = b'L',
}

fn wait_address(encoded: &str) -> Result<SocketAddr> {
    // The abstract socket disappears on close, even if the CLI is killed.
    let decoded = URL_SAFE_NO_PAD
        .decode(encoded)
        .context("decoding wait address")?;
    let spec = Path::new(OsStr::from_bytes(&decoded));
    let name = spec.file_name().context("missing wait address")?;
    Ok(SocketAddr::from_abstract_name(name.as_bytes())?)
}

fn read_outcome(
    listener: &UnixListener,
    channel: &mut Option<UnixStream>,
) -> Result<Option<WaitOutcome>> {
    if channel.is_none() {
        match listener.accept() {
            Ok((stream, _)) => {
                // SAFETY: geteuid takes no arguments.
                if protocol::credentials(&stream)?.uid != unsafe { libc::geteuid() } {
                    return Ok(None);
                }
                stream.set_nonblocking(true)?;
                *channel = Some(stream);
            }
            Err(error) if error.kind() == io::ErrorKind::WouldBlock => return Ok(None),
            Err(error) => return Err(error.into()),
        }
    }
    let mut stream = channel.as_ref().unwrap();
    let mut byte = [0];
    let outcome = match stream.read(&mut byte) {
        Ok(0) => {
            *channel = None;
            return Ok(None);
        }
        Ok(_) if byte[0] == WaitOutcome::Contended as u8 => WaitOutcome::Contended,
        Ok(_) if byte[0] == WaitOutcome::Launch as u8 => WaitOutcome::Launch,
        Ok(_) => anyhow::bail!("invalid worker wait outcome"),
        Err(error) if error.kind() == io::ErrorKind::WouldBlock => return Ok(None),
        Err(error) => return Err(error.into()),
    };
    // The command cannot start until the still-interested foreground CLI acks.
    if interrupted().is_some() {
        return Ok(None);
    }
    stream.write_all(b"+")?;
    *channel = None;
    Ok(Some(outcome))
}

pub(crate) struct Waiter(UnixStream);

impl Waiter {
    pub(crate) fn connect(spec: &OsStr, pid: Option<u32>) -> Result<Option<Self>> {
        let Some(pid) = pid else { return Ok(None) };
        let address = wait_address(spec.to_str().context("invalid wait address")?)?;
        let stream = UnixStream::connect_addr(&address).context("waiting client disconnected")?;
        let peer = protocol::credentials(&stream)?;
        // SAFETY: geteuid takes no arguments.
        ensure!(
            peer.pid as u32 == pid && peer.uid == unsafe { libc::geteuid() },
            "unexpected waiting client"
        );
        stream.set_read_timeout(Some(Duration::from_secs(5)))?;
        stream.set_write_timeout(Some(Duration::from_secs(5)))?;
        Ok(Some(Self(stream)))
    }

    fn report(mut self, outcome: WaitOutcome) -> Result<()> {
        self.0
            .write_all(&[outcome as u8])
            .context("waiting client disconnected")?;
        let mut ack = [0];
        self.0
            .read_exact(&mut ack)
            .context("waiting client disconnected")?;
        ensure!(&ack == b"+", "invalid acknowledgement from waiting client");
        Ok(())
    }

    pub(crate) fn unavailable(self) -> Result<()> {
        self.report(WaitOutcome::Contended)
    }

    pub(crate) fn allow_launch(self) -> Result<()> {
        self.report(WaitOutcome::Launch)
    }
}

fn stop(unit: &str, runtime: &Path) {
    // A terminal signal can arrive while systemd-run is submitting the unit.
    // Retry briefly if the manager did not have a unit to stop yet.
    for _ in 0..20 {
        if Command::new("/usr/bin/systemctl")
            .env("XDG_RUNTIME_DIR", runtime)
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
        let output = Command::new("/usr/bin/timeout")
            .env("XDG_RUNTIME_DIR", runtime_dir()?)
            .args([
                "--kill-after=1s",
                "3s",
                "/usr/bin/systemctl",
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
