use std::io::{self, IsTerminal, Write};
use std::sync::Once;

use colored::{ColoredString, Colorize};
use unicode_width::UnicodeWidthStr;

use crate::protocol::{Card, Conflict, Registration, State};

const STATE_WIDTH: usize = 9;
const NAME_WIDTH: usize = 28;

pub(crate) fn color_disabled() -> bool {
    std::env::var_os("NO_COLOR").is_some()
        || std::env::var_os("TERM").as_deref() == Some("dumb".as_ref())
}

fn color(stream: &impl IsTerminal) -> bool {
    stream.is_terminal() && !color_disabled()
}

fn paint(value: &str, enabled: bool, style: impl FnOnce(&str) -> ColoredString) -> ColoredString {
    if enabled {
        // `colored` detects stdout by default; our caller checks the actual
        // output stream (stdout or stderr) before requesting styling.
        static OVERRIDE: Once = Once::new();
        OVERRIDE.call_once(|| colored::control::set_override(true));
        style(value)
    } else {
        value.into()
    }
}

pub(crate) fn error(message: &str) {
    eprintln!(
        "{} {message}",
        paint("card-lock:", color(&io::stderr()), |s| s.red().bold())
    );
}

fn progress(
    label: &str,
    style: impl FnOnce(&str) -> ColoredString,
    message: std::fmt::Arguments<'_>,
) {
    let stderr = io::stderr();
    let enabled = color(&stderr);
    let prefix = paint("card-lock:", enabled, |s| s.dimmed());
    let badge = paint(label, enabled, style);
    // A closed stderr must not prevent the task from launching.
    let _ = writeln!(stderr.lock(), "{prefix} {badge} {message}");
}

fn card_list(devices: &[u32]) -> String {
    crate::format_devices(devices).replace(',', ", ")
}

pub(crate) fn waiting(reason: &str) {
    progress(
        "[WAITING]",
        |s| s.yellow().bold(),
        format_args!("{reason}  |  Ctrl+C to cancel"),
    );
}

pub(crate) fn retrying() {
    progress(
        "[RETRY]",
        |s| s.yellow().bold(),
        format_args!("cards were taken before launch; continuing to wait"),
    );
}

pub(crate) fn starting(name: &str, devices: &[u32]) {
    progress(
        "[STARTING]",
        |s| s.green().bold(),
        format_args!("{name:?}  |  cards: {}", card_list(devices)),
    );
}

pub(crate) fn wait_reason(conflict: &Conflict) -> String {
    match conflict {
        Conflict::Device { card, unavailable } => {
            let ids = if unavailable.is_empty() {
                std::slice::from_ref(&card.id)
            } else {
                unavailable
            };
            format!("unavailable cards: {}", card_list(ids))
        }
        Conflict::Count {
            requested,
            available,
        } => {
            let missing = requested.saturating_sub(*available);
            let label = if missing == 1 { "card" } else { "cards" };
            format!("need {missing} more {label} ({available}/{requested} available)")
        }
    }
}

pub(crate) fn conflict(conflict: &Conflict, visibility_env: Option<&str>) {
    let Conflict::Device { card, .. } = conflict else {
        if let Conflict::Count {
            requested,
            available,
        } = conflict
        {
            eprintln!(
                "card-lock: requested {requested} cards, but only {available} are available within the configured selection; command not started"
            );
            if let Some(name) = visibility_env {
                eprintln!(
                    "card-lock: {name} can restrict the selection to a comma-separated list of host card IDs"
                );
            }
        }
        return;
    };
    let marker = paint(&format!("card {}", card.id), color(&io::stderr()), |s| {
        if card.state == State::Blocked {
            s.red().bold()
        } else {
            s.yellow().bold()
        }
    });
    let details = if let Some(task) = &card.task {
        format!(
            " (name={:?}, started={}, estimate={})",
            task.task.name, task.started, task.task.estimate
        )
    } else {
        String::new()
    };
    let reason = card.reason.as_deref().unwrap_or("occupied");
    eprintln!("card-lock: {marker}: {reason}{details}; command not started");
}

fn state_cell(state: State, enabled: bool) -> ColoredString {
    let label = match state {
        State::Free => "FREE",
        State::Busy => "BUSY",
        State::Blocked => "BLOCKED",
    };
    paint(
        &format!("{label:<STATE_WIDTH$}"),
        enabled,
        |s| match state {
            State::Free => s.green(),
            State::Busy => s.yellow(),
            State::Blocked => s.red().bold(),
        },
    )
}

fn name_cell(name: &str) -> String {
    let mut width = name.width();
    let mut cell = if width <= NAME_WIDTH {
        name.to_owned()
    } else {
        // Reserve one terminal column for the ellipsis and slice only at UTF-8 boundaries.
        let end = name
            .char_indices()
            .skip(1)
            .map(|(index, _)| index)
            .take_while(|&index| name[..index].width() < NAME_WIDTH)
            .last()
            .unwrap_or(0);
        let prefix = &name[..end];
        width = prefix.width() + 1;
        format!("{prefix}…")
    };
    cell.extend(std::iter::repeat_n(' ', NAME_WIDTH - width));
    cell
}

pub(crate) fn status(cards: &[Card]) -> io::Result<()> {
    let stdout = io::stdout();
    let enabled = color(&stdout);
    let mut out = stdout.lock();
    let header = format!(
        "{:<7} {:<STATE_WIDTH$} {:<NAME_WIDTH$} {:<20} {:<10} DETAILS",
        "CARD", "STATE", "NAME", "STARTED (UTC)", "ESTIMATE"
    );
    writeln!(out, "{}", paint(&header, enabled, |s| s.bold()))?;
    writeln!(
        out,
        "{}",
        paint(&"─".repeat(header.len()), enabled, |s| s.dimmed())
    )?;
    for row in cards {
        let task = row.task.as_ref();
        let state = state_cell(row.state, enabled);
        let name = name_cell(task.map_or("-", |task| task.task.name.as_str()));
        let details = task
            .map(|t| {
                let mut label = format!("uid={} {}", t.identity.uid, t.identity.unit);
                if row.state == State::Blocked {
                    label.push_str(&format!(" invocation={}", t.identity.invocation));
                }
                label
            })
            .unwrap_or_default();
        let reason = row.reason.as_deref().unwrap_or("");
        writeln!(
            out,
            "{:<7} {state} {name} {:<20} {:<10} {details}{}{}",
            row.id,
            task.map_or("-", |t| t.started.as_str()),
            task.map_or("-", |t| t.task.estimate.as_str()),
            if details.is_empty() || reason.is_empty() {
                ""
            } else {
                "; "
            },
            reason
        )?;
    }
    Ok(())
}

pub(crate) fn preview(tasks: &[Registration]) -> io::Result<()> {
    let stdout = io::stdout();
    let enabled = color(&stdout);
    let mut out = stdout.lock();
    writeln!(
        out,
        "{}",
        paint("The following whole tasks will be stopped:", enabled, |s| s
            .yellow()
            .bold())
    )?;
    for task in tasks {
        let devices = task
            .task
            .devices
            .iter()
            .map(u32::to_string)
            .collect::<Vec<_>>()
            .join(",");
        writeln!(
            out,
            "  {}  {:?}  (uid={}, {})",
            paint(&format!("card {devices:<10}"), enabled, |s| s.yellow()),
            task.task.name,
            task.identity.uid,
            task.identity.unit
        )?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn name_cell_aligns_and_truncates_by_terminal_columns() {
        let short = name_cell("alice/训练");
        assert_eq!(short.trim_end(), "alice/训练");
        assert_eq!(short.width(), NAME_WIDTH);

        let exact = "训".repeat(NAME_WIDTH / 2);
        assert_eq!(name_cell(&exact), exact);

        let long = name_cell(&"训".repeat(NAME_WIDTH));
        assert_eq!(long.trim_end(), format!("{}…", "训".repeat(13)));
        assert_eq!(long.width(), NAME_WIDTH);
    }
}
