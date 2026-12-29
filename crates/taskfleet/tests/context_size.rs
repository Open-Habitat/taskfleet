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

fn run_status(home: &TempDir, run_id: &str, status: &str) {
    let scratch = TempDir::new().unwrap();
    let file = scratch.path().join("data.json");
    write_json(&file, &json!({ "status": status }));
    run_ok(bin(home).args([
        "--output",
        "json",
        "event",
        "create",
        run_id,
        "--kind",
        "run.status",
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
fn wait_reports_the_highest_pending_notice_and_marks_lower_ones_given() {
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

    // Passing both thresholds while nobody waits: one wait reports the
    // highest and counts the lower one as given, so the next wait is silent.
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
    assert_eq!(notice["kind"], "size");
    assert_eq!(notice["threshold"], 2000);
    assert_eq!(notice["tokens"], 2500);
    assert_eq!(notice["model"], "provider/model");
    assert_eq!(notice["turns"], 3);
    assert!(notice["last_commit_at"].is_null());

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
    let second = run_exit(&mut timed, 2);
    assert_eq!(second["data"]["outcome"], "timed-out");
}

#[test]
fn known_large_window_reports_a_last_notice_besides_lower_thresholds() {
    let home = TestHome::new();
    std::fs::write(
        home.path().join("config.toml"),
        "[context]\nthresholds = [1000, 2000]\n[context.windows]\n\"provider/model\" = 10000\n",
    )
    .unwrap();
    let run_id = create_skip(&home, "large window context");
    event_create(&home, &run_id, "node.created", json!({"kind": "spinoff"}));
    event_create(
        &home,
        &run_id,
        "worker.context",
        context_event(9000, "2026-12-24T12:00:00Z"),
    );
    let first = wait_outcome(&home, &run_id, 5);
    assert_eq!(first["data"]["outcome"], "context-size");
    let notice = &first["data"]["runs"][0]["context_size_notice"];
    assert_eq!(notice["kind"], "window-end");
    assert_eq!(notice["threshold"], 8500);
    assert_eq!(notice["window"], 10000);
    assert_eq!(notice["tokens"], 9000);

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
    let second = run_exit(&mut timed, 2);
    assert_eq!(second["data"]["outcome"], "timed-out");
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
    wait_until_event_count(events, kind, 1);
}

fn wait_until_event_count(events: &Path, kind: &str, want: usize) {
    let deadline = Instant::now() + Duration::from_secs(20);
    while Instant::now() < deadline {
        let text = std::fs::read_to_string(events).unwrap_or_default();
        let count = text
            .lines()
            .filter(|line| {
                serde_json::from_str::<Value>(line).is_ok_and(|event| event["kind"] == kind)
            })
            .count();
        if count >= want {
            return;
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    panic!(
        "timed out waiting for {want} {kind} event(s): {}",
        std::fs::read_to_string(events).unwrap_or_default()
    );
}

fn wait_with(home: &TempDir, ids: &[&str], extra: &[&str], want_exit: i32) -> (Value, String) {
    let mut command = bin(home);
    command.args(["--output", "json", "run", "wait"]);
    command.args(ids);
    command.args(extra);
    let output = command.output().expect("spawn wait");
    let code = output.status.code().expect("exit code");
    assert_eq!(
        code,
        want_exit,
        "want exit {want_exit}, got {code}; stderr={}",
        String::from_utf8_lossy(&output.stderr)
    );
    let data = serde_json::from_slice(&output.stdout).expect("valid JSON");
    let stderr = String::from_utf8(output.stderr).expect("utf8 stderr");
    (data, stderr)
}

fn stderr_notices(stderr: &str) -> Vec<Value> {
    stderr
        .lines()
        .filter_map(|line| serde_json::from_str::<Value>(line).ok())
        .filter(|event| event["event"] == "context-size-notice")
        .collect()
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
    let gate = scratch.path().join("pi-gate");
    executable(
        &worker,
        &format!(
            r#"#!/bin/sh
session=
while [ "$#" -gt 0 ]; do
  case "$1" in
    --session) session=$2; shift 2 ;;
    *) shift ;;
  esac
done
printf '%s\n' '{{"type":"message","id":"a1","timestamp":"2026-12-24T12:00:00Z","message":{{"role":"assistant","provider":"p","model":"m","usage":{{"input":100,"output":20,"cacheRead":20,"cacheWrite":10}},"stopReason":"stop"}}}}' >> "$session"
while [ ! -f "{gate}" ]; do sleep 0.1; done
printf '%s\n' '{{"type":"message","id":"a2","timestamp":"2026-12-24T12:01:00Z","message":{{"role":"assistant","provider":"p","model":"m","usage":{{"input":200,"output":30,"cacheRead":10,"cacheWrite":10}},"stopReason":"stop"}}}}' >> "$session"
sleep 60
"#,
            gate = gate.display()
        ),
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
    let notice = &first["data"]["runs"][0]["context_size_notice"];
    assert_eq!(notice["kind"], "size");
    assert_eq!(notice["threshold"], 100);
    std::fs::write(&gate, "next").unwrap();
    let second = wait_outcome(&home, &run_id, 5);
    assert_eq!(second["data"]["outcome"], "context-size");
    let notice = &second["data"]["runs"][0]["context_size_notice"];
    assert_eq!(notice["kind"], "size");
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
    let start_gate = scratch.path().join("claude-start-gate");
    let gate = scratch.path().join("claude-gate");
    executable(
        &worker,
        &format!(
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
extract() {{
  printf '%s' "$settings" | sed -n "s/.*'--$1' '\\([^']*\\)'.*/\\1/p"
}}
run_id=$(extract run-id)
node_id=$(extract node-id)
attempt=$(extract attempt)
state_root=$(extract state-root)
while [ ! -f "{start_gate}" ]; do sleep 0.1; done
: > "$CTX_CLAUDE_TRANSCRIPT"
printf '%s\n' '{{"type":"assistant","timestamp":"2026-12-24T12:00:00Z","message":{{"role":"assistant","model":"claude-fixture","usage":{{"input_tokens":100,"output_tokens":20,"cache_read_input_tokens":20,"cache_creation_input_tokens":10}}}}}}' >> "$CTX_CLAUDE_TRANSCRIPT"
printf '{{"session_id":"%s","hook_event_name":"SessionStart","transcript_path":"%s"}}\n' "$sid" "$CTX_CLAUDE_TRANSCRIPT" | "$CTX_BIN" claude-hook --state-root "$state_root" --run-id "$run_id" --node-id "$node_id" --attempt "$attempt" --session-id "$sid" --inbox-accept
while [ ! -f "{gate}" ]; do sleep 0.1; done
printf '%s\n' '{{"type":"assistant","timestamp":"2026-12-24T12:01:00Z","message":{{"role":"assistant","model":"claude-fixture","usage":{{"input_tokens":200,"output_tokens":30,"cache_read_input_tokens":10,"cache_creation_input_tokens":10}}}}}}' >> "$CTX_CLAUDE_TRANSCRIPT"
printf '{{"session_id":"%s","hook_event_name":"Stop","transcript_path":"%s"}}\n' "$sid" "$CTX_CLAUDE_TRANSCRIPT" | "$CTX_BIN" claude-hook --state-root "$state_root" --run-id "$run_id" --node-id "$node_id" --attempt "$attempt" --session-id "$sid" --inbox-accept
sleep 60
"#,
            start_gate = start_gate.display(),
            gate = gate.display()
        ),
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
    std::fs::write(&start_gate, "go").unwrap();
    let first = wait_outcome(&home, &run_id, 5);
    assert_eq!(first["data"]["outcome"], "context-size");
    let notice = &first["data"]["runs"][0]["context_size_notice"];
    assert_eq!(notice["kind"], "size");
    assert_eq!(notice["threshold"], 100);
    std::fs::write(&gate, "next").unwrap();
    let second = wait_outcome(&home, &run_id, 5);
    assert_eq!(second["data"]["outcome"], "context-size");
    let notice = &second["data"]["runs"][0]["context_size_notice"];
    assert_eq!(notice["kind"], "size");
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
    assert_eq!(notice["kind"], "size");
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
    assert_eq!(notice["kind"], "window-end");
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

#[test]
fn ignore_context_notices_delivers_notice_alongside_any_settlement() {
    let home = TestHome::new();
    std::fs::write(
        home.path().join("config.toml"),
        "[context]\nthresholds = [1000]\n",
    )
    .unwrap();
    let notice_run = create_skip(&home, "notice run");
    event_create(
        &home,
        &notice_run,
        "node.created",
        json!({"kind": "spinoff"}),
    );
    event_create(
        &home,
        &notice_run,
        "worker.context",
        context_event(1500, "2026-12-24T12:00:00Z"),
    );
    let settled = create_skip(&home, "settled sibling");
    event_create(&home, &settled, "node.created", json!({"kind": "spinoff"}));
    run_status(&home, &settled, "done");

    let (data, stderr) = wait_with(
        &home,
        &[&notice_run, &settled],
        &[
            "--any",
            "--ignore-context-notices",
            "--poll-interval",
            "50ms",
            "--timeout",
            "3s",
        ],
        0,
    );
    assert_eq!(data["data"]["outcome"], "condition-met");
    let rows = data["data"]["runs"].as_array().unwrap();
    let notice_row = rows.iter().find(|r| r["run_id"] == notice_run).unwrap();
    let notices = notice_row["context_size_notices"].as_array().unwrap();
    assert_eq!(notices.len(), 1);
    assert_eq!(notices[0]["threshold"], 1000);
    assert!(notice_row["context_size_notice"].is_null());
    let events = stderr_notices(&stderr);
    assert_eq!(events.len(), 1, "stderr={stderr}");
    assert_eq!(events[0]["run_id"], notice_run);
    assert_eq!(events[0]["context_size_notice"]["threshold"], 1000);

    // The notice was claimed durably, so a default wait no longer returns 5.
    let (again, _) = wait_with(
        &home,
        &[&notice_run],
        &["--poll-interval", "50ms", "--timeout", "200ms"],
        2,
    );
    assert_eq!(again["data"]["outcome"], "timed-out");
}

#[test]
fn ignore_context_notices_works_with_timeout_check_in_and_restart() {
    let home = TestHome::new();
    std::fs::write(
        home.path().join("config.toml"),
        "[context]\nthresholds = [1000, 2000]\n",
    )
    .unwrap();
    let run_id = create_skip(&home, "restartable notice wait");
    event_create(&home, &run_id, "node.created", json!({"kind": "spinoff"}));
    event_create(
        &home,
        &run_id,
        "worker.context",
        context_event(1500, "2026-12-24T12:00:00Z"),
    );
    let (timed_out, stderr) = wait_with(
        &home,
        &[&run_id],
        &[
            "--ignore-context-notices",
            "--poll-interval",
            "50ms",
            "--timeout",
            "200ms",
        ],
        2,
    );
    assert_eq!(timed_out["data"]["outcome"], "timed-out");
    assert_eq!(
        timed_out["data"]["runs"][0]["context_size_notices"][0]["threshold"],
        1000
    );
    assert_eq!(stderr_notices(&stderr).len(), 1);

    // Restarting the wait neither tells the delivered notice again nor loses
    // the check-in outcome.
    let (check_in, stderr) = wait_with(
        &home,
        &[&run_id],
        &[
            "--ignore-context-notices",
            "--poll-interval",
            "50ms",
            "--timeout",
            "3s",
            "--check-in",
            "200ms",
        ],
        4,
    );
    assert_eq!(check_in["data"]["outcome"], "check-in");
    assert!(stderr_notices(&stderr).is_empty(), "stderr={stderr}");
    assert!(check_in["data"]["runs"][0]["context_size_notices"].is_null());

    // A later threshold is still delivered once on a restarted wait.
    event_create(
        &home,
        &run_id,
        "worker.context",
        context_event(2500, "2026-12-24T12:05:00Z"),
    );
    let (second, stderr) = wait_with(
        &home,
        &[&run_id],
        &[
            "--ignore-context-notices",
            "--poll-interval",
            "50ms",
            "--timeout",
            "200ms",
        ],
        2,
    );
    let notices = second["data"]["runs"][0]["context_size_notices"]
        .as_array()
        .unwrap();
    assert_eq!(notices.len(), 1);
    assert_eq!(notices[0]["threshold"], 2000);
    let events = stderr_notices(&stderr);
    assert_eq!(events.len(), 1);
    assert_eq!(events[0]["context_size_notice"]["threshold"], 2000);
}

#[test]
fn ignore_context_notices_streams_each_notice_and_keeps_them_all() {
    let home = TestHome::new();
    std::fs::write(
        home.path().join("config.toml"),
        "[context]\nthresholds = [1000, 2000]\n",
    )
    .unwrap();
    let run_id = create_skip(&home, "multiple notices");
    event_create(&home, &run_id, "node.created", json!({"kind": "spinoff"}));
    event_create(
        &home,
        &run_id,
        "worker.context",
        context_event(1500, "2026-12-24T12:00:00Z"),
    );
    let events = home.path().join("runs").join(&run_id).join("events.jsonl");
    let mut child = bin(&home);
    child.args([
        "--output",
        "json",
        "run",
        "wait",
        &run_id,
        "--ignore-context-notices",
        "--poll-interval",
        "50ms",
        "--timeout",
        "10s",
    ]);
    child.stdout(Stdio::piped()).stderr(Stdio::piped());
    let child = child.spawn().unwrap();

    wait_until_event_count(&events, "node.context_notice", 1);
    event_create(
        &home,
        &run_id,
        "worker.context",
        context_event(2500, "2026-12-24T12:05:00Z"),
    );
    wait_until_event_count(&events, "node.context_notice", 2);
    run_status(&home, &run_id, "done");

    let output = child.wait_with_output().unwrap();
    assert_eq!(output.status.code(), Some(0));
    let stderr = String::from_utf8(output.stderr).expect("utf8");
    let streamed = stderr_notices(&stderr);
    assert_eq!(streamed.len(), 2, "stderr={stderr}");
    assert_eq!(streamed[0]["context_size_notice"]["threshold"], 1000);
    assert_eq!(streamed[1]["context_size_notice"]["threshold"], 2000);
    let data: Value = serde_json::from_slice(&output.stdout).expect("valid JSON");
    assert_eq!(data["data"]["outcome"], "condition-met");
    let notices = data["data"]["runs"][0]["context_size_notices"]
        .as_array()
        .unwrap();
    assert_eq!(notices.len(), 2);
    assert_eq!(notices[0]["threshold"], 1000);
    assert_eq!(notices[1]["threshold"], 2000);
}

#[test]
fn ignore_context_notices_with_terminal_delivers_while_waiting_for_terminal() {
    let home = TestHome::new();
    std::fs::write(
        home.path().join("config.toml"),
        "[context]\nthresholds = [1000]\n",
    )
    .unwrap();
    let run_id = create_skip(&home, "terminal past notice");
    event_create(&home, &run_id, "node.created", json!({"kind": "spinoff"}));
    event_create(
        &home,
        &run_id,
        "worker.context",
        context_event(1500, "2026-12-24T12:00:00Z"),
    );
    let events = home.path().join("runs").join(&run_id).join("events.jsonl");
    let mut child = bin(&home);
    child.args([
        "--output",
        "json",
        "run",
        "wait",
        &run_id,
        "--terminal",
        "--ignore-context-notices",
        "--poll-interval",
        "50ms",
        "--timeout",
        "10s",
    ]);
    child.stdout(Stdio::piped()).stderr(Stdio::piped());
    let mut child = child.spawn().unwrap();

    wait_until_event_count(&events, "node.context_notice", 1);
    assert!(
        child.try_wait().unwrap().is_none(),
        "--terminal must keep waiting after a context notice"
    );
    run_status(&home, &run_id, "done");

    let output = child.wait_with_output().unwrap();
    assert_eq!(output.status.code(), Some(0));
    let stderr = String::from_utf8(output.stderr).expect("utf8");
    assert_eq!(stderr_notices(&stderr).len(), 1);
    let data: Value = serde_json::from_slice(&output.stdout).expect("valid JSON");
    assert_eq!(data["data"]["outcome"], "condition-met");
    assert_eq!(
        data["data"]["runs"][0]["context_size_notices"][0]["threshold"],
        1000
    );
}
