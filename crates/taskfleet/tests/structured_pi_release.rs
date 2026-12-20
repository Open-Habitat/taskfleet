#![cfg(target_os = "linux")]

mod common;

use std::process::Command;

use serde_json::Value;

#[test]
fn mixed_profiles_are_opt_in_and_wrapper_pins_fail_closed() {
    let home = common::TestHome::new();
    let root = home.path().canonicalize().unwrap();
    let native = root.join("pi-agent");
    common::create_private_dir_all(&native);
    std::fs::write(
        root.join("config.toml"),
        format!(
            r#"
[profile]
default = "terminal"

[profiles.terminal]
description = "Legacy launch"
capability = "fast"
residency = "local"
[[profiles.terminal.agents]]
harness = "pi"
command = ["/usr/bin/true"]
telemetry = "worker-v1"

[profiles.structured]
description = "Explicitly requested, but invalid"
capability = "fast"
residency = "local"
transport = "structured"
[[profiles.structured.agents]]
harness = "pi"
command = ["/usr/bin/true", "--agent-dir", "{}", "--model", "example/test"]
telemetry = "worker-v1"
"#,
            native.display()
        ),
    )
    .unwrap();
    let create = |flags: &[&str]| {
        Command::new(env!("CARGO_BIN_EXE_taskfleet"))
            .env_clear()
            .env("HOME", &root)
            .env("TASKFLEET_HOME", &root)
            .env("PATH", "/usr/bin:/bin")
            .current_dir(&root)
            .args([
                "run",
                "create",
                "--kind",
                "spinoff",
                "--title",
                "Fixture",
                "--task",
                "test",
                "--dry-run",
                "--json",
            ])
            .args(flags)
            .output()
            .unwrap()
    };
    for (flags, code) in [
        (
            &["--profile", "structured"][..],
            "structured_candidate_unqualified",
        ),
        (
            &["--profile", "structured", "--interactive"][..],
            "structured_interactive_unsupported",
        ),
    ] {
        let output = create(flags);
        assert!(!output.status.success());
        let error: Value = serde_json::from_slice(&output.stderr).unwrap();
        assert_eq!(error["error"]["code"], code);
        if cfg!(target_arch = "x86_64") && code == "structured_candidate_unqualified" {
            insta::assert_snapshot!(
                "structured_candidate_pin_error",
                serde_json::to_string_pretty(&error).unwrap()
            );
        }
    }
    for flags in [&[][..], &["--profile", "terminal", "--interactive"][..]] {
        let output = create(flags);
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        let response: Value = serde_json::from_slice(&output.stdout).unwrap();
        assert_eq!(response["data"]["selection"]["profile"], "terminal");
        assert!(response["data"]["transport"].is_null());
    }
    assert!(!root.join("runs").exists());
}
