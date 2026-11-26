use std::ffi::OsString;

use clap::{Args, CommandFactory, FromArgMatches, Parser, Subcommand};

use anyhow::Context;

use crate::protocol::{MAX_CARDS, RunRequest, Selection};

const VISIBILITY_SETTING: &str = "CARD_LOCK_VISIBLE_DEVICES_ENV";
const DEFAULT_VISIBILITY: &str = "ASCEND_RT_VISIBLE_DEVICES";

#[derive(Parser)]
#[command(version, about = "Cooperative locking for accelerator cards")]
pub(crate) struct Cli {
    #[command(subcommand)]
    pub(crate) command: Action,
}

impl Cli {
    pub(crate) fn parse_args() -> Result<Self, clap::Error> {
        let mut command = Self::command();
        if crate::ui::color_disabled() {
            command = command.color(clap::ColorChoice::Never);
        }
        let matches = command.try_get_matches()?;
        Self::from_arg_matches(&matches)
    }
}

#[derive(Subcommand)]
pub(crate) enum Action {
    /// Acquire cards and run a command.
    #[command(
        after_help = "Example: card-lock run -d/--devices 0,2 -n/--name alice/eval -t/--estimate 2h -- python eval.py"
    )]
    Run(RunArgs),
    /// Show available, occupied, and blocked cards.
    Status,
    /// Preview and stop registered tasks on selected cards (root only).
    Purge {
        /// Comma-separated list of host card IDs.
        #[arg(long, value_name = "IDS", value_parser = parse_device_list)]
        devices: DeviceList,
    },
    #[command(hide = true)]
    Daemon,
    #[command(name = "__open-attachment", hide = true)]
    OpenAttachment { path: std::path::PathBuf },
}

#[derive(Args)]
#[command(group(clap::ArgGroup::new("device-selection").required(true).args(["devices", "count"])))]
pub(crate) struct RunArgs {
    /// Comma-separated list of host card IDs.
    #[arg(long, short='d',value_name = "IDS", value_parser = parse_device_list)]
    devices: Option<DeviceList>,
    /// Randomly select this many visible and managed cards.
    #[arg(
        long,
        short = 'c',
        value_name = "N",
        value_parser = parse_count,
        long_help = "Randomly select this many visible and managed cards. CARD_LOCK_VISIBLE_DEVICES_ENV selects the runtime variable (default: ASCEND_RT_VISIBLE_DEVICES; empty: leave visibility unchanged)."
    )]
    count: Option<usize>,
    /// Wait until all requested cards can be acquired.
    #[arg(long)]
    pub(crate) wait: bool,
    /// Display name, for example alice/eval.
    #[arg(
        long,
        short = 'n',
        value_name = "TASK (recommended format: user-name/task-name)"
    )]
    name: String,
    /// Expected duration (e.g. 2h30m); does not limit runtime.
    #[arg(long, short = 't', value_name = "DURATION (only for hint)")]
    estimate: String,
    /// Command and arguments to run after `--`.
    #[arg(last = true, required = true, value_name = "COMMAND")]
    argv: Vec<OsString>,
}

#[derive(Clone)]
pub(crate) struct DeviceList(pub(crate) Vec<u32>);

fn parse_device_list(value: &str) -> Result<DeviceList, String> {
    crate::parse_devices(value)
        .map(DeviceList)
        .map_err(|error| format!("{error:#}"))
}

fn parse_count(value: &str) -> Result<usize, String> {
    value
        .parse::<usize>()
        .ok()
        .filter(|count| (1..=MAX_CARDS).contains(count))
        .ok_or_else(|| format!("--count must be between 1 and {MAX_CARDS}"))
}

fn visibility_env() -> anyhow::Result<Option<String>> {
    let Some(name) = std::env::var_os(VISIBILITY_SETTING) else {
        return Ok(Some(DEFAULT_VISIBILITY.into()));
    };
    let name = name
        .to_str()
        .with_context(|| format!("invalid {VISIBILITY_SETTING}: expected a variable name"))?;
    if name.is_empty() {
        return Ok(None);
    }
    let mut bytes = name.bytes();
    anyhow::ensure!(
        bytes
            .next()
            .is_some_and(|b| b.is_ascii_alphabetic() || b == b'_')
            && bytes.all(|b| b.is_ascii_alphanumeric() || b == b'_'),
        "invalid {VISIBILITY_SETTING}: expected an environment variable name"
    );
    anyhow::ensure!(
        !matches!(
            name,
            "NOTIFY_SOCKET"
                | "LISTEN_PID"
                | "LISTEN_FDS"
                | "LISTEN_FDNAMES"
                | VISIBILITY_SETTING
                | "CARD_LOCK_ALLOCATED_DEVICES"
        ),
        "invalid {VISIBILITY_SETTING}: {name} is reserved"
    );
    Ok(Some(name.into()))
}

impl RunArgs {
    pub(crate) fn into_job(self) -> anyhow::Result<crate::Job> {
        let (selection, visibility_env) = match (self.devices, self.count) {
            (Some(devices), None) => (Selection::Devices(devices.0), None),
            (None, Some(count)) => {
                let name = visibility_env()?;
                let visible = match name.as_deref() {
                    Some(name) => std::env::var_os(name)
                        .map(|value| {
                            let value = value
                                .to_str()
                                .context("expected a comma-separated list of card IDs")?;
                            crate::parse_devices(value)
                        })
                        .transpose()
                        .with_context(|| format!("invalid {name}"))?,
                    None => None,
                };
                (Selection::Count { count, visible }, name)
            }
            _ => anyhow::bail!("specify exactly one of --devices and --count"),
        };
        let request = RunRequest {
            selection,
            name: self.name,
            estimate: self.estimate,
        };
        crate::Job::new(request, self.argv, visibility_env)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::ffi::OsStringExt;

    #[test]
    fn command_arguments_after_separator_are_forwarded_unchanged() {
        let args = [
            "card-lock",
            "run",
            "--devices",
            "2,0",
            "--name",
            "test",
            "--estimate",
            "1m",
            "--",
            "python",
            "--help",
            "--",
            "${HOME}",
        ];
        let mut args: Vec<OsString> = args.into_iter().map(OsString::from).collect();
        args.push(OsString::from_vec(vec![0xff]));
        let expected = &args[9..];
        let cli = Cli::try_parse_from(&args).unwrap();
        let Action::Run(run) = cli.command else {
            panic!("expected run")
        };
        assert_eq!(run.argv, expected);
        assert_eq!(run.devices.unwrap().0, [0, 2]);
    }
}
