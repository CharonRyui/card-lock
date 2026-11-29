#[cfg(feature = "cgroup-v2")]
mod cgroup;
mod cli;
mod client;
mod daemon;
mod locks;
mod manager;
mod protocol;
mod registry;
mod runner;
mod submit;
mod ui;

use std::ffi::OsString;
use std::process::ExitCode;

use anyhow::{Context, Result, bail, ensure};

use cli::{Action, Cli};

use protocol::{MAX_CARDS, RunRequest, Task};

#[cfg(all(feature = "cgroup-v1", feature = "cgroup-v2"))]
compile_error!("features cgroup-v1 and cgroup-v2 are mutually exclusive");
#[cfg(not(any(feature = "cgroup-v1", feature = "cgroup-v2")))]
compile_error!("enable one of the cgroup-v1 or cgroup-v2 features");

const ERROR: u8 = 125;
const BUSY: u8 = 75;

struct Job {
    request: RunRequest,
    argv: Vec<OsString>,
    visibility_env: Option<String>,
}

fn main() -> ExitCode {
    let cli = match Cli::parse_args() {
        Ok(cli) => cli,
        Err(error) => {
            let code = if error.use_stderr() { ERROR } else { 0 };
            let _ = error.print();
            return ExitCode::from(code);
        }
    };
    match entry(cli.command) {
        Ok(code) => ExitCode::from(code),
        Err(error) => {
            ui::error(&format!("{error:#}"));
            ExitCode::from(ERROR)
        }
    }
}

fn entry(action: Action) -> Result<u8> {
    match action {
        Action::Run(args) => {
            let wait = args.wait;
            let job = args.into_job()?;
            ensure!(
                unsafe { libc::geteuid() } != 0,
                "run as the submitting user, not root"
            );
            submit::run(&job, wait)
        }
        Action::Status => {
            client::status()?;
            Ok(0)
        }
        Action::Purge { devices } => {
            client::purge(devices.0)?;
            Ok(0)
        }
        Action::Daemon => {
            daemon::run()?;
            Ok(0)
        }
        #[cfg(not(feature = "cgroup-v2"))]
        Action::OpenAttachment { path } => {
            ensure!(
                unsafe { libc::geteuid() } != 0,
                "attachment opener must not run as root"
            );
            manager::open_attachment(&path)?;
            Ok(0)
        }
    }
}

impl Job {
    fn new(
        request: RunRequest,
        argv: Vec<OsString>,
        visibility_env: Option<String>,
    ) -> Result<Self> {
        validate_request(&request)?;
        ensure!(
            argv.first().is_some_and(|arg| !arg.is_empty()),
            "missing command after `--`"
        );
        Ok(Self {
            request,
            argv,
            visibility_env,
        })
    }
}

fn parse_devices(cards: &str) -> Result<Vec<u32>> {
    let mut devices = cards
        .split(',')
        .map(|id| {
            ensure!(
                !id.is_empty() && id.bytes().all(|byte| byte.is_ascii_digit()),
                "invalid card ID {id:?}"
            );
            id.parse::<u32>()
                .with_context(|| format!("invalid card ID {id:?}"))
        })
        .collect::<Result<Vec<_>>>()?;
    devices.sort_unstable();
    validate_devices(&devices)?;
    Ok(devices)
}

fn format_devices(devices: &[u32]) -> String {
    devices
        .iter()
        .map(u32::to_string)
        .collect::<Vec<_>>()
        .join(",")
}

fn validate_devices(devices: &[u32]) -> Result<()> {
    ensure!(
        (1..=MAX_CARDS).contains(&devices.len()),
        "specify 1 to {MAX_CARDS} card IDs"
    );
    ensure!(
        devices.windows(2).all(|pair| pair[0] < pair[1]),
        "duplicate card ID or unsorted device list"
    );
    Ok(())
}

fn validate_task(task: &Task) -> Result<()> {
    validate_devices(&task.devices)?;
    validate_metadata(&task.name, &task.estimate)
}

fn validate_request(request: &RunRequest) -> Result<()> {
    request.selection.validate()?;
    validate_metadata(&request.name, &request.estimate)
}

fn validate_metadata(name: &str, estimate: &str) -> Result<()> {
    ensure!(
        !name.trim().is_empty()
            && name.len() <= 128
            && !name.chars().any(|ch| ch.is_control()
                || matches!(ch, '\u{202a}'..='\u{202e}' | '\u{2066}'..='\u{2069}')),
        "task name must be nonempty, at most 128 bytes and contain no terminal control characters"
    );
    validate_estimate(estimate)
}

fn validate_estimate(estimate: &str) -> Result<()> {
    ensure!(estimate.len() <= 64, "--estimate is too large");
    let mut rest = estimate;
    let mut total = 0u64;
    while !rest.is_empty() {
        let n = rest.bytes().take_while(u8::is_ascii_digit).count();
        let value = rest[..n]
            .parse::<u64>()
            .context("invalid --estimate (example: 2h30m)")?;
        let scale = match rest.as_bytes().get(n) {
            Some(b'd') => 86_400,
            Some(b'h') => 3_600,
            Some(b'm') => 60,
            Some(b's') => 1,
            _ => bail!("--estimate must use d, h, m or s (example: 2h30m)"),
        };
        total = value
            .checked_mul(scale)
            .and_then(|seconds| total.checked_add(seconds))
            .context("--estimate is too large")?;
        rest = &rest[n + 1..];
    }
    ensure!(total > 0, "--estimate must be positive");
    Ok(())
}
