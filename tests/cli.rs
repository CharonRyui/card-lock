use std::process::Command;

#[test]
fn estimate_is_required_and_must_be_a_positive_duration() {
    for (estimate, expected) in [
        (None, "--estimate"),
        (Some("0s"), "must be positive"),
        (Some("3x"), "must use d, h, m or s"),
        (Some("18446744073709551615d"), "too large"),
    ] {
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_card-lock"));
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
    let result = Command::new(env!("CARGO_BIN_EXE_card-lock"))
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
    assert!(String::from_utf8_lossy(&result.stderr).contains("duplicate card ID"));
}

#[test]
fn run_requires_exactly_one_device_selector() {
    for selector in [&[][..], &["-d", "0", "-c", "1"]] {
        let result = Command::new(env!("CARGO_BIN_EXE_card-lock"))
            .args(["run", "--name", "test", "--estimate", "1m"])
            .args(selector)
            .args(["--", "true"])
            .output()
            .unwrap();
        assert_eq!(result.status.code(), Some(125));
        let stderr = String::from_utf8_lossy(&result.stderr);
        assert!(
            stderr.contains("--count") && stderr.contains("--devices"),
            "{stderr}"
        );
    }
}

#[test]
fn count_and_visibility_are_validated_before_waiting() {
    for (count, visible, expected) in [
        ("0", "3", "--count"),
        ("1", "", "ASCEND_RT_VISIBLE_DEVICES"),
        ("1", "3,,5", "ASCEND_RT_VISIBLE_DEVICES"),
        ("1", "3,03", "duplicate card ID"),
    ] {
        let result = Command::new(env!("CARGO_BIN_EXE_card-lock"))
            .env_remove("CARD_LOCK_VISIBLE_DEVICES_ENV")
            .env("ASCEND_RT_VISIBLE_DEVICES", visible)
            .args([
                "run", "-c", count, "--wait", "-n", "test", "-t", "1m", "--", "true",
            ])
            .output()
            .unwrap();
        assert_eq!(result.status.code(), Some(125));
        let stderr = String::from_utf8_lossy(&result.stderr);
        assert!(
            stderr.contains(expected) && !stderr.contains("unexpected argument"),
            "{stderr}"
        );
    }
}

#[test]
fn count_validates_the_configured_visibility_variable() {
    for (variable, expected) in [
        ("CUDA_VISIBLE_DEVICES", "invalid CUDA_VISIBLE_DEVICES"),
        ("CUDA=DEVICES", "invalid CARD_LOCK_VISIBLE_DEVICES_ENV"),
    ] {
        let result = Command::new(env!("CARGO_BIN_EXE_card-lock"))
            .env("CARD_LOCK_VISIBLE_DEVICES_ENV", variable)
            .env("ASCEND_RT_VISIBLE_DEVICES", "0")
            .env("CUDA_VISIBLE_DEVICES", "0,,2")
            .args([
                "run", "-c", "1", "--wait", "-n", "test", "-t", "1m", "--", "true",
            ])
            .output()
            .unwrap();
        assert_eq!(result.status.code(), Some(125));
        let stderr = String::from_utf8_lossy(&result.stderr);
        assert!(stderr.contains(expected), "{stderr}");
    }
}
