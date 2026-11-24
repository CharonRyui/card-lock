mod locks;
mod systemd;

use std::ffi::{OsStr, OsString};
use std::io::{self, Write};
use std::os::unix::{ffi::OsStrExt, process::CommandExt};
use std::path::Path;
use std::process::{Command, ExitCode};

use anyhow::{Context, Result, anyhow, bail, ensure};
use serde::{Deserialize, Serialize};

const LOCK_DIR: &str = "/run/npu-lock";
const ERROR: u8 = 125;
const BUSY: u8 = 75;
const MAX_CARDS: usize = 64;
const HELP: &str = "Usage: npu-lock run --devices 0,2 --name TASK --estimate 2h30m -- COMMAND [ARG ...]\n\nCooperative, non-queuing NPU lock. The estimate does not limit the runtime.";

#[derive(Debug, Serialize, Deserialize)]
struct Job {
    devices: Vec<u32>,
    name: String,
    estimate: String,
    argv: Vec<OsString>,
    cwd: OsString,
    lock_dir: OsString,
    env: Vec<(OsString, OsString)>,
}

fn main() -> ExitCode {
    match entry(std::env::args_os().skip(1)) {
        Ok(code) => ExitCode::from(code),
        Err(error) => {
            eprintln!("npu-lock: {error:#}");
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
            systemd::run(&job)
        }
        Some("__worker") => {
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
    let cards = devices.context("--devices is required")?;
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
    ensure!(
        devices.len() <= MAX_CARDS,
        "at most {MAX_CARDS} cards per task"
    );
    devices.sort_unstable();
    ensure!(
        devices.windows(2).all(|pair| pair[0] != pair[1]),
        "duplicate NPU ID"
    );
    let name = name.context("--name is required")?;
    ensure!(
        !name.trim().is_empty() && name.len() <= 256 && !name.chars().any(char::is_control),
        "task name must be nonempty, at most 256 bytes and contain no control characters"
    );
    let estimate = estimate.context("--estimate is required")?;
    validate_estimate(&estimate)?;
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
    let lock_dir = std::env::var_os("NPU_LOCK_DIR").unwrap_or_else(|| LOCK_DIR.into());
    ensure!(
        Path::new(&lock_dir).is_absolute(),
        "lock directory must be absolute"
    );
    Ok(Job {
        devices,
        name,
        estimate,
        argv,
        cwd: std::env::current_dir()?.into_os_string(),
        lock_dir,
        env,
    })
}

fn validate_estimate(estimate: &str) -> Result<()> {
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
    let files = match locks::acquire(Path::new(&job.lock_dir), &job)? {
        locks::Acquisition::Held(files) => files,
        locks::Acquisition::Busy { card, owner } => {
            let mut stderr = io::stderr().lock();
            match owner {
                Some(owner) => writeln!(
                    stderr,
                    "npu-lock: NPU {card} is occupied: name={:?}, started={}, estimate={}",
                    owner.name,
                    owner.started.escape_debug(),
                    owner.estimate.escape_debug()
                )?,
                None => writeln!(
                    stderr,
                    "npu-lock: NPU {card} is occupied (task details unavailable)"
                )?,
            }
            return Ok(BUSY);
        }
    };
    service.store_locks(&files)?;
    drop(files);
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
