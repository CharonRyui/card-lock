use std::io::{self, Write};

use anyhow::Result;
use serde_json::{Value, json};

use crate::protocol::Registration;

pub(super) enum TaskEvent<'a> {
    Allocated,
    Released,
    Stop {
        source: &'a str,
        result: &'a Result<()>,
    },
}

pub(super) fn task_event(task: &Registration, event: TaskEvent<'_>) {
    // A logging failure must not interrupt allocation or release. JSON keeps
    // user-controlled text on a single journal line, including error details.
    let record = task_record(task, event);
    let _ = writeln!(io::stderr().lock(), "card-lock task {record}");
}

fn task_record(task: &Registration, event: TaskEvent<'_>) -> Value {
    let mut record = json!({
        "task_id": task.identity.invocation,
        "name": task.task.name,
        "uid": task.identity.uid,
        "devices": task.task.devices,
    });
    record["event"] = match event {
        TaskEvent::Allocated => "allocated",
        TaskEvent::Released => "released",
        TaskEvent::Stop { source, result } => {
            record["source"] = json!(source);
            match result {
                Ok(()) => "stop_requested",
                Err(error) => {
                    record["error"] = json!(format!("{error:#}"));
                    "stop_request_failed"
                }
            }
        }
    }
    .into();
    record
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::protocol::{Identity, Phase, Task};

    fn task() -> Registration {
        Registration {
            identity: Identity {
                uid: 1000,
                gid: 1000,
                unit: "card-lock-test".into(),
                invocation: "test-id".into(),
                group: "/card-lock-test".into(),
                native: None,
            },
            task: Task {
                devices: vec![0, 2],
                name: r#"test \"job\""#.into(),
                estimate: "1m".into(),
            },
            started: "test".into(),
            phase: Phase::Running,
        }
    }

    #[test]
    fn journal_records_correlate_all_cards_for_a_task() {
        let task = task();
        let allocated = task_record(&task, TaskEvent::Allocated);
        assert_eq!(
            allocated,
            json!({
                "event": "allocated",
                "task_id": "test-id",
                "name": task.task.name,
                "uid": 1000,
                "devices": [0, 2],
            })
        );
        let mut released = allocated;
        released["event"] = json!("released");
        assert_eq!(task_record(&task, TaskEvent::Released), released);
    }

    #[test]
    fn journal_distinguishes_successful_and_failed_stop_requests() {
        let task = task();
        let requested = task_record(
            &task,
            TaskEvent::Stop {
                source: "owner",
                result: &Ok(()),
            },
        );
        assert_eq!(requested["event"], "stop_requested");
        assert_eq!(requested["source"], "owner");
        assert!(requested.get("error").is_none());

        let error = Err(anyhow::anyhow!("stop failed\nanother line"));
        let failed = task_record(
            &task,
            TaskEvent::Stop {
                source: "purge",
                result: &error,
            },
        );
        assert_eq!(failed["event"], "stop_request_failed");
        assert_eq!(failed["source"], "purge");
        assert_eq!(failed["error"], "stop failed\nanother line");
        assert_eq!(failed.to_string().lines().count(), 1);
    }
}
