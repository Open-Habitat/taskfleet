//! Integration tests for a worker's blocking question to its parent
//! (`node ask` / `run answer` / `run escalate`, ADR 0004).
//!
//! Runs are synthesized through the sanctioned write path (`run create
//! --skip-materialize` + `event create node.created`), so no supervisor is
//! spawned; the commands under test are plain processes, as they are for a
//! real worker in any harness. The complete spawned Claude round trip lives in
//! `e2e_spinoff.rs`.

use std::path::Path;
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

use serde_json::{json, Value};
use tempfile::TempDir;

mod common;
use common::TestHome;

fn bin(home: &Path) -> Command {
    let mut c = Command::new(env!("CARGO_BIN_EXE_taskfleet"));
    c.env("TASKFLEET_HOME", home)
        .env("HOME", home)
        .env("TASKFLEET_TEST_SKIP_MATERIALIZE", "1");
    c
}

/// Run expecting exit `want`; return the stdout envelope (outcome) or, for an
/// error, the stderr envelope.
fn run_exit(cmd: &mut Command, want: i32) -> Value {
    let out = cmd.output().expect("spawn");
    let code = out.status.code().expect("exit code");
    assert_eq!(
        code,
        want,
        "want exit {want}, got {code}; stdout={} stderr={}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    if out.stdout.is_empty() {
        let stderr = String::from_utf8(out.stderr).unwrap();
        serde_json::from_str(stderr.lines().last().unwrap()).expect("error envelope")
    } else {
        serde_json::from_slice(&out.stdout).expect("stdout JSON")
    }
}

fn pending_run(home: &Path) -> String {
    let v = run_exit(
        bin(home).args([
            "--output", "json", "run", "create", "--kind", "spinoff", "--title", "ask",
        ]),
        0,
    );
    let id = v["data"]["run_id"].as_str().unwrap().to_string();
    event(home, &id, "node.created", json!({"kind": "spinoff"}));
    id
}

fn event(home: &Path, run_id: &str, kind: &str, data: Value) {
    let keep = TempDir::new().unwrap();
    let f = keep.path().join("data.json");
    std::fs::write(&f, data.to_string()).unwrap();
    run_exit(
        bin(home).args([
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
            f.to_str().unwrap(),
        ]),
        0,
    );
}

fn ask(home: &Path, run_id: &str, key: &str, extra: &[&str]) -> Command {
    let mut c = bin(home);
    c.args([
        "--output",
        "json",
        "node",
        "ask",
        run_id,
        "n-0001",
        "--question",
        "Drop the v1 API?",
        "--option",
        "keep",
        "--option",
        "drop",
        "--default",
        "keep",
        "--idempotency-key",
        key,
    ]);
    c.args(extra);
    c
}

fn events(home: &Path, run_id: &str) -> Vec<Value> {
    std::fs::read_to_string(home.join("runs").join(run_id).join("events.jsonl"))
        .unwrap()
        .lines()
        .map(|l| serde_json::from_str(l).unwrap())
        .collect()
}

fn count(home: &Path, run_id: &str, kind: &str) -> usize {
    events(home, run_id)
        .iter()
        .filter(|e| e["kind"] == kind)
        .count()
}

fn wait_for_open_ask(home: &Path, run_id: &str) -> u64 {
    let deadline = Instant::now() + Duration::from_secs(20);
    while Instant::now() < deadline {
        let shown = run_exit(
            bin(home).args(["--output", "json", "run", "show", run_id]),
            0,
        );
        if let Some(id) = shown["data"]["open_ask"]["ask_id"].as_u64() {
            return id;
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    panic!("no open ask appeared");
}

fn finish(child: Child, want: i32) -> Value {
    let out = child.wait_with_output().unwrap();
    assert_eq!(
        out.status.code(),
        Some(want),
        "stdout={} stderr={}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    serde_json::from_slice(&out.stdout).unwrap()
}

/// A worker asks and blocks; the parent's default `run wait` returns at once
/// on the question, the parent answers, and the blocked command exits 0 with
/// the answer. A re-invocation with the same key (a killed command) re-attaches
/// to the same, already answered, question.
#[test]
fn worker_asks_parent_waits_answers_and_worker_continues() {
    let home = TestHome::new();
    let id = pending_run(home.path());
    let worker = ask(home.path(), &id, "api-v1", &["--wait", "30s"])
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let ask_id = wait_for_open_ask(home.path(), &id);

    let start = Instant::now();
    let waited = run_exit(
        bin(home.path()).args(["--output", "json", "run", "wait", &id, "--timeout", "20s"]),
        0,
    );
    assert!(
        start.elapsed() < Duration::from_secs(10),
        "no grace for a question"
    );
    let run = &waited["data"]["runs"][0];
    assert_eq!(run["asked"], true);
    assert_eq!(run["open_ask"]["ask_id"], ask_id);
    assert_eq!(run["open_ask"]["state"], "open");
    assert_eq!(run["open_ask"]["default"], "keep");
    assert_eq!(
        run["awaiting_input"], false,
        "a question is not awaiting_input"
    );
    // --terminal ignores questions.
    run_exit(
        bin(home.path()).args([
            "--output",
            "json",
            "run",
            "wait",
            &id,
            "--terminal",
            "--timeout",
            "1s",
        ]),
        2,
    );
    // An option that does not exist is refused without closing the question.
    let bad = run_exit(
        bin(home.path()).args([
            "--output",
            "json",
            "run",
            "answer",
            &id,
            "--ask",
            &ask_id.to_string(),
            "--choice",
            "maybe",
        ]),
        1,
    );
    assert_eq!(bad["error"]["code"], "invalid_choice");

    let answered = run_exit(
        bin(home.path()).args([
            "--output",
            "json",
            "run",
            "answer",
            &id,
            "--ask",
            &ask_id.to_string(),
            "--choice",
            "drop",
            "--decided-by",
            "person",
        ]),
        0,
    );
    assert_eq!(answered["data"]["outcome"], "answered");
    assert_eq!(answered["data"]["replayed"], false);

    let out = finish(worker, 0);
    assert_eq!(out["data"]["outcome"], "answered");
    assert_eq!(out["data"]["take"], "drop");
    assert_eq!(out["data"]["choice"], "drop");
    assert_eq!(out["data"]["decided_by"], "person");
    assert_eq!(out["data"]["ask_id"], ask_id);

    // Killed-and-re-run: same key re-attaches and reports the same answer.
    let again = run_exit(&mut ask(home.path(), &id, "api-v1", &["--wait", "1s"]), 0);
    assert_eq!(again["data"]["attached"], true);
    assert_eq!(again["data"]["ask_id"], ask_id);
    assert_eq!(again["data"]["take"], "drop");
    // An identical repeat answer is a replay; a different one is refused.
    let replay = run_exit(
        bin(home.path()).args([
            "--output",
            "json",
            "run",
            "answer",
            &id,
            "--ask",
            &ask_id.to_string(),
            "--choice",
            "drop",
            "--decided-by",
            "person",
        ]),
        0,
    );
    assert_eq!(replay["data"]["replayed"], true);
    let late = run_exit(
        bin(home.path()).args([
            "--output",
            "json",
            "run",
            "answer",
            &id,
            "--ask",
            &ask_id.to_string(),
            "--choice",
            "keep",
        ]),
        1,
    );
    assert_eq!(late["error"]["code"], "ask_closed");
    assert_eq!(count(home.path(), &id, "node.answered"), 1);
    assert_eq!(count(home.path(), &id, "node.asked"), 1);

    // The question no longer settles the wait; run show keeps last_ask.
    let shown = run_exit(
        bin(home.path()).args(["--output", "json", "run", "show", &id]),
        0,
    );
    assert!(shown["data"]["open_ask"].is_null());
    assert_eq!(shown["data"]["last_ask"]["outcome"], "answered");
    assert_eq!(shown["data"]["last_ask"]["decided_by"], "person");
    let listed = run_exit(
        bin(home.path()).args(["--output", "json", "run", "list"]),
        0,
    );
    assert_eq!(listed["data"]["runs"][0]["last_ask"]["ask_id"], ask_id);
}

#[test]
fn choice_with_text_delivers_one_schema_1_answer() {
    let home = TestHome::new();
    let id = pending_run(home.path());
    let option = "Add an alias (name it)";
    let worker = ask(
        home.path(),
        &id,
        "alias",
        &["--option", option, "--wait", "30s"],
    )
    .stdout(Stdio::piped())
    .stderr(Stdio::piped())
    .spawn()
    .unwrap();
    let ask_id = wait_for_open_ask(home.path(), &id);
    let answer = |choice: &str, text: &str, code| {
        run_exit(
            bin(home.path()).args([
                "--json",
                "run",
                "answer",
                &id,
                "--ask",
                &ask_id.to_string(),
                "--choice",
                choice,
                "--text",
                text,
            ]),
            code,
        )
    };
    let value = "example\nOn both platforms.";
    for (choice, text, error) in [
        ("unknown", value, "invalid_choice"),
        (option, " \n", "invalid_answer"),
        (option, &"x".repeat(16 * 1024), "invalid_answer"),
    ] {
        assert_eq!(answer(choice, text, 1)["error"]["code"], error);
    }
    assert_eq!(count(home.path(), &id, "node.answered"), 0);

    let expected = format!("Choice: {option}\n\n{value}");
    let first = answer(option, value, 0);
    assert_eq!(first["data"]["answer"], expected);
    assert_eq!(first["data"]["replayed"], false);
    let out = finish(worker, 0);
    assert_eq!(out["data"]["take"], expected);
    assert_eq!(out["data"]["answer"], expected);
    assert!(out["data"].get("choice").is_none());

    let replay = answer(option, value, 0);
    assert_eq!(replay["data"]["replayed"], true);
    assert_eq!(replay["data"]["event_seq"], first["data"]["event_seq"]);
    assert_eq!(
        answer(option, "different", 1)["error"]["code"],
        "ask_closed"
    );
    let logged: Vec<_> = events(home.path(), &id)
        .into_iter()
        .filter(|e| e["kind"] == "node.answered")
        .collect();
    assert_eq!(logged.len(), 1);
    assert_eq!(logged[0]["data"]["answer"], expected);
    assert!(logged[0]["data"].get("choice").is_none());
}

/// `--wait` bounds one invocation (exit 4, pending); re-running with the same
/// key attaches without moving the deadline. A different question while one
/// is open is refused, as is reusing the key for a different question.
#[test]
fn pending_reattach_keeps_deadline_and_one_question_per_node() {
    let home = TestHome::new();
    let id = pending_run(home.path());
    let first = run_exit(
        &mut ask(home.path(), &id, "k1", &["--wait", "0s", "--timeout", "1h"]),
        4,
    );
    assert_eq!(first["data"]["outcome"], "pending");
    assert_eq!(first["data"]["attached"], false);
    let expires = first["data"]["expires_at"].clone();
    std::thread::sleep(Duration::from_millis(1100));
    let second = run_exit(
        &mut ask(home.path(), &id, "k1", &["--wait", "0s", "--timeout", "7d"]),
        4,
    );
    assert_eq!(second["data"]["attached"], true);
    assert_eq!(second["data"]["ask_id"], first["data"]["ask_id"]);
    assert_eq!(
        second["data"]["expires_at"], expires,
        "deadline never moves"
    );

    let other = run_exit(&mut ask(home.path(), &id, "k2", &["--wait", "0s"]), 1);
    assert_eq!(other["error"]["code"], "ask_already_open");
    assert_eq!(other["error"]["details"]["ask_id"], first["data"]["ask_id"]);

    let mut conflict = bin(home.path());
    conflict.args([
        "--output",
        "json",
        "node",
        "ask",
        &id,
        "n-0001",
        "--question",
        "Something else?",
        "--default",
        "stop",
        "--idempotency-key",
        "k1",
        "--wait",
        "0s",
    ]);
    let conflict = run_exit(&mut conflict, 1);
    assert_eq!(conflict["error"]["code"], "idempotency_conflict");
    assert_eq!(count(home.path(), &id, "node.asked"), 1);

    // --default is required.
    let mut missing = bin(home.path());
    missing.args([
        "node",
        "ask",
        &id,
        "n-0001",
        "--question",
        "q",
        "--idempotency-key",
        "k3",
    ]);
    let out = missing.output().unwrap();
    assert!(!out.status.success());
}

/// With no answer the worker gets `timed_out` (exit 2) with its default at the
/// deadline; a later answer is refused and names the default taken. Exactly
/// one closing event exists.
#[test]
fn unanswered_question_times_out_to_default_and_late_answer_is_refused() {
    let home = TestHome::new();
    let id = pending_run(home.path());
    let out = run_exit(
        &mut ask(
            home.path(),
            &id,
            "t1",
            &["--timeout", "1s", "--wait", "20s"],
        ),
        2,
    );
    assert_eq!(out["data"]["outcome"], "timed_out");
    assert_eq!(out["data"]["take"], "keep");
    let ask_id = out["data"]["ask_id"].as_u64().unwrap();
    let late = run_exit(
        bin(home.path()).args([
            "--output",
            "json",
            "run",
            "answer",
            &id,
            "--ask",
            &ask_id.to_string(),
            "--text",
            "too late",
        ]),
        1,
    );
    assert_eq!(late["error"]["code"], "ask_closed");
    assert!(late["error"]["message"]
        .as_str()
        .unwrap()
        .contains("default: keep"));
    assert_eq!(late["error"]["details"]["took_default"], true);
    assert_eq!(count(home.path(), &id, "node.ask_timed_out"), 1);
    assert_eq!(count(home.path(), &id, "node.answered"), 0);
    // The worker may ask again after the first question closed.
    let next = run_exit(&mut ask(home.path(), &id, "t2", &["--wait", "0s"]), 4);
    assert_ne!(next["data"]["ask_id"], ask_id);
}

/// If the worker's command is gone when the deadline passes, readers derive
/// `expired`, the wait no longer returns for it, and the parent's late answer
/// itself records the single timeout and is refused.
#[test]
fn expired_question_without_worker_is_closed_by_the_late_answer() {
    let home = TestHome::new();
    let id = pending_run(home.path());
    let first = run_exit(
        &mut ask(
            home.path(),
            &id,
            "gone",
            &["--timeout", "1s", "--wait", "0s"],
        ),
        4,
    );
    let ask_id = first["data"]["ask_id"].as_u64().unwrap();
    std::thread::sleep(Duration::from_millis(1200));
    let shown = run_exit(
        bin(home.path()).args(["--output", "json", "run", "show", &id]),
        0,
    );
    assert_eq!(shown["data"]["open_ask"]["state"], "expired");
    run_exit(
        bin(home.path()).args(["--output", "json", "run", "wait", &id, "--timeout", "1s"]),
        2,
    );
    let late = run_exit(
        bin(home.path()).args([
            "--output",
            "json",
            "run",
            "answer",
            &id,
            "--ask",
            &ask_id.to_string(),
            "--choice",
            "drop",
        ]),
        1,
    );
    assert_eq!(late["error"]["code"], "ask_closed");
    assert_eq!(count(home.path(), &id, "node.ask_timed_out"), 1);
    // A re-attaching worker learns the timeout.
    let again = run_exit(&mut ask(home.path(), &id, "gone", &["--wait", "5s"]), 2);
    assert_eq!(again["data"]["take"], "keep");
}

/// `run escalate` keeps the question open, moves the deadline later, and stops
/// the question from returning the parent's `run wait`, so the parent can wait
/// again; the escalated question can still be answered.
#[test]
fn escalated_question_stops_returning_wait_and_can_be_answered_later() {
    let home = TestHome::new();
    let id = pending_run(home.path());
    let first = run_exit(
        &mut ask(
            home.path(),
            &id,
            "e1",
            &["--timeout", "10m", "--wait", "0s"],
        ),
        4,
    );
    let ask_id = first["data"]["ask_id"].as_u64().unwrap().to_string();
    run_exit(
        bin(home.path()).args(["--output", "json", "run", "wait", &id, "--timeout", "5s"]),
        0,
    );
    let esc = run_exit(
        bin(home.path()).args([
            "--output",
            "json",
            "run",
            "escalate",
            &id,
            "--ask",
            &ask_id,
            "--extend",
            "4h",
            "--note",
            "asked the person",
        ]),
        0,
    );
    assert_eq!(esc["data"]["open_ask"]["state"], "escalated");
    assert!(esc["data"]["open_ask"]["remaining_secs"].as_i64().unwrap() > 3 * 3600);
    let waited = run_exit(
        bin(home.path()).args(["--output", "json", "run", "wait", &id, "--timeout", "1s"]),
        2,
    );
    assert_eq!(waited["data"]["runs"][0]["open_ask"]["escalated"], true);
    assert!(waited["data"]["runs"][0]["asked"].is_null());
    run_exit(
        bin(home.path()).args([
            "--output",
            "json",
            "run",
            "answer",
            &id,
            "--ask",
            &ask_id,
            "--text",
            "Keep it one more release.",
        ]),
        0,
    );
    let got = run_exit(&mut ask(home.path(), &id, "e1", &["--wait", "5s"]), 0);
    assert_eq!(got["data"]["take"], "Keep it one more release.");
    assert_eq!(got["data"]["decided_by"], "agent");
}

/// The node ending while the worker waits closes the question as cancelled,
/// and the worker's command exits 3.
#[test]
fn node_ending_cancels_the_open_question() {
    let home = TestHome::new();
    let id = pending_run(home.path());
    let worker = ask(home.path(), &id, "c1", &["--wait", "30s"])
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    wait_for_open_ask(home.path(), &id);
    let keep = TempDir::new().unwrap();
    let report = keep.path().join("r.json");
    std::fs::write(&report, r#"{"success":false,"summary":"stopped"}"#).unwrap();
    run_exit(
        bin(home.path()).args([
            "--output",
            "json",
            "node",
            "report",
            &id,
            "n-0001",
            "--from-file",
            report.to_str().unwrap(),
        ]),
        0,
    );
    let out = finish(worker, 3);
    assert_eq!(out["data"]["outcome"], "cancelled");
    assert_eq!(out["data"]["cancel_reason"], "node.report");
    // Asking on an ended node does not open a question.
    let late = run_exit(&mut ask(home.path(), &id, "c2", &["--wait", "0s"]), 3);
    assert!(late["data"]["ask_id"].is_null());
    assert_eq!(count(home.path(), &id, "node.asked"), 1);
}

/// An answer racing the deadline leaves exactly one closing event, and both
/// commands report that one.
#[test]
fn answer_racing_the_deadline_leaves_one_closing_event() {
    let home = TestHome::new();
    for round in 0..3 {
        let id = pending_run(home.path());
        let worker = ask(
            home.path(),
            &id,
            "race",
            &["--timeout", "1s", "--wait", "20s"],
        )
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
        let ask_id = wait_for_open_ask(home.path(), &id).to_string();
        // Aim at the deadline.
        std::thread::sleep(Duration::from_millis(900 + round * 50));
        let answer = bin(home.path())
            .args([
                "--output", "json", "run", "answer", &id, "--ask", &ask_id, "--choice", "drop",
            ])
            .output()
            .unwrap();
        let out = worker.wait_with_output().unwrap();
        let worker_out: Value = serde_json::from_slice(&out.stdout).unwrap();
        let closes = count(home.path(), &id, "node.answered")
            + count(home.path(), &id, "node.ask_timed_out");
        assert_eq!(closes, 1, "exactly one closing event");
        if answer.status.success() {
            assert_eq!(out.status.code(), Some(0));
            assert_eq!(worker_out["data"]["outcome"], "answered");
        } else {
            assert_eq!(out.status.code(), Some(2));
            assert_eq!(worker_out["data"]["outcome"], "timed_out");
            let err: Value = serde_json::from_str(
                String::from_utf8_lossy(&answer.stderr)
                    .lines()
                    .last()
                    .unwrap(),
            )
            .unwrap();
            assert_eq!(err["error"]["code"], "ask_closed");
        }
    }
}

/// An unknown run is a usage error (exit 1), never exit 2, which an asking
/// worker reads as `timed_out`.
#[test]
fn unknown_run_is_exit_one_not_a_timeout() {
    let home = TestHome::new();
    let out = run_exit(
        &mut ask(
            home.path(),
            "01m7yhebct9x5jnnecf3d24mgz",
            "k",
            &["--wait", "0s"],
        ),
        1,
    );
    assert_eq!(out["error"]["code"], "run_not_found");
    let out = run_exit(
        bin(home.path()).args([
            "--output",
            "json",
            "run",
            "answer",
            "01m7yhebct9x5jnnecf3d24mgz",
            "--ask",
            "3",
            "--text",
            "x",
        ]),
        1,
    );
    assert_eq!(out["error"]["code"], "run_not_found");
}

/// A run made terminal while its node's question is still open refuses the
/// parent's answer, matching the worker, which reads it as cancelled.
#[test]
fn answer_after_the_run_ended_is_refused() {
    let home = TestHome::new();
    let id = pending_run(home.path());
    let first = run_exit(&mut ask(home.path(), &id, "r1", &["--wait", "0s"]), 4);
    let ask_id = first["data"]["ask_id"].as_u64().unwrap().to_string();
    let keep = TempDir::new().unwrap();
    let f = keep.path().join("s.json");
    std::fs::write(&f, r#"{"status":"cancelled"}"#).unwrap();
    run_exit(
        bin(home.path()).args([
            "--output",
            "json",
            "event",
            "create",
            &id,
            "--kind",
            "run.status",
            "--from-file",
            f.to_str().unwrap(),
        ]),
        0,
    );
    let refused = run_exit(
        bin(home.path()).args([
            "--output", "json", "run", "answer", &id, "--ask", &ask_id, "--choice", "drop",
        ]),
        1,
    );
    assert_eq!(refused["error"]["code"], "ask_closed");
    assert_eq!(refused["error"]["details"]["outcome"], "cancelled");
    assert_eq!(count(home.path(), &id, "node.answered"), 0);
    let worker = run_exit(&mut ask(home.path(), &id, "r1", &["--wait", "0s"]), 3);
    assert_eq!(worker["data"]["outcome"], "cancelled");
}

/// Replaying an identical answer still succeeds after a later question has
/// closed and replaced `last_ask`; a different answer is refused as closed.
#[test]
fn answer_replay_survives_a_later_question() {
    let home = TestHome::new();
    let id = pending_run(home.path());
    let a = run_exit(&mut ask(home.path(), &id, "a", &["--wait", "0s"]), 4);
    let a_id = a["data"]["ask_id"].as_u64().unwrap().to_string();
    let answer = |ask: &str, choice: &str, want: i32| {
        run_exit(
            bin(home.path()).args([
                "--output", "json", "run", "answer", &id, "--ask", ask, "--choice", choice,
            ]),
            want,
        )
    };
    answer(&a_id, "drop", 0);
    let b = run_exit(&mut ask(home.path(), &id, "b", &["--wait", "0s"]), 4);
    let b_id = b["data"]["ask_id"].as_u64().unwrap().to_string();
    answer(&b_id, "keep", 0);
    let replay = answer(&a_id, "drop", 0);
    assert_eq!(replay["data"]["replayed"], true);
    let other = answer(&a_id, "keep", 1);
    assert_eq!(other["error"]["code"], "ask_closed");
    assert_eq!(other["error"]["details"]["outcome"], "answered");
    assert_eq!(count(home.path(), &id, "node.answered"), 2);
}

/// A writer that crashed after appending its closing event but before
/// updating the projection is replayed before the next decision, so a second
/// answer is refused instead of appending a second closing event.
#[test]
fn unprojected_closing_event_is_replayed_before_answering() {
    let home = TestHome::new();
    let id = pending_run(home.path());
    let first = run_exit(&mut ask(home.path(), &id, "crash", &["--wait", "0s"]), 4);
    let ask_id = first["data"]["ask_id"].as_u64().unwrap();
    let log = home.path().join("runs").join(&id).join("events.jsonl");
    let last: Value = serde_json::from_str(
        std::fs::read_to_string(&log)
            .unwrap()
            .lines()
            .last()
            .unwrap(),
    )
    .unwrap();
    let line = json!({
        "ts": rfc3339_now(),
        "seq": last["seq"].as_u64().unwrap() + 1,
        "kind": "node.answered",
        "run_id": id,
        "node_id": "n-0001",
        "idempotency_key": null,
        "data": {"ask_id": ask_id, "choice": "drop", "decided_by": "agent"},
    });
    let mut text = std::fs::read_to_string(&log).unwrap();
    text.push_str(&line.to_string());
    text.push('\n');
    std::fs::write(&log, text).unwrap();
    let refused = run_exit(
        bin(home.path()).args([
            "--output",
            "json",
            "run",
            "answer",
            &id,
            "--ask",
            &ask_id.to_string(),
            "--choice",
            "keep",
        ]),
        1,
    );
    assert_eq!(refused["error"]["code"], "ask_closed");
    assert_eq!(count(home.path(), &id, "node.answered"), 1);
    let worker = run_exit(&mut ask(home.path(), &id, "crash", &["--wait", "0s"]), 0);
    assert_eq!(worker["data"]["take"], "drop");
}

fn rfc3339_now() -> String {
    format!("{:.9}", jiff::Timestamp::now())
}

/// A retried worker attempt that reuses a key asks afresh; it does not attach
/// to the previous attempt's question, which the retry cancelled.
#[test]
fn retried_attempt_reusing_a_key_asks_afresh() {
    let home = TestHome::new();
    let id = pending_run(home.path());
    let first = run_exit(&mut ask(home.path(), &id, "same", &["--wait", "0s"]), 4);
    // `event create` does not accept `node.retry`; append it raw and let the
    // next locked command replay it, as it would a supervisor's retry.
    raw_append(home.path(), &id, "node.retry", json!({"attempt": 1}));
    let second = run_exit(&mut ask(home.path(), &id, "same", &["--wait", "0s"]), 4);
    assert_eq!(second["data"]["attached"], false);
    assert_ne!(second["data"]["ask_id"], first["data"]["ask_id"]);
    assert_eq!(count(home.path(), &id, "node.asked"), 2);
}

/// Append one event line to the log without projecting it: the state a writer
/// leaves when it dies between the fsynced append and the projection commit.
fn raw_append(home: &Path, run_id: &str, kind: &str, data: Value) {
    let log = home.join("runs").join(run_id).join("events.jsonl");
    let mut text = std::fs::read_to_string(&log).unwrap();
    let last: Value = serde_json::from_str(text.lines().last().unwrap()).unwrap();
    let line = json!({
        "ts": rfc3339_now(),
        "seq": last["seq"].as_u64().unwrap() + 1,
        "kind": kind,
        "run_id": run_id,
        "node_id": "n-0001",
        "idempotency_key": null,
        "data": data,
    });
    text.push_str(&line.to_string());
    text.push('\n');
    std::fs::write(&log, text).unwrap();
}

/// A run created with `--no-parent` has nobody to answer: the question is
/// refused at once, whatever its timeout, and nothing enters the log.
#[test]
fn a_run_without_a_parent_refuses_the_question_at_once() {
    let home = TestHome::new();
    let v = run_exit(
        bin(home.path()).args([
            "--output",
            "json",
            "run",
            "create",
            "--kind",
            "spinoff",
            "--title",
            "ask",
            "--no-parent",
        ]),
        0,
    );
    let id = v["data"]["run_id"].as_str().unwrap().to_string();
    event(home.path(), &id, "node.created", json!({"kind": "spinoff"}));
    let shown = run_exit(
        bin(home.path()).args(["--output", "json", "run", "show", &id]),
        0,
    );
    assert_eq!(shown["data"]["manifest"]["no_parent"], true);

    let started = Instant::now();
    let out = run_exit(
        &mut ask(home.path(), &id, "k", &["--timeout", "30m", "--wait", "8m"]),
        1,
    );
    assert!(started.elapsed() < Duration::from_secs(30));
    assert_eq!(out["error"]["code"], "no_parent");
    let message = out["error"]["message"].as_str().unwrap();
    assert!(message.contains("nobody answers questions"), "{message}");
    assert!(message.contains("node report"), "{message}");
    assert_eq!(count(home.path(), &id, "node.asked"), 0);

    // The default is unchanged: a run created without the flag records
    // nothing and still accepts a question.
    let with_parent = pending_run(home.path());
    let shown = run_exit(
        bin(home.path()).args(["--output", "json", "run", "show", &with_parent]),
        0,
    );
    assert!(shown["data"]["manifest"].get("no_parent").is_none());
    let out = run_exit(
        &mut ask(home.path(), &with_parent, "k", &["--wait", "0s"]),
        4,
    );
    assert_eq!(out["data"]["outcome"], "pending");
}

/// `--no-parent` contradicts a run that names its parent or whose parent
/// relays every round.
#[test]
fn no_parent_conflicts_with_a_declared_parent_and_a_resident() {
    let home = TestHome::new();
    for extra in [
        &[
            "--parent-run-id",
            "01m7yhebct9x5jnnecf3d24mgz",
            "--parent-node-id",
            "n-0001",
        ][..],
        &["--resident", "--name", "helper"][..],
    ] {
        let out = bin(home.path())
            .args([
                "--output",
                "json",
                "run",
                "create",
                "--kind",
                "spinoff",
                "--title",
                "ask",
                "--no-parent",
            ])
            .args(extra)
            .output()
            .unwrap();
        assert!(!out.status.success(), "{extra:?}");
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert!(stderr.contains("--no-parent"), "{extra:?}: {stderr}");
    }
}
