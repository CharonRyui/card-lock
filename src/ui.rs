use std::io::{self, IsTerminal, Write};

use unicode_width::UnicodeWidthStr;

use crate::protocol::{Card, Registration, State};

fn color(stream: &impl IsTerminal) -> bool {
    stream.is_terminal()
        && std::env::var_os("NO_COLOR").is_none()
        && std::env::var_os("TERM").as_deref() != Some("dumb".as_ref())
}

fn paint(value: &str, code: u8, enabled: bool) -> String {
    if enabled {
        format!("\x1b[{code}m{value}\x1b[0m")
    } else {
        value.to_owned()
    }
}

pub(crate) fn error(message: &str) {
    eprintln!("{} {message}", paint("npu-lock:", 31, color(&io::stderr())));
}

pub(crate) fn conflict(card: &Card) {
    let marker = paint(&format!("NPU {}", card.id), 33, color(&io::stderr()));
    let details = if let Some(task) = &card.task {
        format!(
            " (name={:?}, started={}, estimate={})",
            task.task.name, task.started, task.task.estimate
        )
    } else {
        String::new()
    };
    let reason = card.reason.as_deref().unwrap_or("occupied");
    eprintln!("npu-lock: {marker}: {reason}{details}; command not started");
}

pub(crate) fn status(cards: &[Card]) -> io::Result<()> {
    let stdout = io::stdout();
    let enabled = color(&stdout);
    let mut out = stdout.lock();
    writeln!(
        out,
        "{:<7} {:<9} {:<28} {:<20} {:<10} DETAILS",
        "NPU", "STATE", "NAME", "STARTED (UTC)", "ESTIMATE"
    )?;
    for row in cards {
        let task = row.task.as_ref();
        let (label, code) = match row.state {
            State::Free => ("FREE", 32),
            State::Busy => ("BUSY", 33),
            State::Blocked => ("BLOCKED", 31),
        };
        let name = task.map_or("-", |task| task.task.name.as_str());
        let mut display = String::new();
        for ch in name.chars() {
            display.push(ch);
            if display.width() > 27 {
                display.pop();
                display.push('…');
                break;
            }
        }
        let padding = " ".repeat(28usize.saturating_sub(display.width()));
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
            "{:<7} {} {display}{padding} {:<20} {:<10} {details}{}{}",
            row.id,
            paint(&format!("{label:<9}"), code, enabled),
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
        paint("The following whole tasks will be stopped:", 33, enabled)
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
            "  NPU {devices:<10} {:?}  (uid={}, {})",
            task.task.name, task.identity.uid, task.identity.unit
        )?;
    }
    Ok(())
}
