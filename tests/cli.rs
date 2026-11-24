use std::process::Command;

#[test]
fn estimate_is_required_and_must_be_a_positive_duration() {
    for (estimate, expected) in [
        (None, "--estimate is required"),
        (Some("0s"), "must be positive"),
        (Some("3x"), "must use d, h, m or s"),
        (Some("18446744073709551615d"), "too large"),
    ] {
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_npu-lock"));
        cmd.args(["run", "--devices", "0", "--name", "test"]);
        if let Some(value) = estimate {
            cmd.args(["--estimate", value]);
        }
        let result = cmd.args(["--", "true"]).output().unwrap();
        assert_eq!(result.status.code(), Some(125));
        let stderr = String::from_utf8_lossy(&result.stderr);
        assert!(stderr.contains(expected), "{stderr}");
    }
}

#[test]
fn duplicate_card_ids_are_rejected_even_with_different_spelling() {
    let result = Command::new(env!("CARGO_BIN_EXE_npu-lock"))
        .args([
            "run",
            "--devices",
            "0,00",
            "--name",
            "test",
            "--estimate",
            "1h",
            "--",
            "true",
        ])
        .output()
        .unwrap();
    assert_eq!(result.status.code(), Some(125));
    assert!(String::from_utf8_lossy(&result.stderr).contains("duplicate NPU ID"));
}
