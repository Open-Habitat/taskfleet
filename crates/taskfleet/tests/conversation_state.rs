#![cfg(target_os = "linux")]

mod common;

use std::fs;
use std::process::Command;

use serde_json::{json, Value};
use taskfleet_core::{append_and_apply_event, conversation::BorrowedWorkspace, RunPaths};

#[test]
fn dormant_conversation_has_no_worker_or_checkout_authority() {
    let home = common::TestHome::new();
    let root = home.path().canonicalize().unwrap();
    let cwd = root.join("workspace");
    fs::create_dir(&cwd).unwrap();
    let cmd = || {
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_taskfleet"));
        cmd.env_clear()
            .env("HOME", &root)
            .env("TASKFLEET_HOME", &root)
            .env("PATH", "/usr/bin:/bin")
            .current_dir(&cwd);
        cmd
    };
    let output = cmd()
        .args(["run", "init-isolated", "--json"])
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let id = taskfleet_core::new_run_id();
    let record = root.join("formats/5/records").join(&id);
    common::create_private_dir_all(&record);
    let paths = RunPaths::new(record, id.clone()).unwrap();
    let workspace = BorrowedWorkspace::capture(&cwd).unwrap();
    let report = root.join("report.json");
    fs::write(
        &report,
        r#"{"kind":"spinoff","summary":"fixture","success":true}"#,
    )
    .unwrap();
    let report = report.to_str().unwrap();
    append_and_apply_event(
        &paths,
        "run.created",
        None,
        None,
        json!({
            "kind":"conversation", "title":"borrowed workspace", "lifecycle":"interactive",
            "transport":"structured", "no_parent":true, "borrowed_workspace":workspace
        }),
    )
    .unwrap();
    let node_id = "n-0001".parse().unwrap();
    append_and_apply_event(
        &paths,
        "node.created",
        Some(&node_id),
        None,
        json!({"kind":"conversation"}),
    )
    .unwrap();
    let canary = cwd.join("local-edits");
    fs::write(&canary, "preserve these changes").unwrap();
    let events = fs::read(paths.events()).unwrap();
    for (args, reason) in [
        (
            vec!["node", "report", &id, "n-0001", "--from-file", report],
            "conversation_inactive",
        ),
        (vec!["run", "merge", &id], "conversation_inactive"),
        (
            vec!["run", "discard", &id, "--force", "--reason", "fixture"],
            "conversation_inactive",
        ),
        (vec!["supervise", &id], "conversation_inactive"),
    ] {
        let output = cmd().args(&args).arg("--json").output().unwrap();
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(!output.status.success(), "{args:?} unexpectedly succeeded");
        let value: Value =
            serde_json::from_str(&stderr).unwrap_or_else(|_| panic!("{args:?}: {stderr}"));
        assert_eq!(value["error"]["code"], reason, "{args:?}: {stderr}");
    }
    let rejected = cmd()
        .args([
            "run",
            "create",
            "--kind",
            "conversation",
            "--interactive",
            "--title",
            "not yet",
            "--json",
        ])
        .output()
        .unwrap();
    assert!(!rejected.status.success());
    let error: Value = serde_json::from_slice(&rejected.stderr).unwrap();
    assert_eq!(error["error"]["code"], "conversation_policy_denied");
    assert!(error["error"]["message"]
        .as_str()
        .unwrap()
        .contains("specify --profile explicitly"));
    let private = cmd()
        .args(["run", "conversation", &id, "--json"])
        .output()
        .unwrap();
    let private: Value = serde_json::from_slice(&private.stdout).unwrap();
    assert_eq!(private["data"]["history"], "unavailable");
    assert_eq!(private["data"]["entries"], json!([]));
    if let Some(old) = std::env::var_os("TASKFLEET_TEST_PREDECESSOR_4") {
        let output = Command::new(old)
            .env_clear()
            .env("HOME", &root)
            .env("TASKFLEET_HOME", &root)
            .env("PATH", "/usr/bin:/bin")
            .current_dir(&cwd)
            .args([
                "node",
                "report",
                &id,
                "n-0001",
                "--from-file",
                report,
                "--json",
            ])
            .output()
            .unwrap();
        assert!(
            !output.status.success(),
            "schema-4 predecessor reached the conversation record"
        );
    }
    assert_eq!(fs::read(paths.events()).unwrap(), events);
    assert_eq!(
        fs::read_to_string(canary).unwrap(),
        "preserve these changes"
    );
}
