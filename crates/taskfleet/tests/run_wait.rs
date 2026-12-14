//! Integration tests for `taskfleet run wait`.
//!
//! These synthesize terminal manifests directly through the sanctioned write
//! path (`run create --skip-materialize` + `node report` + `event create
//! run.status`) rather than spawning real supervisors — the wait loop is a
//! read-only poll of `manifest.status`, so a live supervisor adds nothing but
//! latency and PTY pressure. No `#[file_serial]` gate is needed (no supervisor
//! is spawned); the `TestHome` fixture still reaps any stray process on drop.

use std::path::Path;
use std::process::{Command, Stdio};

use serde_json::{json, Value};
use tempfile::TempDir;

mod common;
use common::TestHome;

fn bin(home: &TempDir) -> Command {
    let mut c = Command::new(env!("CARGO_BIN_EXE_taskfleet"));
    c.env("TASKFLEET_HOME", home.path())
        .env("HOME", home.path());
    c.env("TASKFLEET_TEST_SKIP_MATERIALIZE", "1");
    c
}

fn run_ok(cmd: &mut Command) -> Value {
    let out = cmd.output().expect("spawn");
    assert!(
        out.status.success(),
        "exit={:?} stderr={}",
        out.status,
        String::from_utf8_lossy(&out.stderr)
    );
    serde_json::from_slice(&out.stdout).expect("stdout is valid JSON")
}

/// Run a command expecting a specific non-zero exit code, returning the parsed
/// stdout JSON (the data envelope — `run wait` emits it even on exit 2/3).
fn run_exit(cmd: &mut Command, want: i32) -> Value {
    let out = cmd.output().expect("spawn");
    let code = out.status.code().expect("exit code");
    assert_eq!(
        code,
        want,
        "want exit {want}, got {code}; stderr={}",
        String::from_utf8_lossy(&out.stderr)
    );
    serde_json::from_slice(&out.stdout).expect("stdout is valid JSON")
}

/// Run a command expecting an error envelope on stderr at `want` exit.
fn run_err(cmd: &mut Command, want: i32) -> Value {
    let out = cmd.output().expect("spawn");
    let code = out.status.code().expect("exit code");
    assert_eq!(code, want, "want exit {want}, got {code}");
    let stderr = String::from_utf8(out.stderr).expect("utf8");
    let last = stderr.lines().last().expect("stderr has at least one line");
    serde_json::from_str(last).expect("error envelope JSON")
}

fn create(home: &TempDir, kind: &str, title: &str) -> String {
    let v = run_ok(bin(home).args([
        "--output", "json", "run", "create", "--kind", kind, "--title", title,
    ]));
    v["data"]["run_id"]
        .as_str()
        .expect("run_id is string")
        .to_string()
}

/// Append one event via `event create`, writing `data` to a temp file.
fn event_create(home: &TempDir, run_id: &str, kind: &str, node_id: Option<&str>, data: Value) {
    let keep = TempDir::new().unwrap();
    let f = keep.path().join("data.json");
    std::fs::write(&f, serde_json::to_vec(&data).unwrap()).unwrap();
    let mut cmd = bin(home);
    cmd.args([
        "--output", "json", "event", "create", run_id, "--kind", kind,
    ]);
    if let Some(n) = node_id {
        cmd.args(["--node-id", n]);
    }
    cmd.args(["--from-file", f.to_str().unwrap()]);
    run_ok(&mut cmd);
}

fn add_node(home: &TempDir, run_id: &str, node_id: &str) {
    event_create(
        home,
        run_id,
        "node.created",
        Some(node_id),
        json!({ "kind": "spinoff" }),
    );
}

fn node_report(home: &TempDir, run_id: &str, node_id: &str, data: Value) {
    let keep = TempDir::new().unwrap();
    let f = keep.path().join("report.json");
    std::fs::write(&f, serde_json::to_vec(&data).unwrap()).unwrap();
    run_ok(bin(home).args([
        "--output",
        "json",
        "node",
        "report",
        run_id,
        node_id,
        "--from-file",
        f.to_str().unwrap(),
    ]));
}

/// Drive a fresh run to a terminal `manifest.status`, folding the given report
/// into node `n-0001`. `status` is the terminal `run.status` to stamp.
fn settle_run(home: &TempDir, title: &str, status: &str, report: Value) -> String {
    let run_id = create(home, "spinoff", title);
    add_node(home, &run_id, "n-0001");
    node_report(home, &run_id, "n-0001", report);
    event_create(
        home,
        &run_id,
        "run.status",
        None,
        json!({ "status": status }),
    );
    run_id
}

/// Forge a `node.created` for `n-0001` carrying a real worktree path + branch so
/// a stubbed `run merge` can resolve the branch. Mirrors `run_merge.rs`.
fn forge_worker_node(home: &TempDir, run_id: &str, worktree: &Path, branch: &str) {
    let node = home.path().join(format!("node-{run_id}.json"));
    std::fs::write(
        &node,
        serde_json::to_vec(&json!({
            "kind": "spinoff",
            "task": "x",
            "worktree_path": worktree.display().to_string(),
            "branch": branch,
            "tmux_session": "taskfleet",
            "tmux_window_id": "@42",
        }))
        .unwrap(),
    )
    .unwrap();
    run_ok(bin(home).args([
        "--output",
        "json",
        "event",
        "create",
        run_id,
        "--kind",
        "node.created",
        "--node-id",
        "n-0001",
        "--from-file",
        node.to_str().unwrap(),
    ]));
}

/// Drive a fresh run through a STUBBED `run merge` so it settles `done` with a
/// GENUINE `RunMerge`-origin terminal report (issue `retire-via-string`) — the
/// real merge authority, not a forged `via: "explicit-merge"` string pushed
/// through `node report` (which now strips `via` and stamps an `Agent` origin, so
/// it could never fabricate a merge). `summary` rides `--report-file`. No source
/// repo/branch is wired and the throwaway worktree is dropped before `run wait`
/// runs, so git verification yields nothing and `landed` falls back to the durable
/// merge marker (`report-marker`).
fn settle_merged_run(home: &TempDir, title: &str, summary: &str) -> String {
    let run_id = create(home, "spinoff", title);
    let gitroot = TempDir::new().unwrap();
    let repo = gitroot.path().join("repo");
    std::fs::create_dir(&repo).unwrap();
    let git = |cwd: &Path, args: &[&str]| {
        let out = Command::new("git")
            .current_dir(cwd)
            .args(args)
            .output()
            .unwrap();
        assert!(
            out.status.success(),
            "git {args:?}: {}",
            String::from_utf8_lossy(&out.stderr)
        );
    };
    git(&repo, &["init", "-q", "-b", "main"]);
    git(&repo, &["config", "user.name", "Fixture"]);
    git(&repo, &["config", "user.email", "fixture@example.invalid"]);
    git(&repo, &["commit", "--allow-empty", "-qm", "base"]);
    let worktree = gitroot.path().join("worker");
    git(
        &repo,
        &[
            "worktree",
            "add",
            "-q",
            "-b",
            "wt/test-merge",
            worktree.to_str().unwrap(),
        ],
    );
    std::fs::write(worktree.join("WORK"), "worker commit").unwrap();
    git(&worktree, &["add", "WORK"]);
    git(&worktree, &["commit", "-qm", "worker"]);
    forge_worker_node(home, &run_id, &worktree, "wt/test-merge");
    let scratch = TempDir::new().unwrap();
    let report = scratch.path().join("report.json");
    std::fs::write(
        &report,
        serde_json::to_vec(&json!({ "success": true, "summary": summary })).unwrap(),
    )
    .unwrap();
    run_ok(bin(home).args([
        "--output",
        "json",
        "run",
        "merge",
        &run_id,
        "--source",
        "main",
        "--report-file",
        report.to_str().unwrap(),
    ]));
    // Guard the typed merge-authority path: assert the terminal report `run merge`
    // wrote actually carries a `RunMerge` origin, not merely a legacy `via` string.
    // Without this, a regression to via-only stamping would still pass (the helper
    // honors the legacy fallback) and silently defeat the point of this issue.
    let events = home.path().join("runs").join(&run_id).join("events.jsonl");
    let report = std::fs::read_to_string(&events)
        .unwrap()
        .lines()
        .map(|l| serde_json::from_str::<Value>(l).unwrap())
        .find(|v| v["kind"] == "node.report")
        .expect("a terminal node.report was appended by run merge");
    assert_eq!(
        report["data"]["origin"]["kind"], "run-merge",
        "run merge must stamp a typed RunMerge origin: {report}"
    );

    // `run merge` terminalizes the node but does not roll the run manifest up
    // (no supervisor in this test); stamp the terminal `run.status` explicitly,
    // matching `settle_run`.
    event_create(
        home,
        &run_id,
        "run.status",
        None,
        json!({ "status": "done" }),
    );
    run_id
}

/// A run left at `pending` — created with no node, never settled.
fn pending_run(home: &TempDir, title: &str) -> String {
    create(home, "spinoff", title)
}

#[test]
fn all_happy_path_two_done_runs_exit_zero() {
    let home = TestHome::new();
    // A genuine merge (stubbed `run merge` → `RunMerge` origin), NOT a forged
    // `via` string through `node report` (issue `retire-via-string`).
    let a = settle_merged_run(&home, "a", "did A");
    let b = settle_merged_run(&home, "b", "did B");

    // Default condition is --all; both runs are already terminal.
    let v = run_ok(bin(&home).args(["--output", "json", "run", "wait", &a, &b]));
    assert_eq!(v["data"]["condition"], "all");
    assert_eq!(v["data"]["outcome"], "condition-met");
    let runs = v["data"]["runs"].as_array().expect("runs array");
    assert_eq!(runs.len(), 2);
    for r in runs {
        assert_eq!(r["status"], "done");
        assert_eq!(r["merged"], true);
        // With no source repo/branch to git-verify against, the `landed` signal
        // falls back to the durable merge marker (a `RunMerge`-origin report).
        assert_eq!(r["landed"], true);
        assert_eq!(r["landed_method"], "report-marker");
        assert!(r["summary"].as_str().unwrap().starts_with("did "));
        // This stubbed merge has no source repo, so the recorded branch cannot
        // be verified absent. A real merged run with a source can prove teardown.
        assert_eq!(r["preserved_work"][0]["verification"], "unverifiable");
        assert_eq!(r["report_only"], false);
    }
    assert!(v["data"]["waited_ms"].is_number());
    // Confirmed merge must not fail a wait merely because supervisor teardown
    // has not yet run (or, in this stub, source Git is unavailable).
    run_ok(bin(&home).args(["--output", "json", "run", "wait", &a, "--fail-on-error"]));
}

#[test]
fn any_returns_when_one_of_two_is_terminal() {
    let home = TestHome::new();
    let done = settle_run(
        &home,
        "done",
        "done",
        json!({ "success": true, "summary": "ok" }),
    );
    // The second run never settles; --any must still return promptly.
    let pending = pending_run(&home, "pending");

    let v = run_ok(bin(&home).args(["--output", "json", "run", "wait", &done, &pending, "--any"]));
    assert_eq!(v["data"]["condition"], "any");
    assert_eq!(v["data"]["outcome"], "condition-met");
    let runs = v["data"]["runs"].as_array().expect("runs array");
    assert_eq!(runs.len(), 2);
    // The first-listed terminal run is reported done; the other is still pending.
    let by_id = |id: &str| runs.iter().find(|r| r["run_id"] == id).unwrap();
    assert_eq!(by_id(&done)["status"], "done");
    assert_eq!(by_id(&pending)["status"], "pending");
}

#[test]
fn timeout_without_terminal_run_exits_two() {
    let home = TestHome::new();
    let pending = pending_run(&home, "pending");
    // Give it a worker node so it reads as genuinely "still working" rather than
    // stillborn (a 0-node run with no supervisor now settles promptly as
    // stalled; this test wants a run that legitimately never settles).
    add_node(&home, &pending, "n-0001");

    // No run will ever settle within the budget → exit 2, with waited_ms ≈ 500.
    let v = run_exit(
        bin(&home).args([
            "--output",
            "json",
            "run",
            "wait",
            &pending,
            "--timeout",
            "500ms",
        ]),
        2,
    );
    assert_eq!(v["data"]["condition"], "all");
    assert_eq!(
        v["data"]["outcome"], "timed-out",
        "the JSON result must carry the loop's timeout decision without relying on exit status"
    );
    let waited = v["data"]["waited_ms"].as_u64().expect("waited_ms u64");
    assert!(
        (400..=2000).contains(&waited),
        "waited_ms {waited} should be ~500ms (the timeout budget)"
    );
    assert_eq!(v["data"]["runs"][0]["status"], "pending");
}

#[test]
fn fresh_tool_telemetry_does_not_satisfy_run_wait() {
    let home = TestHome::new();
    let pending = pending_run(&home, "telemetry-is-not-settlement");
    add_node(&home, &pending, "n-0001");
    run_ok(bin(&home).args([
        "--output",
        "json",
        "node",
        "telemetry",
        "update",
        "--run-id",
        &pending,
        "--node-id",
        "n-0001",
        "--attempt",
        "0",
        "--state",
        "tool_running",
        "--active-tool-count",
        "1",
        "--tool-name",
        "bash",
    ]));

    let value = run_exit(
        bin(&home).args([
            "--output",
            "json",
            "run",
            "wait",
            &pending,
            "--timeout",
            "500ms",
        ]),
        2,
    );
    assert_eq!(value["data"]["condition"], "all");
    assert_eq!(value["data"]["runs"][0]["status"], "pending");
    assert!(value["data"]["waited_ms"].as_u64().unwrap() >= 400);
}

#[test]
fn fail_on_error_with_failed_run_exits_three() {
    let home = TestHome::new();
    let failed = settle_run(
        &home,
        "failed",
        "failed",
        json!({ "success": false, "summary": "blew up" }),
    );

    // Condition is met (the run is terminal) but it failed → exit 3.
    let v = run_exit(
        bin(&home).args([
            "--output",
            "json",
            "run",
            "wait",
            &failed,
            "--fail-on-error",
        ]),
        3,
    );
    assert_eq!(v["data"]["runs"][0]["status"], "failed");

    // Without --fail-on-error the same terminal state is a plain success (exit 0).
    let v = run_ok(bin(&home).args(["--output", "json", "run", "wait", &failed]));
    assert_eq!(v["data"]["runs"][0]["status"], "failed");
}

#[test]
fn unknown_run_id_exits_one() {
    let home = TestHome::new();
    // Well-formed ULID that names no run on disk.
    let ghost = "01arz3ndektsv4rrffq69g5fav";
    let v = run_err(
        bin(&home).args(["--output", "json", "run", "wait", ghost]),
        1,
    );
    assert_eq!(v["error"]["code"], "unknown_run");
    assert_eq!(v["error"]["invalid_value"], ghost);
}

#[test]
fn malformed_timeout_is_rejected_up_front() {
    let home = TestHome::new();
    let pending = pending_run(&home, "pending");
    let v = run_err(
        bin(&home).args([
            "--output",
            "json",
            "run",
            "wait",
            &pending,
            "--timeout",
            "soon",
        ]),
        1,
    );
    assert_eq!(v["error"]["code"], "invalid_arguments");
}

/// End-to-end proof of the issue's fix: `run wait` reports `landed: true`
/// (git-verified) even after the caller rebases local `main` so the worker's
/// merge is replayed under a new hash — the exact case where
/// `git merge-base --is-ancestor <worker-branch> main` lies.
#[test]
fn wait_reports_landed_git_verified_after_caller_rebase() {
    use std::process::Command;

    fn git(repo: &std::path::Path, args: &[&str]) -> String {
        let out = Command::new("git")
            .arg("-C")
            .arg(repo)
            .args(args)
            .output()
            .expect("git runs");
        assert!(
            out.status.success(),
            "git {args:?}: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        String::from_utf8_lossy(&out.stdout).trim().to_string()
    }

    // Build a repo whose worker branch merged into main, then rebase local main
    // (replaying the merge under a new hash; the worker branch ref stays put).
    let repo_dir = TempDir::new().unwrap();
    let repo = repo_dir.path();
    git(repo, &["init", "-q", "-b", "main"]);
    git(repo, &["config", "user.email", "t@t"]);
    git(repo, &["config", "user.name", "t"]);
    std::fs::write(repo.join("f"), "base\n").unwrap();
    git(repo, &["add", "f"]);
    git(repo, &["commit", "-qm", "base"]);
    let base = git(repo, &["rev-parse", "HEAD"]);
    git(repo, &["checkout", "-q", "-b", "wt/worker"]);
    std::fs::write(repo.join("f"), "base\nwork\n").unwrap();
    git(repo, &["commit", "-qam", "worker change"]);
    git(repo, &["checkout", "-q", "main"]);
    std::fs::write(repo.join("g"), "other\n").unwrap();
    git(repo, &["add", "g"]);
    git(repo, &["commit", "-qm", "other session"]);
    let worker_tip = git(repo, &["rev-parse", "wt/worker"]);
    git(repo, &["checkout", "-q", "-b", "replay", &worker_tip]);
    git(repo, &["rebase", "-q", "main"]);
    git(repo, &["checkout", "-q", "main"]);
    git(repo, &["merge", "-q", "--ff-only", "replay"]);
    git(repo, &["branch", "-q", "-D", "replay"]);
    git(repo, &["checkout", "-q", "-b", "tmp", &base]);
    std::fs::write(repo.join("h"), "upstream\n").unwrap();
    git(repo, &["add", "h"]);
    git(repo, &["commit", "-qm", "origin moved"]);
    git(repo, &["checkout", "-q", "main"]);
    git(repo, &["rebase", "-q", "tmp"]);

    // Precondition: the ancestry check the old skill guidance used now lies.
    let is_ancestor = Command::new("git")
        .arg("-C")
        .arg(repo)
        .args(["merge-base", "--is-ancestor", "wt/worker", "main"])
        .status()
        .unwrap()
        .success();
    assert!(
        !is_ancestor,
        "the rebase-replay case must make --is-ancestor lie"
    );

    // Wire the run to that repo: source_repo + source_branch on the manifest,
    // branch + base_sha on the node. No explicit-merge marker on the report, so
    // `landed` can only come from git verification.
    let home = TestHome::new();
    let run_id = run_ok(bin(&home).args([
        "--output",
        "json",
        "run",
        "create",
        "--kind",
        "spinoff",
        "--title",
        "rebase-landed",
        "--source-repo",
        repo.to_str().unwrap(),
        "--source-branch",
        "main",
    ]))["data"]["run_id"]
        .as_str()
        .unwrap()
        .to_string();
    event_create(
        &home,
        &run_id,
        "node.created",
        Some("n-0001"),
        json!({
            "kind": "spinoff",
            "branch": "wt/worker",
            "base_sha": base,
            "worktree_path": repo.to_str().unwrap(),
        }),
    );
    node_report(
        &home,
        &run_id,
        "n-0001",
        json!({ "success": true, "summary": "landed via rebase-replay" }),
    );
    event_create(
        &home,
        &run_id,
        "run.status",
        None,
        json!({ "status": "done" }),
    );

    let v = run_ok(bin(&home).args(["--output", "json", "run", "wait", &run_id]));
    let r = &v["data"]["runs"][0];
    assert_eq!(r["status"], "done");
    assert_eq!(
        r["landed"], true,
        "content is merged → landed must be true despite the rebase: {r}"
    );
    assert_eq!(
        r["landed_method"], "git-verified",
        "the landing is confirmed by patch-id, not the report marker: {r}"
    );
    // No explicit-merge marker → the report-based `merged` flag stays false,
    // proving `landed` is independently git-derived.
    assert_eq!(r["merged"], false);
}

/// A stillborn run — created, but its supervisor died before spawning any node
/// (no supervisor pid, 0 nodes, `updated_at == created_at`) — settles the wait
/// promptly instead of blocking the whole timeout, and reports `stalled: true`.
/// This is the core of issue `run-wait-stillborn-run-not-detected` (a real
/// incident blocked `run wait` for ~6h).
#[test]
fn stillborn_run_settles_promptly_as_stalled() {
    let home = TestHome::new();
    // `run create` under TASKFLEET_TEST_SKIP_MATERIALIZE spawns no supervisor, so the
    // fresh run has the exact stillborn shape (pending, 0 nodes, no supervisor,
    // updated_at == created_at).
    let born = pending_run(&home, "stillborn");

    // A generous timeout the wait must NOT consume: a stillborn run is detected
    // on the first poll, so it returns far sooner than the budget.
    let start = std::time::Instant::now();
    let v = run_ok(bin(&home).args(["--output", "json", "run", "wait", &born, "--timeout", "30s"]));
    let elapsed = start.elapsed();
    assert!(
        elapsed < std::time::Duration::from_secs(5),
        "stillborn run must settle promptly, took {elapsed:?}"
    );
    let r = &v["data"]["runs"][0];
    // Status is still `pending` (the run never started) — the `stalled` flag is
    // what tells the caller it is dead, not slow.
    assert_eq!(r["status"], "pending");
    assert_eq!(r["stalled"], true, "stillborn run must be stalled: {r}");
    // A structured reason lets a JSON grader tell "supervisor never started"
    // from "worker failed" without re-deriving it.
    assert_eq!(
        r["error"], "supervisor died before creating any worker node",
        "stillborn outcome carries a structured reason: {r}"
    );
    let waited = v["data"]["waited_ms"].as_u64().expect("waited_ms u64");
    assert!(
        waited < 5000,
        "waited_ms {waited} should be well under the 30s budget"
    );
}

/// Under `--fail-on-error`, a stillborn run grades as a failure (exit 3) even
/// though its status is still `pending` — a caller that relies on the exit code
/// must not mistake a dead run for a clean completion. Without the flag the same
/// shape settles as a plain success (exit 0), carrying `stalled: true` for a
/// caller that inspects the envelope.
#[test]
fn stillborn_run_fail_on_error_exits_three() {
    let home = TestHome::new();
    let born = pending_run(&home, "stillborn-fail");

    let v = run_exit(
        bin(&home).args([
            "--output",
            "json",
            "run",
            "wait",
            &born,
            "--fail-on-error",
            "--timeout",
            "30s",
        ]),
        3,
    );
    assert_eq!(v["data"]["runs"][0]["stalled"], true);
    assert_eq!(v["data"]["runs"][0]["status"], "pending");
    assert_eq!(
        v["data"]["runs"][0]["error"],
        "supervisor died before creating any worker node"
    );

    // Same run, no --fail-on-error → exit 0, but still flagged stalled.
    let v = run_ok(bin(&home).args(["--output", "json", "run", "wait", &born, "--timeout", "30s"]));
    assert_eq!(v["data"]["runs"][0]["stalled"], true);
}

/// Rewrite a run manifest's `updated_at` to `minutes_ago` before now, leaving
/// every other field intact. Used to age a `node_count > 0` run past the orphan
/// grace window without waiting real time — a legitimate synthesis (the wait
/// loop only *reads* the manifest under a shared lock; no reducer replay runs on
/// a read, so the backdated clock is what the poll observes).
fn backdate_manifest_updated_at(home: &TempDir, run_id: &str, minutes_ago: i64) {
    let path = home.path().join("runs").join(run_id).join("manifest.json");
    let mut m: Value =
        serde_json::from_slice(&std::fs::read(&path).expect("read manifest")).expect("parse");
    let old = jiff::Timestamp::now() - jiff::SignedDuration::from_mins(minutes_ago);
    // Match the manifest's RFC3339 serialization (`jiff::Timestamp`).
    m["updated_at"] = json!(format!("{old:.6}"));
    std::fs::write(&path, serde_json::to_vec(&m).expect("serialize")).expect("write manifest");
}

/// An *orphaned* run — its supervisor created a worker node (`node_count > 0`)
/// then died mid-run, leaving the run `pending` with a dead supervisor and a
/// manifest clock idle past the grace window — settles the wait promptly as
/// `stalled` instead of blocking the whole timeout, and carries the
/// orphaned-specific reason. This is the core of issue `run-wait-still`, the
/// sibling the stillborn fix (`node_count == 0`) scoped out.
#[test]
fn orphaned_run_settles_promptly_as_stalled() {
    let home = TestHome::new();
    // Create a run and give it a worker node so `node_count > 0` (not stillborn).
    // Under SKIP_MATERIALIZE no supervisor is spawned, so it reads as dead.
    let run = pending_run(&home, "orphaned");
    add_node(&home, &run, "n-0001");
    // Age the manifest clock well past the 15-minute orphan grace so the poll
    // sees a genuinely stranded run rather than a transiently-idle one.
    backdate_manifest_updated_at(&home, &run, 30);

    let start = std::time::Instant::now();
    let v = run_ok(bin(&home).args(["--output", "json", "run", "wait", &run, "--timeout", "30s"]));
    let elapsed = start.elapsed();
    assert!(
        elapsed < std::time::Duration::from_secs(5),
        "orphaned run must settle promptly, took {elapsed:?}"
    );
    let r = &v["data"]["runs"][0];
    // Status is still `pending` (the run never reached a terminal state) — the
    // `stalled` flag is what tells the caller it is stranded, not still working.
    assert_eq!(r["status"], "pending");
    assert_eq!(r["stalled"], true, "orphaned run must be stalled: {r}");
    assert_eq!(
        r["error"], "supervisor died mid-run; work is stranded and cannot be rolled up",
        "orphaned outcome carries the mid-run reason, distinct from stillborn: {r}"
    );
    let waited = v["data"]["waited_ms"].as_u64().expect("waited_ms u64");
    assert!(
        waited < 5000,
        "waited_ms {waited} well under the 30s budget"
    );
}

/// The grace-window guard, end-to-end: a `node_count > 0` run with a dead
/// supervisor but a FRESH manifest clock (no backdating) is NOT treated as
/// orphaned — it must block the full budget and time out, because a supervisor
/// caught mid-reattach/restart would present this exact shape. (Complements the
/// unit-level boundary tests in `run::stalled`.) This mirrors — and pins the
/// grace-guard reason for — `timeout_without_terminal_run_exits_two`.
#[test]
fn recently_active_dead_supervisor_run_does_not_settle_early() {
    let home = TestHome::new();
    let run = pending_run(&home, "fresh-orphan-candidate");
    add_node(&home, &run, "n-0001"); // node_count > 0, clock ≈ now

    let v = run_exit(
        bin(&home).args([
            "--output",
            "json",
            "run",
            "wait",
            &run,
            "--timeout",
            "500ms",
        ]),
        2,
    );
    assert_eq!(v["data"]["runs"][0]["status"], "pending");
    assert_eq!(
        v["data"]["runs"][0]["stalled"], false,
        "within the grace window a dead-supervisor run must NOT be flagged stalled"
    );
    let waited = v["data"]["waited_ms"].as_u64().expect("waited_ms u64");
    assert!(
        (400..=2000).contains(&waited),
        "waited_ms {waited} should be ~500ms (the timeout budget, not an early exit)"
    );
}

#[test]
fn all_and_any_are_mutually_exclusive() {
    let home = TestHome::new();
    let pending = pending_run(&home, "pending");
    let out = bin(&home)
        .args(["run", "wait", &pending, "--all", "--any"])
        .output()
        .expect("spawn");
    assert_eq!(
        out.status.code(),
        Some(1),
        "conflicting flags are a usage error"
    );
}

/// Stamp a clean (`code: 0`) `worker_exit` fact onto `n-0001`'s projection — the
/// durable shape the launcher shim's `worker.exited` fold produces for a worker
/// that finished normally. Leaves the node (and the run) non-terminal: no
/// `node.report`, no terminal `run.status`. Patched directly on the projection
/// file (the `worker.exited` event kind is shim-only and not routable through
/// `event create`), mirroring `backdate_manifest_updated_at`; the wait loop only
/// *reads* the node under a shared lock, so no reducer replay clobbers the patch.
fn stamp_clean_worker_exit(home: &TempDir, run_id: &str) {
    let path = home
        .path()
        .join("runs")
        .join(run_id)
        .join("nodes")
        .join("n-0001.json");
    let mut n: Value =
        serde_json::from_slice(&std::fs::read(&path).expect("read node")).expect("parse node");
    n.as_object_mut().expect("node object").insert(
        "worker_exit".into(),
        json!({ "code": 0, "signal": null, "at": "2026-08-15T10:00:00Z" }),
    );
    std::fs::write(&path, serde_json::to_vec(&n).expect("serialize node")).expect("write node");
}

/// An *attention-required* run — its worker exited cleanly but skipped
/// `run merge`, so the node stays non-terminal — settles the wait promptly with
/// `attention_required: true` (design.md §2.5 / A5) instead of blocking the whole
/// timeout, and NEVER mutates the run to a terminal status.
#[test]
fn attention_required_run_settles_promptly_without_terminalizing() {
    let home = TestHome::new();
    let run = pending_run(&home, "attention");
    add_node(&home, &run, "n-0001");
    stamp_clean_worker_exit(&home, &run);

    let start = std::time::Instant::now();
    let v = run_ok(bin(&home).args(["--output", "json", "run", "wait", &run, "--timeout", "30s"]));
    let elapsed = start.elapsed();
    assert!(
        elapsed < std::time::Duration::from_secs(5),
        "attention-required run must settle promptly, took {elapsed:?}"
    );
    let r = &v["data"]["runs"][0];
    // Non-terminal: the run is still `pending`. The `attention_required` flag is
    // what tells the caller the worker finished but skipped `run merge`.
    assert_eq!(r["status"], "pending", "run must NOT be terminalized: {r}");
    assert_eq!(
        r["attention_required"], true,
        "clean-exit-no-merge run must be attention_required: {r}"
    );
    assert_eq!(
        r["stalled"], false,
        "attention-required is distinct from a supervisor-death stall: {r}"
    );
    assert_eq!(
        r["error"], "worker exited cleanly without running `run merge`",
        "attention outcome carries its own reason, distinct from a stall: {r}"
    );

    // The run status on disk is untouched — the wait mutated nothing.
    let show = run_ok(bin(&home).args(["--output", "json", "run", "show", &run]));
    assert_eq!(
        show["data"]["status"], "pending",
        "run wait must not have mutated the run terminal"
    );
}

/// An explicit awaiting-input marker is visible on show/list immediately and,
/// once its grace elapses, settles `run wait` without terminalizing the run.
#[test]
fn awaiting_input_surfaces_and_settles_after_grace() {
    let home = TestHome::new();
    let run = pending_run(&home, "awaiting-input");
    add_node(&home, &run, "n-0001");
    event_create(
        &home,
        &run,
        "node.awaiting_input",
        Some("n-0001"),
        json!({ "discussion_items": [{
            "topic": "Choose scope",
            "options": ["small", "large"],
            "recommended_default": "small"
        }] }),
    );

    let show = run_ok(bin(&home).args(["--output", "json", "run", "show", &run]));
    assert_eq!(show["data"]["awaiting_input"], true);
    assert_eq!(show["data"]["open_discussion_count"], 1);
    assert_eq!(
        show["data"]["awaiting_input_detail"]["discussion_items"][0]["recommended_default"],
        "small"
    );
    let list = run_ok(bin(&home).args(["--output", "json", "run", "list"]));
    let row = list["data"]["runs"]
        .as_array()
        .unwrap()
        .iter()
        .find(|r| r["run_id"] == run)
        .unwrap();
    assert_eq!(row["awaiting_input"], true);
    assert_eq!(row["open_discussion_count"], 1);

    let out = run_ok(
        bin(&home)
            .env("TASKFLEET_AWAITING_INPUT_GRACE_SECS", "0")
            .args(["--output", "json", "run", "wait", &run, "--timeout", "2s"]),
    );
    let waited = &out["data"]["runs"][0];
    assert_eq!(waited["status"], "pending");
    assert_eq!(waited["awaiting_input"], true);
    assert_eq!(waited["awaiting_input_detail"]["open_discussion_count"], 1);
    // Default wait retains the one-time attention wake contract even when
    // called again on the same unresolved request.
    let again = run_ok(
        bin(&home)
            .env("TASKFLEET_AWAITING_INPUT_GRACE_SECS", "0")
            .args(["--output", "json", "run", "wait", &run, "--timeout", "2s"]),
    );
    assert_eq!(again["data"]["outcome"], "condition-met");
    assert_eq!(again["data"]["runs"][0]["status"], "pending");
}

/// An already-escalated decision must not repeatedly wake a terminal-only
/// waiter. Resolution alone is not terminal; the waiter stays blocked.
#[test]
fn terminal_wait_survives_resolution_until_run_terminates() {
    let home = TestHome::new();
    let run = pending_run(&home, "terminal-after-input");
    add_node(&home, &run, "n-0001");
    event_create(
        &home,
        &run,
        "node.awaiting_input",
        Some("n-0001"),
        json!({
            "discussion_items": [{"topic": "Choose scope", "options": ["small", "large"], "recommended_default": "small"}]
        }),
    );
    let seq = run_ok(bin(&home).args(["--output", "json", "run", "show", &run]))["data"]
        ["awaiting_input_detail"]["event_seq"]
        .as_u64()
        .unwrap();
    let mut child = bin(&home)
        .env("TASKFLEET_AWAITING_INPUT_GRACE_SECS", "0")
        .args([
            "--output",
            "json",
            "run",
            "wait",
            &run,
            "--terminal",
            "--poll-interval",
            "20ms",
            "--timeout",
            "5s",
            "--fail-on-error",
        ])
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    std::thread::sleep(std::time::Duration::from_millis(150));
    assert!(
        child.try_wait().unwrap().is_none(),
        "awaiting input is not terminal"
    );
    event_create(
        &home,
        &run,
        "node.input_resolved",
        Some("n-0001"),
        json!({"event_seq": seq}),
    );
    std::thread::sleep(std::time::Duration::from_millis(150));
    assert!(
        child.try_wait().unwrap().is_none(),
        "resolving input is not terminal"
    );
    node_report(
        &home,
        &run,
        "n-0001",
        json!({"success": true, "summary": "finished"}),
    );
    event_create(&home, &run, "run.status", None, json!({"status": "done"}));
    let out = child.wait_with_output().unwrap();
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let v: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(v["data"]["outcome"], "condition-met");
    assert_eq!(v["data"]["runs"][0]["status"], "done");
    assert_eq!(v["data"]["runs"][0]["awaiting_input"], false);
    assert_eq!(v["data"]["runs"][0]["landed"], false);
}

#[test]
fn terminal_wait_timeout_and_any_ignore_nonterminal_attention() {
    let home = TestHome::new();
    let waiting = pending_run(&home, "decision");
    add_node(&home, &waiting, "n-0001");
    event_create(
        &home,
        &waiting,
        "node.awaiting_input",
        Some("n-0001"),
        json!({
            "discussion_items": [{"topic": "Choose", "options": ["a", "b"], "recommended_default": "a"}]
        }),
    );
    let mut cmd = bin(&home);
    cmd.env("TASKFLEET_AWAITING_INPUT_GRACE_SECS", "0");
    let timed = run_exit(
        cmd.args([
            "--output",
            "json",
            "run",
            "wait",
            &waiting,
            "--terminal",
            "--timeout",
            "150ms",
            "--fail-on-error",
        ]),
        2,
    );
    assert_eq!(timed["data"]["outcome"], "timed-out");
    assert_eq!(timed["data"]["runs"][0]["status"], "pending");
    assert_eq!(timed["data"]["runs"][0]["awaiting_input"], true);
    assert_eq!(timed["data"]["runs"][0]["landed"], false);

    let finished = settle_run(&home, "other", "done", json!({"success": true}));
    let mut cmd = bin(&home);
    cmd.env("TASKFLEET_AWAITING_INPUT_GRACE_SECS", "0");
    let any = run_ok(cmd.args([
        "--output",
        "json",
        "run",
        "wait",
        &waiting,
        &finished,
        "--terminal",
        "--any",
        "--fail-on-error",
        "--timeout",
        "1s",
    ]));
    assert_eq!(any["data"]["outcome"], "condition-met");
    assert_eq!(any["data"]["runs"][0]["status"], "pending");
    assert_eq!(any["data"]["runs"][0]["awaiting_input"], true);
    assert_eq!(any["data"]["runs"][1]["status"], "done");
    // Report-only completion does not prove landing.
    assert_eq!(any["data"]["runs"][1]["landed"], false);

    let mut cmd = bin(&home);
    cmd.env("TASKFLEET_AWAITING_INPUT_GRACE_SECS", "0");
    let all = run_exit(
        cmd.args([
            "--output",
            "json",
            "run",
            "wait",
            &waiting,
            &finished,
            "--terminal",
            "--all",
            "--timeout",
            "100ms",
            "--fail-on-error",
        ]),
        2,
    );
    assert_eq!(all["data"]["outcome"], "timed-out");
}

/// Under `--fail-on-error`, an attention-required run grades as a failure
/// (exit 3) even though its status is still `pending` — a caller that treats a
/// met-but-not-`done` wait as failure notices the skipped merge.
#[test]
fn attention_required_run_fail_on_error_exits_three() {
    let home = TestHome::new();
    let run = pending_run(&home, "attention-fail");
    add_node(&home, &run, "n-0001");
    stamp_clean_worker_exit(&home, &run);

    let v = run_exit(
        bin(&home).args([
            "--output",
            "json",
            "run",
            "wait",
            &run,
            "--timeout",
            "30s",
            "--fail-on-error",
        ]),
        3,
    );
    let r = &v["data"]["runs"][0];
    assert_eq!(r["status"], "pending");
    assert_eq!(r["attention_required"], true);
}

/// Precedence: a run whose worker exited cleanly AND whose supervisor died
/// mid-run (the orphaned shape — dead supervisor, node, idle clock) is reported
/// `attention_required`, NOT `stalled`. The told clean-exit fact is the more
/// specific truth and the correct remediation is the manual finish (`run merge`),
/// not `run reattach`.
#[test]
fn attention_wins_over_orphaned_stall() {
    let home = TestHome::new();
    let run = pending_run(&home, "attention-vs-orphan");
    add_node(&home, &run, "n-0001");
    stamp_clean_worker_exit(&home, &run);
    // Age the clock past the orphan grace so, absent the clean exit, this would
    // classify as an orphaned stall.
    backdate_manifest_updated_at(&home, &run, 30);

    let v = run_ok(bin(&home).args(["--output", "json", "run", "wait", &run, "--timeout", "30s"]));
    let r = &v["data"]["runs"][0];
    assert_eq!(
        r["attention_required"], true,
        "clean exit wins over the orphaned-stall shape: {r}"
    );
    assert_eq!(
        r["stalled"], false,
        "attention-required must suppress the stall verdict: {r}"
    );
}

#[test]
fn check_in_is_distinct_bounded_and_does_not_mean_healthy() {
    let home = TestHome::new();
    let run = pending_run(&home, "check-in");
    add_node(&home, &run, "n-0001");
    let before = std::fs::read(home.path().join("runs").join(&run).join("events.jsonl")).unwrap();
    let start = std::time::Instant::now();
    let v = run_exit(
        bin(&home).env("PATH", "").args([
            "--json",
            "run",
            "wait",
            &run,
            "--check-in",
            "40ms",
            "--timeout",
            "1s",
            "--poll-interval",
            "10s",
            "--fail-on-error",
            "--progress",
        ]),
        4,
    );
    assert_eq!(v["data"]["outcome"], "check-in");
    assert!(v["data"]["waited_ms"].as_u64().unwrap() >= 40);
    assert!(start.elapsed() < std::time::Duration::from_secs(2));
    let e = &v["data"]["runs"][0]["progress_evidence"];
    assert_eq!(e["prompt_signal"], "no-claude-hook-signal-unsupported");
    assert_eq!(e["telemetry"]["sample"], "absent");
    assert_eq!(e["worktree_file_change"], "unavailable-not-sampled");
    assert!(e["node_updated_at"].is_string());
    assert_eq!(v["data"]["runs"][0]["status"], "pending");
    assert_eq!(
        before,
        std::fs::read(home.path().join("runs").join(&run).join("events.jsonl")).unwrap()
    );
}

#[test]
fn check_in_deadline_precedence_and_multi_run_terminal_mode() {
    let home = TestHome::new();
    let pending = pending_run(&home, "live");
    add_node(&home, &pending, "n-0001");
    let done = settle_run(&home, "done", "done", json!({"success":true}));
    for args in [
        vec!["--any"],
        vec!["--terminal", "--any", "--fail-on-error"],
    ] {
        let v = run_ok(
            bin(&home)
                .args([
                    "--json",
                    "run",
                    "wait",
                    &pending,
                    &done,
                    "--check-in",
                    "1ms",
                    "--timeout",
                    "0",
                ])
                .args(args),
        );
        assert_eq!(v["data"]["outcome"], "condition-met");
    }
    let timed = run_exit(
        bin(&home).args([
            "--json",
            "run",
            "wait",
            &pending,
            "--check-in",
            "20ms",
            "--timeout",
            "20ms",
        ]),
        2,
    );
    assert_eq!(timed["data"]["outcome"], "timed-out");
    let interval = run_exit(
        bin(&home).args([
            "--json",
            "run",
            "wait",
            &pending,
            &done,
            "--all",
            "--terminal",
            "--check-in",
            "10ms",
            "--timeout",
            "1s",
        ]),
        4,
    );
    assert_eq!(interval["data"]["outcome"], "check-in");
    for invalid in ["0", "0ms", "no", "-1s"] {
        let output = bin(&home)
            .args(["--json", "run", "wait", &pending, "--check-in", invalid])
            .output()
            .unwrap();
        assert!(!output.status.success());
        assert_eq!(output.stdout, [] as [u8; 0]);
    }
}

/// Kills and reaps a parked stand-in supervisor process on drop.
struct StandIn(std::process::Child);

impl Drop for StandIn {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

/// Forge a live, handshaken Pi worker on `n-0001` whose attempt started ten
/// minutes ago and whose native transcript holds only Taskfleet's header: a
/// live stand-in process is parked as the supervisor and worker pid, and the
/// node projection is patched like [`stamp_clean_worker_exit`]. Returns the
/// stand-in and the transcript path.
fn forge_startup_blocked(home: &TempDir, run_id: &str) -> (StandIn, std::path::PathBuf) {
    forge_live_pi_worker(home, run_id, false)
}

/// [`forge_startup_blocked`], optionally with a transcript already past its
/// first turn (an entry after Taskfleet's header).
fn forge_live_pi_worker(
    home: &TempDir,
    run_id: &str,
    past_first_turn: bool,
) -> (StandIn, std::path::PathBuf) {
    add_node(home, run_id, "n-0001");
    let child = Command::new("sleep")
        .arg("300")
        .stdin(Stdio::null())
        .spawn()
        .expect("spawn stand-in");
    let pid = child.id();
    let stand_in = StandIn(child);
    let run_dir = home.path().join("runs").join(run_id);
    std::fs::write(run_dir.join("supervisor.pid"), pid.to_string()).unwrap();

    let session_id = "0b6f5a3e-2c1d-4e8f-9a7b-1c2d3e4f5a6b";
    let relative = format!(".creating/pi-sessions/{run_id}/pi-session-{session_id}.jsonl");
    let transcript = home.path().join(&relative);
    std::fs::create_dir_all(transcript.parent().unwrap()).unwrap();
    let mut body = format!(
        "{}\n",
        json!({"type": "session", "version": 3, "id": session_id, "cwd": "/work/wt"})
    );
    if past_first_turn {
        body.push_str("{\"type\":\"message\"}\n");
    }
    std::fs::write(&transcript, body).unwrap();

    let node_path = run_dir.join("nodes").join("n-0001.json");
    let mut n: Value = serde_json::from_slice(&std::fs::read(&node_path).unwrap()).unwrap();
    let started = jiff::Timestamp::now() - jiff::SignedDuration::from_mins(10);
    let obj = n.as_object_mut().unwrap();
    obj.insert("agent_pid".into(), json!(pid));
    obj.insert("started_at".into(), json!(started.to_string()));
    obj.insert(
        "evidence".into(),
        json!({
            "attempt": 0,
            "session_id": session_id,
            "original_cwd": "/work/wt",
            "live_session_path": relative,
            "status": "pending"
        }),
    );
    std::fs::write(&node_path, serde_json::to_vec(&n).unwrap()).unwrap();
    (stand_in, transcript)
}

/// A live worker that never reached its first turn is a read-time
/// `startup_blocked` hint on show/list, wakes a default wait (naming
/// `run attach`) without terminalizing anything, is ignored by `--terminal`,
/// and clears as soon as Pi appends its first transcript entry.
#[test]
fn startup_blocked_worker_wakes_default_wait_and_clears_on_first_turn() {
    let home = TestHome::new();
    let run = pending_run(&home, "startup-blocked");
    let (_stand_in, transcript) = forge_startup_blocked(&home, &run);

    let show = run_ok(bin(&home).args(["--output", "json", "run", "show", &run]));
    let data = &show["data"];
    assert_eq!(data["startup_blocked"], true, "{data}");
    assert_eq!(data["stalled"], false);
    assert_eq!(data["attention_required"], false);
    let hint = data["startup_blocked_detail"]["resume_hint"]
        .as_str()
        .unwrap();
    assert!(
        hint.contains(&format!("taskfleet run attach '{run}'")),
        "{hint}"
    );
    let list = run_ok(bin(&home).args(["--output", "json", "run", "list"]));
    let row = list["data"]["runs"]
        .as_array()
        .unwrap()
        .iter()
        .find(|r| r["run_id"] == run)
        .unwrap();
    assert_eq!(row["startup_blocked"], true);

    // --terminal ignores the hint (it times out) but still shows it.
    let terminal = run_exit(
        bin(&home)
            .env("TASKFLEET_STARTUP_BLOCKED_GRACE_SECS", "0")
            .args([
                "--output",
                "json",
                "run",
                "wait",
                &run,
                "--terminal",
                "--timeout",
                "600ms",
            ]),
        2,
    );
    assert_eq!(terminal["data"]["runs"][0]["startup_blocked"], true);
    assert!(terminal["data"]["runs"][0]["error"].is_null());

    // A default wait wakes once a grace of its own has passed, without
    // terminalizing the run; under --fail-on-error the wake grades as exit 3.
    let start = std::time::Instant::now();
    let woke = run_exit(
        bin(&home)
            .env("TASKFLEET_STARTUP_BLOCKED_GRACE_SECS", "1")
            .args([
                "--output",
                "json",
                "run",
                "wait",
                &run,
                "--timeout",
                "30s",
                "--fail-on-error",
            ]),
        3,
    );
    let elapsed = start.elapsed();
    assert!(
        elapsed >= std::time::Duration::from_secs(1)
            && elapsed < std::time::Duration::from_secs(10),
        "wait must wake one grace after it began, took {elapsed:?}"
    );
    let r = &woke["data"]["runs"][0];
    assert_eq!(woke["data"]["outcome"], "condition-met");
    assert_eq!(r["status"], "pending", "{r}");
    assert_eq!(r["startup_blocked"], true, "{r}");
    assert_eq!(
        r["error"],
        "worker has not reached its first turn; it may be stopped at an interactive startup prompt"
    );

    // Pi's first entry after the header clears the hint everywhere.
    let mut bytes = std::fs::read(&transcript).unwrap();
    bytes.extend_from_slice(b"{\"type\":\"model_change\"}\n");
    std::fs::write(&transcript, bytes).unwrap();
    let show = run_ok(bin(&home).args(["--output", "json", "run", "show", &run]));
    assert_eq!(show["data"]["startup_blocked"], false);
    assert!(show["data"].get("startup_blocked_detail").is_none());
    let quiet = run_exit(
        bin(&home)
            .env("TASKFLEET_STARTUP_BLOCKED_GRACE_SECS", "0")
            .args([
                "--output",
                "json",
                "run",
                "wait",
                &run,
                "--timeout",
                "600ms",
            ]),
        2,
    );
    assert_eq!(quiet["data"]["runs"][0]["startup_blocked"], false);
}

/// Set a file's modification time `secs` seconds into the past.
fn age_file(path: &std::path::Path, secs: u64) {
    let file = std::fs::OpenOptions::new().write(true).open(path).unwrap();
    file.set_modified(std::time::SystemTime::now() - std::time::Duration::from_secs(secs))
        .unwrap();
}

fn show_json(home: &TempDir, run: &str, interval: &str) -> Value {
    run_ok(
        bin(home)
            .env("TASKFLEET_NO_PROGRESS_GRACE_SECS", interval)
            .env("TASKFLEET_STARTUP_BLOCKED_GRACE_SECS", "100000")
            .args(["--output", "json", "run", "show", run]),
    )
}

/// A live Pi worker past its first turn whose transcript has been silent for
/// the no-progress interval is a read-time `no_progress` hint on show/list
/// naming since when no progress was seen; it is absent before the interval
/// and before the first turn, wakes a default wait once without
/// terminalizing anything, and clears as soon as the transcript is written.
#[test]
fn silent_live_worker_is_surfaced_once_and_clears_on_progress() {
    let home = TestHome::new();
    let run = pending_run(&home, "silent-worker");
    let (_stand_in, transcript) = forge_live_pi_worker(&home, &run, true);
    age_file(&transcript, 600);

    // Before the interval: a healthy pending run.
    let quiet = show_json(&home, &run, "3600");
    assert_eq!(quiet["data"]["no_progress"], false, "{quiet}");
    assert!(quiet["data"].get("no_progress_detail").is_none());

    // After the interval: surfaced with since-when, nothing else changes.
    let show = show_json(&home, &run, "300");
    let data = &show["data"];
    assert_eq!(data["no_progress"], true, "{data}");
    assert_eq!(data["status"], "pending");
    assert_eq!(data["stalled"], false);
    assert_eq!(data["attention_required"], false);
    assert_eq!(data["startup_blocked"], false);
    let detail = &data["no_progress_detail"];
    assert_eq!(detail["interval_secs"], 300);
    let silent = detail["silent_secs"].as_i64().unwrap();
    assert!((600..700).contains(&silent), "{detail}");
    let last_progress: jiff::Timestamp = detail["last_progress_at"]
        .as_str()
        .unwrap()
        .parse()
        .unwrap();
    let age = jiff::Timestamp::now()
        .duration_since(last_progress)
        .as_secs();
    assert!((600..700).contains(&age), "{detail}");
    let hint = detail["resume_hint"].as_str().unwrap();
    assert!(
        hint.contains(&format!("taskfleet run attach '{run}'")),
        "{hint}"
    );
    assert!(hint.contains(&format!("run cancel '{run}'")), "{hint}");
    let list = run_ok(
        bin(&home)
            .env("TASKFLEET_NO_PROGRESS_GRACE_SECS", "300")
            .args(["--output", "json", "run", "list"]),
    );
    let row = list["data"]["runs"]
        .as_array()
        .unwrap()
        .iter()
        .find(|r| r["run_id"] == run)
        .unwrap();
    assert_eq!(row["no_progress"], true, "{row}");

    // A default wait wakes once its own interval has passed (anchored at the
    // later of the last write and the wait start), grading as exit 3 under
    // --fail-on-error without terminalizing the run.
    let start = std::time::Instant::now();
    let woke = run_exit(
        bin(&home)
            .env("TASKFLEET_NO_PROGRESS_GRACE_SECS", "1")
            .args([
                "--output",
                "json",
                "run",
                "wait",
                &run,
                "--timeout",
                "30s",
                "--fail-on-error",
            ]),
        3,
    );
    let elapsed = start.elapsed();
    assert!(
        elapsed >= std::time::Duration::from_secs(1)
            && elapsed < std::time::Duration::from_secs(10),
        "wait must wake one interval after it began, took {elapsed:?}"
    );
    let r = &woke["data"]["runs"][0];
    assert_eq!(woke["data"]["outcome"], "condition-met");
    assert_eq!(r["status"], "pending", "{r}");
    assert_eq!(r["no_progress"], true, "{r}");
    assert_eq!(
        r["error"],
        "live worker has written nothing to its transcript for the no-progress interval; it may be hung"
    );

    // Exactly once: a re-wait in the same idle period does not return at
    // once; it still shows the hint when it times out. --terminal ignores it.
    for extra in [&[][..], &["--terminal"][..]] {
        let again = run_exit(
            bin(&home)
                .env("TASKFLEET_NO_PROGRESS_GRACE_SECS", "2")
                .args([
                    "--output",
                    "json",
                    "run",
                    "wait",
                    &run,
                    "--timeout",
                    "600ms",
                ])
                .args(extra),
            2,
        );
        let r = &again["data"]["runs"][0];
        assert_eq!(r["no_progress"], true, "{r}");
        assert!(r["error"].is_null(), "{r}");
    }

    // Progress resumes: any transcript write clears the hint everywhere.
    let mut bytes = std::fs::read(&transcript).unwrap();
    bytes.extend_from_slice(b"{\"type\":\"message\"}\n");
    std::fs::write(&transcript, bytes).unwrap();
    let resumed = show_json(&home, &run, "300");
    assert_eq!(resumed["data"]["no_progress"], false, "{resumed}");
    assert!(resumed["data"].get("no_progress_detail").is_none());
}

/// Before the first turn the transcript holds only Taskfleet's header: the
/// no-progress hint never applies there, whatever the interval
/// (`startup_blocked` owns that shape).
#[test]
fn no_progress_never_applies_before_the_first_turn() {
    let home = TestHome::new();
    let run = pending_run(&home, "silent-before-first-turn");
    let (_stand_in, transcript) = forge_live_pi_worker(&home, &run, false);
    age_file(&transcript, 600);
    let show = show_json(&home, &run, "0");
    assert_eq!(show["data"]["no_progress"], false, "{show}");
    assert_eq!(show["data"]["startup_blocked"], false, "{show}");
    let quiet = run_exit(
        bin(&home)
            .env("TASKFLEET_NO_PROGRESS_GRACE_SECS", "0")
            .env("TASKFLEET_STARTUP_BLOCKED_GRACE_SECS", "100000")
            .args([
                "--output",
                "json",
                "run",
                "wait",
                &run,
                "--timeout",
                "600ms",
            ]),
        2,
    );
    assert_eq!(quiet["data"]["runs"][0]["no_progress"], false);
}

/// Scrubbed records in the shape a real Pi session writes: a user turn, a tool
/// call, a failed tool result inside the continuing turn, and (optionally) an
/// assistant message that ended the turn with `stopReason: "error"`.
const PI_USER: &str = r#"{"type":"message","id":"u1","parentId":"h","timestamp":"2026-12-02T07:33:31.430Z","message":{"role":"user","content":[{"type":"text","text":"task"}],"timestamp":1796196811427}}"#;
const PI_TOOL_USE: &str = r#"{"type":"message","id":"a1","parentId":"u1","timestamp":"2026-12-02T07:33:36.463Z","message":{"role":"assistant","content":[{"type":"toolCall","id":"c1","name":"bash","arguments":{"command":"ls"}}],"stopReason":"toolUse","timestamp":1796196811433}}"#;
const PI_TOOL_ERROR: &str = r#"{"type":"message","id":"r1","parentId":"a1","timestamp":"2026-12-02T07:33:36.470Z","message":{"role":"toolResult","toolCallId":"c1","toolName":"bash","content":[{"type":"text","text":"exit 2"}],"isError":true,"timestamp":1796196816470}}"#;
const PI_MODEL_ERROR: &str = r#"{"type":"message","id":"a2","parentId":"r1","timestamp":"2026-12-02T07:33:42.004Z","message":{"role":"assistant","content":[],"stopReason":"error","errorMessage":"Codex error: This content was flagged for possible cybersecurity risk.","timestamp":1796196816471}}"#;
const PI_RATE_LIMIT: &str = r#"{"type":"message","id":"a3","parentId":"r1","timestamp":"2026-11-29T20:24:56.300Z","message":{"role":"assistant","content":[{"type":"text","text":"You've hit your weekly limit"}],"stopReason":"error","errorMessage":"Claude quota exceeded — rate limit (seven_day) — resets 7:00:00 AM: You've hit your weekly limit · resets Dec 1, 7am (Europe/Helsinki)","timestamp":1795983893148}}"#;

fn append_lines(path: &std::path::Path, lines: &[&str]) {
    let mut bytes = std::fs::read(path).unwrap();
    for line in lines {
        bytes.extend_from_slice(line.as_bytes());
        bytes.push(b'\n');
    }
    std::fs::write(path, bytes).unwrap();
}

fn show_turn_error(home: &TempDir, run: &str, grace: &str) -> Value {
    run_ok(
        bin(home)
            .env("TASKFLEET_TURN_ERROR_GRACE_SECS", grace)
            .env("TASKFLEET_NO_PROGRESS_GRACE_SECS", "300")
            .env("TASKFLEET_STARTUP_BLOCKED_GRACE_SECS", "100000")
            .args(["--output", "json", "run", "show", run]),
    )
}

/// A live Pi worker whose last model turn ended in an error and started no
/// new turn within the grace is a read-time `turn_error` hint carrying the
/// error message; it outranks `no_progress`, wakes a default wait once
/// without terminalizing anything, and clears when a new turn starts.
#[test]
fn errored_turn_is_surfaced_once_and_clears_on_a_new_turn() {
    let home = TestHome::new();
    let run = pending_run(&home, "turn-error");
    let (_stand_in, transcript) = forge_live_pi_worker(&home, &run, false);
    append_lines(
        &transcript,
        &[PI_USER, PI_TOOL_USE, PI_TOOL_ERROR, PI_MODEL_ERROR],
    );
    age_file(&transcript, 600);

    // Within the grace (Pi may still be retrying): nothing yet, and the
    // no-progress hint keeps its own, longer interval.
    let quiet = show_turn_error(&home, &run, "3600");
    assert_eq!(quiet["data"]["turn_error"], false, "{quiet}");
    assert!(quiet["data"].get("turn_error_detail").is_none());

    let show = show_turn_error(&home, &run, "300");
    let data = &show["data"];
    assert_eq!(data["turn_error"], true, "{data}");
    assert_eq!(
        data["no_progress"], false,
        "turn_error outranks no_progress"
    );
    assert_eq!(data["status"], "pending");
    assert_eq!(data["stalled"], false);
    assert_eq!(data["attention_required"], false);
    let detail = &data["turn_error_detail"];
    assert_eq!(detail["kind"], "model_error", "{detail}");
    assert_eq!(
        detail["error_message"],
        "Codex error: This content was flagged for possible cybersecurity risk."
    );
    assert_eq!(detail["errored_at"], "2026-12-02T07:33:42.004Z");
    assert!(detail.get("resets_hint").is_none(), "{detail}");
    assert_eq!(detail["grace_secs"], 300);
    let idle = detail["idle_secs"].as_i64().unwrap();
    assert!((600..700).contains(&idle), "{detail}");
    let hint = detail["resume_hint"].as_str().unwrap();
    assert!(
        hint.contains(&format!("taskfleet run message '{run}'")),
        "{hint}"
    );
    assert!(hint.contains(&format!("run cancel '{run}'")), "{hint}");

    let list = run_ok(
        bin(&home)
            .env("TASKFLEET_TURN_ERROR_GRACE_SECS", "300")
            .args(["--output", "json", "run", "list"]),
    );
    let row = list["data"]["runs"]
        .as_array()
        .unwrap()
        .iter()
        .find(|r| r["run_id"] == run)
        .unwrap();
    assert_eq!(row["turn_error"], true, "{row}");
    assert_eq!(row["turn_error_detail"]["kind"], "model_error", "{row}");

    // A default wait wakes once its own grace has passed, grading as exit 3
    // under --fail-on-error without terminalizing the run.
    let start = std::time::Instant::now();
    let woke = run_exit(
        bin(&home)
            .env("TASKFLEET_TURN_ERROR_GRACE_SECS", "1")
            .args([
                "--output",
                "json",
                "run",
                "wait",
                &run,
                "--timeout",
                "30s",
                "--fail-on-error",
            ]),
        3,
    );
    let elapsed = start.elapsed();
    assert!(
        elapsed >= std::time::Duration::from_secs(1)
            && elapsed < std::time::Duration::from_secs(10),
        "wait must wake one grace after it began, took {elapsed:?}"
    );
    let r = &woke["data"]["runs"][0];
    assert_eq!(woke["data"]["outcome"], "condition-met");
    assert_eq!(r["status"], "pending", "{r}");
    assert_eq!(r["turn_error"], true, "{r}");
    assert_eq!(r["no_progress"], false, "{r}");
    assert_eq!(
        r["error"],
        "worker's last model turn ended in an error and no new turn has started; it is waiting for input"
    );
    assert_eq!(r["turn_error_detail"]["kind"], "model_error");

    // Once per wait: a re-wait does not return at once; --terminal ignores it.
    for extra in [&[][..], &["--terminal"][..]] {
        let again = run_exit(
            bin(&home)
                .env("TASKFLEET_TURN_ERROR_GRACE_SECS", "2")
                .args([
                    "--output",
                    "json",
                    "run",
                    "wait",
                    &run,
                    "--timeout",
                    "600ms",
                ])
                .args(extra),
            2,
        );
        let r = &again["data"]["runs"][0];
        assert_eq!(r["turn_error"], true, "{r}");
        assert!(r["error"].is_null(), "{r}");
    }

    // A new turn (the parent's `run message` arrives as a user message)
    // clears the hint, even once the file is old again.
    append_lines(&transcript, &[PI_USER]);
    age_file(&transcript, 600);
    let resumed = show_turn_error(&home, &run, "0");
    assert_eq!(resumed["data"]["turn_error"], false, "{resumed}");
    assert!(resumed["data"].get("turn_error_detail").is_none());
}

/// A failed tool call inside a turn that is still going is not a turn error,
/// however long the transcript has been quiet.
#[test]
fn tool_error_inside_a_continuing_turn_is_not_a_turn_error() {
    let home = TestHome::new();
    let run = pending_run(&home, "tool-error");
    let (_stand_in, transcript) = forge_live_pi_worker(&home, &run, false);
    append_lines(&transcript, &[PI_USER, PI_TOOL_USE, PI_TOOL_ERROR]);
    age_file(&transcript, 600);
    let show = run_ok(
        bin(&home)
            .env("TASKFLEET_TURN_ERROR_GRACE_SECS", "0")
            .env("TASKFLEET_NO_PROGRESS_GRACE_SECS", "100000")
            .args(["--output", "json", "run", "show", &run]),
    );
    assert_eq!(show["data"]["turn_error"], false, "{show}");
    let quiet = run_exit(
        bin(&home)
            .env("TASKFLEET_TURN_ERROR_GRACE_SECS", "0")
            .env("TASKFLEET_NO_PROGRESS_GRACE_SECS", "100000")
            .args([
                "--output",
                "json",
                "run",
                "wait",
                &run,
                "--timeout",
                "600ms",
            ]),
        2,
    );
    assert_eq!(quiet["data"]["runs"][0]["turn_error"], false);
}

#[test]
fn first_turn_weekly_exhaustion_wakes_default_wait_without_landing() {
    let home = TestHome::new();
    let run = pending_run(&home, "weekly-exhaustion");
    let (_stand_in, transcript) = forge_live_pi_worker(&home, &run, false);
    let header = std::fs::read(&transcript).unwrap();
    let command = || {
        let mut cmd = bin(&home);
        cmd.env_remove("TASKFLEET_TURN_ERROR_GRACE_SECS")
            .env("TASKFLEET_NO_PROGRESS_GRACE_SECS", "100000");
        cmd
    };
    for message in [
        "HTTP 429: too many requests — resets 08:00 UTC",
        "Claude rate limit (seven_day) — resets 08:00 UTC",
    ] {
        let mut record: Value = serde_json::from_str(PI_RATE_LIMIT).unwrap();
        record["parentId"] = "u1".into();
        record["message"]["errorMessage"] = message.into();
        std::fs::write(&transcript, &header).unwrap();
        append_lines(&transcript, &[PI_USER, &record.to_string()]);
        for (age, visible) in [(270, false), (301, true)] {
            age_file(&transcript, age);
            let show = run_ok(command().args(["--output", "json", "run", "show", &run]));
            assert_eq!(show["data"]["turn_error"], visible, "{show}");
            if visible {
                assert_eq!(show["data"]["turn_error_detail"]["grace_secs"], 300);
            }
        }
    }

    std::fs::write(&transcript, &header).unwrap();
    append_lines(&transcript, &[PI_USER, &PI_RATE_LIMIT.replace("r1", "u1")]);
    age_file(&transcript, 30);
    let wait = |timeout: &str| {
        let mut cmd = command();
        cmd.args([
            "--output",
            "json",
            "run",
            "wait",
            &run,
            "--timeout",
            timeout,
        ]);
        cmd
    };
    let woke = run_exit(&mut wait("30s"), 0);
    let row = &woke["data"]["runs"][0];
    assert_eq!(woke["data"]["outcome"], "condition-met");
    assert_eq!(row["status"], "pending");
    assert_eq!(row["landed"], false);
    assert_eq!(row["turn_error"], true);
    assert_eq!(row["turn_error_detail"]["grace_secs"], 15);
    assert_eq!(row["turn_error_detail"]["kind"], "rate_limit");
    assert_eq!(row["error"], row["turn_error_detail"]["reason"]);

    for (extra, timeout) in [(&[][..], "600ms"), (&["--terminal"][..], "16s")] {
        let again = run_exit(wait(timeout).args(extra), 2);
        let row = &again["data"]["runs"][0];
        assert_eq!(row["turn_error"], true);
        assert!(row["error"].is_null());
    }

    append_lines(&transcript, &[PI_USER]);
    age_file(&transcript, 30);
    let show = run_ok(command().args(["--output", "json", "run", "show", &run]));
    assert_eq!(show["data"]["turn_error"], false);
}

/// A provider rate limit is the same transcript signal, classified as
/// `rate_limit` with its own reason, the provider's reset text, and a
/// `run message` resume hint.
#[test]
fn rate_limited_turn_carries_its_reset_text() {
    let home = TestHome::new();
    let run = pending_run(&home, "rate-limited");
    let (_stand_in, transcript) = forge_live_pi_worker(&home, &run, false);
    append_lines(
        &transcript,
        &[PI_USER, PI_TOOL_USE, PI_TOOL_ERROR, PI_RATE_LIMIT],
    );
    age_file(&transcript, 600);

    let show = show_turn_error(&home, &run, "300");
    let detail = &show["data"]["turn_error_detail"];
    assert_eq!(show["data"]["turn_error"], true, "{show}");
    assert_eq!(detail["kind"], "rate_limit", "{detail}");
    assert_eq!(detail["resets_hint"], "Dec 1, 7am (Europe/Helsinki)");
    assert_eq!(
        detail["reason"],
        "worker's last model turn hit a provider rate limit and no new turn has started; it is waiting for input"
    );
    let hint = detail["resume_hint"].as_str().unwrap();
    assert!(hint.contains("after the limit resets"), "{hint}");
    assert!(
        hint.contains(&format!("taskfleet run message '{run}'")),
        "{hint}"
    );

    let woke = run_exit(
        bin(&home)
            .env("TASKFLEET_TURN_ERROR_GRACE_SECS", "0")
            .args(["--output", "json", "run", "wait", &run, "--timeout", "30s"]),
        0,
    );
    let r = &woke["data"]["runs"][0];
    assert_eq!(r["turn_error"], true, "{r}");
    assert_eq!(r["error"], detail["reason"], "{r}");
    assert_eq!(r["turn_error_detail"]["resets_hint"], detail["resets_hint"]);

    // The human list marks the run.
    let human = bin(&home)
        .env("TASKFLEET_TURN_ERROR_GRACE_SECS", "300")
        .args(["--output", "text", "run", "list"])
        .output()
        .unwrap();
    let stdout = String::from_utf8_lossy(&human.stdout);
    assert!(stdout.contains("pending (rate-limited)"), "{stdout}");
    let human = bin(&home)
        .env("TASKFLEET_TURN_ERROR_GRACE_SECS", "300")
        .args(["--output", "text", "run", "show", &run])
        .output()
        .unwrap();
    let stdout = String::from_utf8_lossy(&human.stdout);
    assert!(stdout.contains("turn-error:    true"), "{stdout}");
    assert!(stdout.contains("resets Dec 1, 7am"), "{stdout}");
}
