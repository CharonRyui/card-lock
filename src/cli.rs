use std::ffi::OsString;

use clap::{Args, CommandFactory, FromArgMatches, Parser, Subcommand};

use anyhow::Context;

use crate::protocol::{MAX_CARDS, RunRequest, Selection};

const VISIBILITY_SETTING: &str = "CARD_LOCK_VISIBLE_DEVICES_ENV";
const DEFAULT_VISIBILITY_ENV: Option<&str> =
    match option_env!("CARD_LOCK_DEFAULT_VISIBLE_DEVICES_ENV") {
        Some(name) if !name.is_empty() => Some(name),
        _ => None,
    };

const _: () = {
    if let Some(name) = DEFAULT_VISIBILITY_ENV {
        assert!(
            visibility_name_error(name).is_none(),
            "CARD_LOCK_DEFAULT_VISIBLE_DEVICES_ENV must be a valid, non-reserved environment variable name"
        );
    }
};

#[derive(Parser)]
#[command(version, about = "Cooperative locking for accelerator cards", after_help = visibility_help())]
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
    #[command(after_help = run_help())]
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
    #[cfg(not(feature = "cgroup-v2"))]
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
        long_help = "Randomly select this many visible and managed cards. When visibility is enabled, use the selected environment variable to filter candidates and set it to the allocated card IDs for the child command."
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

fn visibility_help() -> String {
    let default = DEFAULT_VISIBILITY_ENV.unwrap_or("disabled");
    format!(
        "Built-in visibility variable for run --count: {default}.\nOverride with {VISIBILITY_SETTING} at runtime (empty to disable)."
    )
}

fn run_help() -> String {
    format!(
        "Example: card-lock run -d 0,2 -n alice/eval -t 2h -- python eval.py\n\n{}",
        visibility_help()
    )
}

const fn visibility_name_error(name: &str) -> Option<&'static str> {
    let [first, rest @ ..] = name.as_bytes() else {
        return Some("expected an environment variable name");
    };
    if !first.is_ascii_alphabetic() && *first != b'_' {
        return Some("expected an environment variable name");
    }
    let mut i = 0;
    while i < rest.len() {
        if !rest[i].is_ascii_alphanumeric() && rest[i] != b'_' {
            return Some("expected an environment variable name");
        }
        i += 1;
    }
    match name.as_bytes() {
        b"NOTIFY_SOCKET"
        | b"LISTEN_PID"
        | b"LISTEN_FDS"
        | b"LISTEN_FDNAMES"
        | b"CARD_LOCK_VISIBLE_DEVICES_ENV"
        | b"CARD_LOCK_ALLOCATED_DEVICES" => Some("reserved variable name"),
        _ => None,
    }
}

fn visibility_env() -> anyhow::Result<Option<String>> {
    let Some(name) = std::env::var_os(VISIBILITY_SETTING) else {
        return Ok(DEFAULT_VISIBILITY_ENV.map(str::to_owned));
    };
    let name = name
        .to_str()
        .with_context(|| format!("invalid {VISIBILITY_SETTING}: expected a variable name"))?;
    if name.is_empty() {
        return Ok(None);
    }
    if let Some(error) = visibility_name_error(name) {
        anyhow::bail!("invalid {VISIBILITY_SETTING}: {error} ({name})");
    }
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
