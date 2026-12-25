//! Context-size notices: persisted observations, `run wait` outcomes and
//! `run show`/`run list` views, including scripted Pi and Claude workers.

use std::os::unix::fs::PermissionsExt as _;
use std::path::Path;
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use serde_json::{json, Value};
use tempfile::TempDir;

mod common;
use common::{NativeSpawnTools, TestHome};

fn bin(home: &TempDir) -> Command {
    let mut command = Command::new(env!("CARGO_BIN_EXE_taskfleet"));
    command
        .env("TASKFLEET_HOME", home.path())
        .env("HOME", home.path())
        .env("TASKFLEET_TEST_SKIP_MATERIALIZE", "1");
    command
}

fn run_ok(command: &mut Command) -> Value {
    let output = command.output().expect("spawn");
    assert!(
        output.status.success(),
        "exit={:?} stderr={}",
        output.status,
        String::from_utf8_lossy(&output.stderr)
    );
    serde_json::from_slice(&output.stdout).expect("valid JSON")
}

fn run_exit(command: &mut Command, want: i32) -> Value {
    let output = command.output().expect("spawn");
    let code = output.status.code().expect("exit code");
    assert_eq!(
        code,
        want,
        "want exit {want}, got {code}; stderr={}",
        String::from_utf8_lossy(&output.stderr)
    );
    serde_json::from_slice(&output.stdout).expect("valid JSON")
}

fn create_skip(home: &TempDir, title: &str) -> String {
    run_ok(bin(home).args([
        "--output", "json", "run", "create", "--kind", "spinoff", "--title", title,
    ]))["data"]["run_id"]
        .as_str()
        .unwrap()
        .to_string()
}

fn write_json(path: &Path, value: &Value) {
    std::fs::write(path, serde_json::to_vec(value).unwrap()).unwrap();
}

fn event_create(home: &TempDir, run_id: &str, kind: &str, data: Value) {
    let scratch = TempDir::new().unwrap();
    let file = scratch.path().join("data.json");
    write_json(&file, &data);
    run_ok(bin(home).args([
        "--output",
        "json",
        "event",
        "create",
        run_id,
        "--kind",
        kind,
        "--node-id",
        "n-0001",
        "--from-file",
        file.to_str().unwrap(),
    ]));
}

fn context_event(tokens: u64, observed_at: &str) -> Value {
    json!({
        "attempt": 0,
        "tokens": tokens,
        "model": "provider/model",
        "turns": 3,
        "observed_at": observed_at
    })
}

fn wait_outcome(home: &TempDir, run_id: &str, want_exit: i32) -> Value {
    let mut command = bin(home);
    command.args(["--output", "json", "run", "wait", run_id, "--timeout", "3s"]);
    run_exit(&mut command, want_exit)
}

#[test]
fn wait_reports_each_threshold_once_and_survives_new_waits() {
    let home = TestHome::new();
    std::fs::write(
        home.path().join("config.toml"),
        "[context]\nthresholds = [1000, 2000]\n",
    )
    .unwrap();
    let run_id = create_skip(&home, "context wait");
    event_create(&home, &run_id, "node.created", json!({"kind": "spinoff"}));

    // Unknown before any observation, and never zero.
    let shown = run_ok(bin(&home).args(["--output", "json", "run", "show", &run_id]));
    assert_eq!(shown["data"]["context_size"]["known"], false);
    assert!(shown["data"]["context_size"]["tokens"].is_null());
    let listed = run_ok(bin(&home).args(["--output", "json", "run", "list"]));
    let row = listed["data"]["runs"]
        .as_array()
        .unwrap()
        .iter()
        .find(|row| row["run_id"] == run_id)
        .unwrap();
    assert_eq!(row["context_size"]["known"], false);
    assert!(row["context_size"]["tokens"].is_null());

    // Passing both thresholds while nobody waits: the next waits deliver each
    // threshold once, in order, and then wait no longer returns for them.
    event_create(
        &home,
        &run_id,
        "worker.context",
        context_event(2500, "2026-12-24T12:00:00Z"),
    );
    let shown = run_ok(bin(&home).args(["--output", "json", "run", "show", &run_id]));
    assert_eq!(shown["data"]["context_size"]["known"], true);
    assert_eq!(shown["data"]["context_size"]["tokens"], 2500);

    let first = wait_outcome(&home, &run_id, 5);
    assert_eq!(first["data"]["outcome"], "context-size");
    let notice = &first["data"]["runs"][0]["context_size_notice"];
    assert_eq!(notice["threshold"], 1000);
    assert_eq!(notice["tokens"], 2500);
    assert_eq!(notice["model"], "provider/model");
    assert_eq!(notice["turns"], 3);
    assert!(notice["last_commit_at"].is_null());

    let second = wait_outcome(&home, &run_id, 5);
    assert_eq!(second["data"]["outcome"], "context-size");
    assert_eq!(
        second["data"]["runs"][0]["context_size_notice"]["threshold"],
        2000
    );

    let mut timed = bin(&home);
    timed.args([
        "--output",
        "json",
        "run",
        "wait",
        &run_id,
        "--timeout",
        "300ms",
    ]);
    let third = run_exit(&mut timed, 2);
    assert_eq!(third["data"]["outcome"], "timed-out");
}

#[test]
fn concurrent_waiters_report_a_threshold_only_once() {
    let home = TestHome::new();
    std::fs::write(
        home.path().join("config.toml"),
        "[context]\nthresholds = [1000]\n",
    )
    .unwrap();
    let run_id = create_skip(&home, "concurrent context wait");
    event_create(&home, &run_id, "node.created", json!({"kind": "spinoff"}));
    event_create(
        &home,
        &run_id,
        "worker.context",
        context_event(1500, "2026-12-24T12:00:00Z"),
    );
    let spawn = |timeout: &str| {
        Command::new(env!("CARGO_BIN_EXE_taskfleet"))
            .env("TASKFLEET_HOME", home.path())
            .env("HOME", home.path())
            .env("TASKFLEET_TEST_SKIP_MATERIALIZE", "1")
            .args([
                "--output",
                "json",
                "run",
                "wait",
                &run_id,
                "--timeout",
                timeout,
            ])
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap()
    };
    let a = spawn("3s");
    let b = spawn("3s");
    let out_a = a.wait_with_output().unwrap();
    let out_b = b.wait_with_output().unwrap();
    let codes = [out_a.status.code().unwrap(), out_b.status.code().unwrap()];
    assert!(
        codes.contains(&5),
        "one waiter must receive the notice: {codes:?} a={} b={}",
        String::from_utf8_lossy(&out_a.stderr),
        String::from_utf8_lossy(&out_b.stderr)
    );
    assert_eq!(
        codes.iter().filter(|code| **code == 5).count(),
        1,
        "threshold delivered twice: {codes:?}"
    );
}

fn wait_until_event(events: &Path, kind: &str) {
    let deadline = Instant::now() + Duration::from_secs(20);
    while Instant::now() < deadline {
        let text = std::fs::read_to_string(events).unwrap_or_default();
        if text.lines().any(|line| {
            serde_json::from_str::<Value>(line).is_ok_and(|event| event["kind"] == kind)
        }) {
            return;
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    panic!(
        "timed out waiting for {kind}: {}",
        std::fs::read_to_string(events).unwrap_or_default()
    );
}

fn executable(path: &Path, body: &str) {
    std::fs::write(path, body).unwrap();
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o755)).unwrap();
}

fn native_create(
    home: &TestHome,
    tools: &NativeSpawnTools,
    worktree: &Path,
    title: &str,
) -> String {
    let mut create = Command::new(env!("CARGO_BIN_EXE_taskfleet"));
    create
        .env("TASKFLEET_HOME", home.path())
        .env("HOME", home.path());
    tools.configure(&mut create, worktree, "headless");
    create.args([
        "--output",
        "json",
        "run",
        "create",
        "--source-branch",
        "main",
        "--source-repo",
        tools.repo_path().to_str().unwrap(),
        "--kind",
        "spinoff",
        "--headless",
        "--title",
        title,
        "--task",
        "work",
    ]);
    let created = run_ok(&mut create);
    created["data"]["run_id"].as_str().unwrap().to_string()
}

#[test]
fn scripted_pi_worker_crosses_two_thresholds() {
    let home = TestHome::new();
    let tools = NativeSpawnTools::new();
    let scratch = TempDir::new().unwrap();
    let worker = scratch.path().join("pi-worker.sh");
    executable(
        &worker,
        r#"#!/bin/sh
session=
while [ "$#" -gt 0 ]; do
  case "$1" in
    --session) session=$2; shift 2 ;;
    *) shift ;;
  esac
done
printf '%s\n' '{"type":"message","id":"a1","timestamp":"2026-12-24T12:00:00Z","message":{"role":"assistant","provider":"p","model":"m","usage":{"input":100,"output":20,"cacheRead":20,"cacheWrite":10},"stopReason":"stop"}}' >> "$session"
sleep 1
printf '%s\n' '{"type":"message","id":"a2","timestamp":"2026-12-24T12:01:00Z","message":{"role":"assistant","provider":"p","model":"m","usage":{"input":200,"output":30,"cacheRead":10,"cacheWrite":10},"stopReason":"stop"}}' >> "$session"
sleep 60
"#,
    );
    std::fs::write(
        home.path().join("config.toml"),
        format!(
            r#"[profiles.ctx-pi]
description="context pi fixture"
capability="fast"
residency="local"
agents=[{{harness="pi",command=["{}"],telemetry="worker-v1"}}]
[profile]
default="ctx-pi"
[context]
thresholds = [100, 200]
"#,
            worker.display()
        ),
    )
    .unwrap();
    let worktree = tools.worktree("ctx-pi");
    let run_id = native_create(&home, &tools, &worktree, "scripted pi context");
    let first = wait_outcome(&home, &run_id, 5);
    assert_eq!(first["data"]["outcome"], "context-size");
    assert_eq!(
        first["data"]["runs"][0]["context_size_notice"]["threshold"],
        100
    );
    let second = wait_outcome(&home, &run_id, 5);
    assert_eq!(second["data"]["outcome"], "context-size");
    let notice = &second["data"]["runs"][0]["context_size_notice"];
    assert_eq!(notice["threshold"], 200);
    assert_eq!(notice["tokens"], 250);
    assert_eq!(notice["model"], "p/m");
    assert_eq!(notice["turns"], 2);
    let events = home.path().join("runs").join(&run_id).join("events.jsonl");
    wait_until_event(&events, "worker.context");
    let _ = bin(&home)
        .args(["run", "cancel", &run_id, "--reason", "test done"])
        .output();
}

#[test]
fn scripted_claude_worker_crosses_two_thresholds() {
    let home = TestHome::new();
    let tools = NativeSpawnTools::new();
    let scratch = TempDir::new().unwrap();
    let transcript = scratch.path().join("claude-session.jsonl");
    let worker = scratch.path().join("claude-worker.sh");
    executable(
        &worker,
        r#"#!/bin/sh
settings=
sid=
while [ "$#" -gt 0 ]; do
  case "$1" in
    --settings) settings=$2; shift 2 ;;
    --session-id) sid=$2; shift 2 ;;
    *) shift ;;
  esac
done
extract() {
  printf '%s' "$settings" | sed -n "s/.*'--$1' '\\([^']*\\)'.*/\\1/p"
}
run_id=$(extract run-id)
node_id=$(extract node-id)
attempt=$(extract attempt)
state_root=$(extract state-root)
: > "$CTX_CLAUDE_TRANSCRIPT"
printf '%s\n' '{"type":"assistant","timestamp":"2026-12-24T12:00:00Z","message":{"role":"assistant","model":"claude-fixture","usage":{"input_tokens":100,"output_tokens":20,"cache_read_input_tokens":20,"cache_creation_input_tokens":10}}}' >> "$CTX_CLAUDE_TRANSCRIPT"
printf '{"session_id":"%s","hook_event_name":"SessionStart","transcript_path":"%s"}\n' "$sid" "$CTX_CLAUDE_TRANSCRIPT" | "$CTX_BIN" claude-hook --state-root "$state_root" --run-id "$run_id" --node-id "$node_id" --attempt "$attempt" --session-id "$sid" --inbox-accept
sleep 1
printf '%s\n' '{"type":"assistant","timestamp":"2026-12-24T12:01:00Z","message":{"role":"assistant","model":"claude-fixture","usage":{"input_tokens":200,"output_tokens":30,"cache_read_input_tokens":10,"cache_creation_input_tokens":10}}}' >> "$CTX_CLAUDE_TRANSCRIPT"
printf '{"session_id":"%s","hook_event_name":"Stop","transcript_path":"%s"}\n' "$sid" "$CTX_CLAUDE_TRANSCRIPT" | "$CTX_BIN" claude-hook --state-root "$state_root" --run-id "$run_id" --node-id "$node_id" --attempt "$attempt" --session-id "$sid" --inbox-accept
sleep 60
"#,
    );
    std::fs::write(
        home.path().join("config.toml"),
        format!(
            r#"[profiles.ctx-claude]
description="context claude fixture"
capability="fast"
residency="local"
agents=[{{harness="claude",command=["{}"]}}]
[profile]
default="ctx-claude"
[context]
thresholds = [100, 200]
"#,
            worker.display()
        ),
    )
    .unwrap();
    let worktree = tools.worktree("ctx-claude");
    let mut create = Command::new(env!("CARGO_BIN_EXE_taskfleet"));
    create
        .env("TASKFLEET_HOME", home.path())
        .env("HOME", home.path())
        .env("CTX_CLAUDE_TRANSCRIPT", &transcript)
        .env("CTX_BIN", env!("CARGO_BIN_EXE_taskfleet"));
    tools.configure(&mut create, &worktree, "headless");
    create.args([
        "--output",
        "json",
        "run",
        "create",
        "--source-branch",
        "main",
        "--source-repo",
        tools.repo_path().to_str().unwrap(),
        "--kind",
        "spinoff",
        "--headless",
        "--title",
        "scripted claude context",
        "--task",
        "work",
    ]);
    let created = run_ok(&mut create);
    let run_id = created["data"]["run_id"].as_str().unwrap().to_string();
    let first = wait_outcome(&home, &run_id, 5);
    assert_eq!(first["data"]["outcome"], "context-size");
    assert_eq!(
        first["data"]["runs"][0]["context_size_notice"]["threshold"],
        100
    );
    let second = wait_outcome(&home, &run_id, 5);
    assert_eq!(second["data"]["outcome"], "context-size");
    let notice = &second["data"]["runs"][0]["context_size_notice"];
    assert_eq!(notice["threshold"], 200);
    assert_eq!(notice["tokens"], 250);
    assert_eq!(notice["model"], "claude-fixture");
    assert_eq!(notice["turns"], 2);
    let _ = bin(&home)
        .args(["run", "cancel", &run_id, "--reason", "test done"])
        .output();
}

#[test]
fn small_window_compaction_growth_and_last_commit_are_reported() {
    let home = TestHome::new();
    std::fs::write(
        home.path().join("config.toml"),
        "[context]\nthresholds = [1000, 5000]\n[context.windows]\n\"provider/model\" = 4000\n",
    )
    .unwrap();
    let run_id = create_skip(&home, "window context");
    let repo = TempDir::new().unwrap();
    for args in [
        vec!["init", "-q", "-b", "main"],
        vec!["config", "user.name", "Fixture"],
        vec!["config", "user.email", "fixture@example.invalid"],
        vec!["commit", "--allow-empty", "-qm", "base"],
    ] {
        let status = Command::new("git")
            .current_dir(repo.path())
            .args(args)
            .status()
            .unwrap();
        assert!(status.success());
    }
    let base = String::from_utf8(
        Command::new("git")
            .current_dir(repo.path())
            .args(["rev-parse", "HEAD"])
            .output()
            .unwrap()
            .stdout,
    )
    .unwrap();
    event_create(
        &home,
        &run_id,
        "node.created",
        json!({"kind": "spinoff", "worktree_path": repo.path(), "base_sha": base.trim()}),
    );
    event_create(
        &home,
        &run_id,
        "worker.context",
        context_event(1500, "2026-12-24T12:00:00Z"),
    );
    let first = wait_outcome(&home, &run_id, 5);
    let notice = &first["data"]["runs"][0]["context_size_notice"];
    assert_eq!(notice["threshold"], 1000);
    assert_eq!(notice["window"], 4000);
    assert!(
        notice["last_commit_at"].is_null(),
        "base commit must not be reported as worker commit"
    );
    std::fs::write(repo.path().join("worker-work"), "work").unwrap();
    for args in [
        vec!["add", "worker-work"],
        vec!["commit", "-qm", "worker commit"],
    ] {
        let status = Command::new("git")
            .current_dir(repo.path())
            .args(args)
            .status()
            .unwrap();
        assert!(status.success());
    }

    event_create(
        &home,
        &run_id,
        "worker.context",
        context_event(3500, "2026-12-24T12:05:00Z"),
    );
    let second = wait_outcome(&home, &run_id, 5);
    let notice = &second["data"]["runs"][0]["context_size_notice"];
    assert_eq!(notice["threshold"], 3400);
    assert_eq!(notice["growth_tokens"], 2000);
    assert_eq!(notice["growth_secs"], 300);
    assert_eq!(notice["growth_tokens_per_minute"], 400);
    assert!(notice["last_commit_at"].is_string());

    // Compaction drops the size; the earlier thresholds stay delivered, so
    // growing back past them does not report them again.
    event_create(
        &home,
        &run_id,
        "worker.context",
        context_event(500, "2026-12-24T12:06:00Z"),
    );
    let shown = run_ok(bin(&home).args(["--output", "json", "run", "show", &run_id]));
    assert_eq!(shown["data"]["context_size"]["tokens"], 500);
    assert_eq!(shown["data"]["context_size"]["compacted"], true);
    assert_eq!(shown["data"]["context_size"]["compacted_from"], 3500);
    event_create(
        &home,
        &run_id,
        "worker.context",
        context_event(3600, "2026-12-24T12:07:00Z"),
    );
    let mut timed = bin(&home);
    timed.args([
        "--output",
        "json",
        "run",
        "wait",
        &run_id,
        "--timeout",
        "300ms",
    ]);
    assert_eq!(run_exit(&mut timed, 2)["data"]["outcome"], "timed-out");
}
