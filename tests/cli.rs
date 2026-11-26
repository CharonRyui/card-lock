use std::process::Command;

const BUILT_IN_VISIBILITY: Option<&str> = option_env!("CARD_LOCK_DEFAULT_VISIBLE_DEVICES_ENV");

#[test]
fn help_shows_built_in_visibility_even_with_a_runtime_override() {
    let default = BUILT_IN_VISIBILITY
        .filter(|name| !name.is_empty())
        .unwrap_or("disabled");
    for args in [&["--help"][..], &["run", "--help"]] {
        let result = Command::new(env!("CARGO_BIN_EXE_card-lock"))
            .env("CARD_LOCK_VISIBLE_DEVICES_ENV", "TEST_VISIBLE_DEVICES")
            .args(args)
            .output()
            .unwrap();
        assert!(result.status.success(), "{result:?}");
        let stdout = String::from_utf8_lossy(&result.stdout);
        assert!(
            stdout.contains(&format!(
                "Built-in visibility variable for run --count: {default}."
            )),
            "{stdout}"
        );
        assert!(
            stdout.contains("CARD_LOCK_VISIBLE_DEVICES_ENV at runtime"),
            "{stdout}"
        );
    }
}

#[test]
fn count_uses_built_in_visibility_unless_overridden_or_disabled() {
    let name = BUILT_IN_VISIBILITY
        .filter(|name| !name.is_empty())
        .unwrap_or("TEST_VISIBLE_DEVICES");
    // An invalid estimate lets us check which visibility variable was read
    // without attempting to contact a daemon.
    for (setting, expected) in [
        (
            None,
            if BUILT_IN_VISIBILITY.is_some_and(|name| !name.is_empty()) {
                format!("invalid {name}")
            } else {
                "must be positive".into()
            },
        ),
        (
            Some("CARD_LOCK_TEST_OVERRIDE_VISIBLE"),
            "invalid CARD_LOCK_TEST_OVERRIDE_VISIBLE".into(),
        ),
        (Some(""), "must be positive".into()),
    ] {
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_card-lock"));
        cmd.env_remove("CARD_LOCK_VISIBLE_DEVICES_ENV")
            .env(name, "0,,2")
            .env("CARD_LOCK_TEST_OVERRIDE_VISIBLE", "0,,2");
        if let Some(setting) = setting {
            cmd.env("CARD_LOCK_VISIBLE_DEVICES_ENV", setting);
        }
        let result = cmd
            .args(["run", "-c", "1", "-n", "test", "-t", "0s", "--", "true"])
            .output()
            .unwrap();
        assert_eq!(result.status.code(), Some(125));
        let stderr = String::from_utf8_lossy(&result.stderr);
        assert!(stderr.contains(&expected), "{stderr}");
    }
}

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
        ("1", "", "TEST_VISIBLE_DEVICES"),
        ("1", "3,,5", "TEST_VISIBLE_DEVICES"),
        ("1", "3,03", "duplicate card ID"),
    ] {
        let result = Command::new(env!("CARGO_BIN_EXE_card-lock"))
            .env("CARD_LOCK_VISIBLE_DEVICES_ENV", "TEST_VISIBLE_DEVICES")
            .env("TEST_VISIBLE_DEVICES", visible)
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
