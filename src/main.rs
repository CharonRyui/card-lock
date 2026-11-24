mod client;
mod daemon;
mod locks;
mod manager;
mod protocol;
mod registry;
mod systemd;
mod ui;

use std::ffi::{OsStr, OsString};
use std::io;
use std::os::unix::{ffi::OsStrExt, process::CommandExt};
use std::process::{Command, ExitCode};

use anyhow::{Context, Result, anyhow, bail, ensure};
use serde::{Deserialize, Serialize};

use protocol::{MAX_CARDS, Task};
const ERROR: u8 = 125;
const BUSY: u8 = 75;
const HELP: &str = "Usage: npu-lock run --devices 0,2 --name TASK --estimate 2h30m -- COMMAND [ARG ...]\n       npu-lock status\n       npu-lock purge --devices 0,2\n\nCooperative, non-queuing NPU lock. The estimate does not limit the runtime.";

#[derive(Debug, Serialize, Deserialize)]
struct Job {
    task: Task,
    argv: Vec<OsString>,
    cwd: OsString,
    env: Vec<(OsString, OsString)>,
}

fn main() -> ExitCode {
    match entry(std::env::args_os().skip(1)) {
        Ok(code) => ExitCode::from(code),
        Err(error) => {
            ui::error(&format!("{error:#}"));
            ExitCode::from(ERROR)
        }
    }
}

fn entry(mut args: impl Iterator<Item = OsString>) -> Result<u8> {
    match args.next().as_deref().and_then(OsStr::to_str) {
        Some("--help" | "-h") => {
            println!("{HELP}");
            Ok(0)
        }
        Some("--version" | "-V") => {
            println!("npu-lock {}", env!("CARGO_PKG_VERSION"));
            Ok(0)
        }
        Some("run") => {
            let args: Vec<_> = args.collect();
            if args.len() == 1 && matches!(args[0].to_str(), Some("--help" | "-h")) {
                println!("{HELP}");
                return Ok(0);
            }
            let job = parse_job(args).context(HELP)?;
            ensure!(
                unsafe { libc::geteuid() } != 0,
                "run as the submitting user, not root"
            );
            systemd::run(&job)
        }
        Some("status") => {
            ensure!(args.next().is_none(), "usage: npu-lock status");
            client::status()?;
            Ok(0)
        }
        Some("purge") => {
            ensure!(
                args.next().is_some_and(|arg| arg == "--devices"),
                "usage: npu-lock purge --devices 0,2"
            );
            let devices = args.next().context("--devices is required")?;
            ensure!(args.next().is_none(), "usage: npu-lock purge --devices 0,2");
            client::purge(parse_devices(
                devices.to_str().context("invalid device list")?,
            )?)?;
            Ok(0)
        }
        Some("daemon") => {
            ensure!(
                args.next().is_none(),
                "daemon is started by npu-lock.socket"
            );
            daemon::run()?;
            Ok(0)
        }
        Some("__worker") => {
            ensure!(
                unsafe { libc::geteuid() } != 0,
                "worker must run as the submitting user, not root"
            );
            let spec = args.next().context("missing internal launch request")?;
            ensure!(args.next().is_none(), "invalid internal launch request");
            worker(systemd::read_job(&spec)?)
        }
        _ => bail!("{HELP}"),
    }
}

fn parse_job(args: Vec<OsString>) -> Result<Job> {
    let mut devices = None;
    let mut name = None;
    let mut estimate = None;
    let mut args = args.into_iter();
    loop {
        let flag = args.next().context("missing `-- COMMAND`")?;
        if flag == "--" {
            break;
        }
        let slot = match flag.to_str() {
            Some("--devices") => &mut devices,
            Some("--name") => &mut name,
            Some("--estimate") => &mut estimate,
            _ => bail!("unknown option {flag:?}"),
        };
        ensure!(slot.is_none(), "duplicate option {flag:?}");
        let value = args
            .next()
            .with_context(|| format!("missing value for {flag:?}"))?;
        *slot = Some(
            value
                .into_string()
                .map_err(|_| anyhow!("non-UTF-8 value for {flag:?}"))?,
        );
    }
    let devices = parse_devices(&devices.context("--devices is required")?)?;
    let name = name.context("--name is required")?;
    let estimate = estimate.context("--estimate is required")?;
    let task = Task {
        devices,
        name,
        estimate,
    };
    validate_task(&task)?;
    let argv: Vec<_> = args.collect();
    ensure!(
        argv.first().is_some_and(|arg| !arg.is_empty()),
        "missing command after `--`"
    );
    let env = std::env::vars_os()
        .filter(|(key, _)| {
            !matches!(
                key.as_bytes(),
                b"NOTIFY_SOCKET" | b"LISTEN_PID" | b"LISTEN_FDS" | b"LISTEN_FDNAMES"
            )
        })
        .collect();
    Ok(Job {
        task,
        argv,
        cwd: std::env::current_dir()?.into_os_string(),
        env,
    })
}

fn parse_devices(cards: &str) -> Result<Vec<u32>> {
    let mut devices = cards
        .split(',')
        .map(|id| {
            ensure!(
                !id.is_empty() && id.bytes().all(|byte| byte.is_ascii_digit()),
                "invalid NPU ID {id:?}"
            );
            id.parse::<u32>()
                .with_context(|| format!("invalid NPU ID {id:?}"))
        })
        .collect::<Result<Vec<_>>>()?;
    devices.sort_unstable();
    validate_devices(&devices)?;
    Ok(devices)
}

fn validate_devices(devices: &[u32]) -> Result<()> {
    ensure!(
        (1..=MAX_CARDS).contains(&devices.len()),
        "specify 1 to {MAX_CARDS} NPU IDs"
    );
    ensure!(
        devices.windows(2).all(|pair| pair[0] < pair[1]),
        "duplicate NPU ID or unsorted device list"
    );
    Ok(())
}

fn validate_task(task: &Task) -> Result<()> {
    validate_devices(&task.devices)?;
    ensure!(
        !task.name.trim().is_empty()
            && task.name.len() <= 128
            && !task.name.chars().any(|ch| ch.is_control()
                || matches!(ch, '\u{202a}'..='\u{202e}' | '\u{2066}'..='\u{2069}')),
        "task name must be nonempty, at most 128 bytes and contain no terminal control characters"
    );
    validate_estimate(&task.estimate)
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

fn worker(job: Job) -> Result<u8> {
    let service = systemd::Service::from_environment()?;
    let Some(grant) = client::acquire(job.task)? else {
        return Ok(BUSY);
    };
    service.store_locks(&grant.files)?;
    grant.ready()?;
    let error = Command::new(&job.argv[0])
        .args(&job.argv[1..])
        .current_dir(job.cwd)
        .env_clear()
        .envs(job.env)
        .exec();
    eprintln!("npu-lock: cannot execute {:?}: {error}", job.argv[0]);
    Ok(if error.kind() == io::ErrorKind::NotFound {
        127
    } else {
        126
    })
}
