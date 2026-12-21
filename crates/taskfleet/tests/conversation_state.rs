#![cfg(target_os = "linux")]

mod common;

use std::fs;
use std::process::Command;

use serde_json::{json, Value};
use taskfleet_core::{append_and_apply_event, conversation::BorrowedWorkspace, RunPaths};

#[test]
fn codex_manual_profile_does_not_authorize_worker_or_automated_input() {
    let home = common::TestHome::new();
    let root = home.path().canonicalize().unwrap();
    let native = root.join("codex-native");
    common::create_private_dir_all(&native);
    let config = |transport| {
        fs::write(
            root.join("config.toml"),
            format!(
                r#"
[profiles.chat]
description = "Manual Codex conversation"
capability = "fast"
residency = "local"
transport = "{transport}"
[[profiles.chat.agents]]
harness = "codex"
command = ["/example/pinned/codex"]
[conversation.chat]
manual_model = "fixture-model"
codex_home = {native:?}

[profiles.claude]
description = "Unqualified Claude route"
capability = "fast"
residency = "local"
transport = "structured"
[[profiles.claude.agents]]
harness = "claude"
command = ["/example/pinned/claude"]
"#
            ),
        )
        .unwrap();
    };
    config("structured");
    let cmd = |args: &[&str]| {
        Command::new(env!("CARGO_BIN_EXE_taskfleet"))
            .env_clear()
            .env("HOME", &root)
            .env("TASKFLEET_HOME", &root)
            .env("PATH", "/usr/bin:/bin")
            .current_dir(&root)
            .args(args)
            .arg("--json")
            .output()
            .unwrap()
    };
    let denied = |args: &[&str], code| {
        let output = cmd(args);
        assert!(!output.status.success(), "{args:?}");
        let stderr = String::from_utf8_lossy(&output.stderr);
        let result: Value =
            serde_json::from_str(&stderr).unwrap_or_else(|_| panic!("{args:?}: {stderr}"));
        assert_eq!(result["error"]["code"], code, "{args:?}: {stderr}");
    };
    let preview = cmd(&["run", "capabilities", "--profile", "chat"]);
    assert!(preview.status.success(), "{:?}", preview.stderr);
    let result: Value = serde_json::from_slice(&preview.stdout).unwrap();
    assert_eq!(result["data"]["harness"], "codex");
    assert_eq!(result["data"]["native_sign_in"], "unknown");
    assert_eq!(
        result["data"]["native_sign_in_probe"],
        json!({"qualification":"unqualified", "native_store":null})
    );
    for flag in ["interactive", "worker", "automated_input"] {
        assert_eq!(result["data"][flag], false);
    }
    let preview = cmd(&["run", "capabilities", "--profile", "claude"]);
    assert!(preview.status.success(), "{:?}", preview.stderr);
    let result: Value = serde_json::from_slice(&preview.stdout).unwrap();
    assert_eq!(result["data"]["harness"], "claude");
    assert_eq!(result["data"]["native_sign_in"], "unknown");
    assert_eq!(
        result["data"]["native_sign_in_probe"],
        json!({"qualification":"unqualified", "native_store":null})
    );
    denied(
        &[
            "run",
            "create",
            "--kind",
            "conversation",
            "--interactive",
            "--profile",
            "chat",
            "--title",
            "Manual chat",
            "--idempotency-key",
            "chat",
            "--dry-run",
        ],
        "conversation_inactive",
    );
    for transport in ["structured", "terminal"] {
        config(transport);
        denied(
            &[
                "run",
                "create",
                "--kind",
                "spinoff",
                "--profile",
                "chat",
                "--title",
                "Not a worker",
                "--dry-run",
            ],
            "conversation_policy_denied",
        );
    }
    denied(
        &[
            "run",
            "message",
            "01a00000000000000000000000",
            "--target",
            "{}",
            "--origin",
            "automation",
            "--idempotency-key",
            "deny",
            "--body-file",
            "not-opened",
        ],
        "conversation_policy_denied",
    );
}

#[test]
fn acp_manual_only_policy_and_import_refusals() {
    let home = common::TestHome::new();
    let root = home.path().canonicalize().unwrap();
    let native = root.join("agy-native");
    common::create_private_dir_all(&native);
    let config = |transport, private_only| {
        fs::write(
            root.join("config.toml"),
            format!(
                r#"
[profiles.chat]
description = "Antigravity manual profile"
capability = "fast"
residency = "local"
transport = "{transport}"
[[profiles.chat.agents]]
harness = "agy"
command = ["/example/pinned/agy"]
[conversation.chat]
manual_model = "native-default"
agy_home = {native:?}
private_owner_only = {private_only}
"#
            ),
        )
        .unwrap();
    };
    let execute = |args: &[&str], worker: bool| {
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_taskfleet"));
        cmd.env_clear()
            .env("HOME", &root)
            .env("TASKFLEET_HOME", &root)
            .env("PATH", "/usr/bin:/bin")
            .current_dir(&root);
        if worker {
            cmd.env("TASKFLEET_RUN_ID", "example-worker");
        }
        cmd.args(args).arg("--json").output().unwrap()
    };
    let denied = |args: &[&str], worker, code| {
        let out = execute(args, worker);
        assert!(!out.status.success(), "{args:?}");
        let data: Value = serde_json::from_slice(&out.stderr).unwrap();
        assert_eq!(data["error"]["code"], code, "{data}");
    };
    config("structured", true);
    let preview = execute(&["run", "capabilities", "--profile", "chat"], false);
    assert!(preview.status.success());
    let data: Value = serde_json::from_slice(&preview.stdout).unwrap();
    for flag in ["interactive", "worker", "automated_input"] {
        assert_eq!(data["data"][flag], false);
    }
    let new = [
        "run",
        "create",
        "--kind",
        "conversation",
        "--interactive",
        "--profile",
        "chat",
        "--title",
        "Manual chat",
        "--idempotency-key",
        "chat",
        "--dry-run",
    ];
    denied(&new, false, "conversation_inactive");
    denied(&new, true, "conversation_policy_denied");
    let private = root.join("adoption");
    common::create_private_dir_all(&private);
    let file = private.join("binding.json");
    let mut request: Value = serde_json::from_str(include_str!(
        "../../../contracts/acp-conversation-v1/import.json"
    ))
    .unwrap();
    request["owner_uid"] = json!(unsafe { libc::geteuid() });
    request["drained"] = json!(false);
    common::write_private_file(&file, request.to_string());
    let adopt = [
        "run",
        "adopt-conversation",
        "--profile",
        "chat",
        "--binding-file",
        file.to_str().unwrap(),
        "--origin",
        "person",
    ];
    denied(&adopt, true, "conversation_policy_denied");
    denied(&adopt, false, "invalid_conversation_import");
    request["drained"] = json!(true);
    common::write_private_file(&file, request.to_string());
    assert!(execute(&["run", "init-isolated"], false).status.success());
    denied(&adopt, false, "conversation_inactive");
    for transport in ["structured", "terminal"] {
        config(transport, true);
        denied(
            &[
                "run",
                "create",
                "--kind",
                "spinoff",
                "--interactive",
                "--profile",
                "chat",
                "--title",
                "Not a worker",
                "--dry-run",
            ],
            false,
            "conversation_policy_denied",
        );
    }
    config("structured", false);
    denied(&new, false, "invalid_profile");
}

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
