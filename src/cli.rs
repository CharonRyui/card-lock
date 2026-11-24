use std::ffi::OsString;

use clap::{Args, CommandFactory, FromArgMatches, Parser, Subcommand};

use crate::protocol::Task;

#[derive(Parser)]
#[command(version, about = "Cooperative locking for Ascend NPUs")]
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
    /// Acquire all requested cards and run a command, without queuing.
    #[command(
        after_help = "Example: npu-lock run -d/--devices 0,2 -n/--name alice/eval -t/--estimate 2h -- python eval.py"
    )]
    Run(RunArgs),
    /// Show available, occupied, and blocked cards.
    Status,
    /// Preview and stop registered tasks on selected cards (root only).
    Purge {
        /// Comma-separated list of host NPU IDs.
        #[arg(long, value_name = "IDS", value_parser = parse_device_list)]
        devices: DeviceList,
    },
    #[command(hide = true)]
    Daemon,
    #[command(name = "__worker", hide = true)]
    Worker { spec: OsString },
}

#[derive(Args)]
pub(crate) struct RunArgs {
    /// Comma-separated list of host NPU IDs.
    #[arg(long, short='d',value_name = "IDS", value_parser = parse_device_list)]
    devices: DeviceList,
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

impl RunArgs {
    pub(crate) fn into_job(self) -> anyhow::Result<crate::Job> {
        let task = Task {
            devices: self.devices.0,
            name: self.name,
            estimate: self.estimate,
        };
        crate::Job::new(task, self.argv)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::ffi::OsStringExt;

    #[test]
    fn command_arguments_after_separator_are_forwarded_unchanged() {
        let args = [
            "npu-lock",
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
        assert_eq!(run.devices.0, [0, 2]);
    }
}
