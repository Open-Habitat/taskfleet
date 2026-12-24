//! Named resident workers (ADR 0003) through the production materializer,
//! launchers, handshake, run-worker shim, and supervisor: round report, the
//! told exit that ends a round, `run wait` settling at once, `run land`,
//! rebase-before-resume, resume from the same native session (Pi `--session`,
//! Claude `--resume`), idle expiry to attention or dormancy, and revival.
//!
//! The worker is a stub that records each attempt's argv and exits when the
//! test touches `exit-<attempt>`; the test itself plays the worker's part
//! (commit, `node round-report`) through the public CLI.

use std::os::unix::fs::PermissionsExt as _;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::{Duration, Instant};

use serde_json::{json, Value};
use tempfile::TempDir;

mod common;
use common::{NativeSpawnTools, TestHome};

struct Fixture {
    home: TestHome,
    tools: NativeSpawnTools,
    ctrl: TempDir,
    worktree: PathBuf,
}

impl Fixture {
    fn new(harness: &str) -> Self {
        let home = TestHome::new();
        let tools = NativeSpawnTools::new();
        let ctrl = TempDir::new().unwrap();
        for (k, v) in [
            ("user.name", "Fixture"),
            ("user.email", "fixture@example.invalid"),
        ] {
            git(tools.repo_path(), &["config", k, v]);
        }
        let worker = ctrl.path().join("worker.sh");
        std::fs::write(
            &worker,
            format!(
                "#!/bin/sh\nctrl='{}'\nn=$(ls \"$ctrl\" | grep -c '^argv-')\nprintf '%s\\0' \"$@\" > \"$ctrl/argv-$n\"\nwhile [ ! -f \"$ctrl/exit-$n\" ]; do /bin/sleep 0.05; done\nexit \"$(cat \"$ctrl/exit-$n\")\"\n",
                ctrl.path().display()
            ),
        )
        .unwrap();
        std::fs::set_permissions(&worker, std::fs::Permissions::from_mode(0o755)).unwrap();
        let telemetry = if harness == "pi" {
            r#",telemetry="worker-v1""#
        } else {
            ""
        };
        std::fs::write(
            home.path().join("config.toml"),
            format!(
                "[profiles.res]\ndescription=\"res\"\ncapability=\"fast\"\nresidency=\"local\"\nagents=[{{harness=\"{harness}\",command=[\"{}\"]{telemetry}}}]\n[profile]\ndefault=\"res\"\n",
                worker.display()
            ),
        )
        .unwrap();
        let worktree = tools.worktree("resident");
        Self {
            home,
            tools,
            ctrl,
            worktree,
        }
    }

    fn cmd(&self) -> Command {
        let mut command = Command::new(env!("CARGO_BIN_EXE_taskfleet"));
        command
            .env("TASKFLEET_HOME", self.home.path())
            .env("HOME", self.home.path())
            .env_remove("PI_CODING_AGENT_DIR")
            .env_remove("TASKFLEET_PI_TRUST_DEFAULT")
            .env_remove("TASKFLEET_CREATOR_SESSION")
            .env_remove("TASKFLEET_MODEL_RESOLVER");
        self.tools
            .configure(&mut command, &self.worktree, "headless");
        command
    }

    fn ok(&self, args: &[&str]) -> Value {
        let output = self.cmd().args(args).output().unwrap();
        assert!(
            output.status.success(),
            "{args:?}: stdout={} stderr={}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
        serde_json::from_slice(&output.stdout).unwrap()
    }

    fn fail(&self, args: &[&str]) -> Value {
        let output = self.cmd().args(args).output().unwrap();
        assert!(!output.status.success(), "{args:?} unexpectedly succeeded");
        // Error envelopes go to stderr.
        serde_json::from_slice(&output.stderr).unwrap_or_else(|e| {
            panic!("{args:?}: {e}: {}", String::from_utf8_lossy(&output.stderr))
        })
    }

    fn create(&self, name: &str, extra: &[&str]) -> String {
        let repo = self.tools.repo_path().to_str().unwrap().to_string();
        let mut args = vec![
            "--output",
            "json",
            "run",
            "create",
            "--kind",
            "spinoff",
            "--headless",
            "--title",
            "resident fixture",
            "--task",
            "prototype round one",
            "--source-branch",
            "main",
            "--source-repo",
            &repo,
            "--resident",
            "--name",
            name,
        ];
        args.extend_from_slice(extra);
        let created = self.ok(&args);
        let id = created["data"]["run_id"].as_str().unwrap().to_string();
        wait_event_count(&self.events(&id), "supervisor.started", 1);
        id
    }

    fn events(&self, id: &str) -> PathBuf {
        self.home.path().join("runs").join(id).join("events.jsonl")
    }

    fn argv(&self, attempt: u32) -> Vec<String> {
        let path = self.ctrl.path().join(format!("argv-{attempt}"));
        let deadline = Instant::now() + Duration::from_secs(20);
        while !path.exists() && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(20));
        }
        std::fs::read_to_string(path)
            .unwrap()
            .split_terminator('\0')
            .map(str::to_string)
            .collect()
    }

    fn end_attempt(&self, attempt: u32, code: i32) {
        std::fs::write(
            self.ctrl.path().join(format!("exit-{attempt}")),
            code.to_string(),
        )
        .unwrap();
    }

    fn commit(&self, file: &str, body: &str) {
        std::fs::write(self.worktree.join(file), body).unwrap();
        // Like a real worker: everything, including the materializer's handoff note.
        git(&self.worktree, &["add", "-A"]);
        git(&self.worktree, &["commit", "-qm", file]);
    }

    fn advance_main(&self, file: &str) -> String {
        std::fs::write(self.tools.repo_path().join(file), file).unwrap();
        git(self.tools.repo_path(), &["add", file]);
        git(self.tools.repo_path(), &["commit", "-qm", file]);
        git(self.tools.repo_path(), &["rev-parse", "main"])
    }

    fn report_round(&self, id: &str, summary: &str) -> Value {
        self.ok(&["node", "round-report", id, "--summary", summary, "--json"])
    }

    fn show(&self, run: &str) -> Value {
        self.ok(&["run", "show", run, "--json"])["data"].clone()
    }

    fn node(&self, id: &str) -> Value {
        let path = self
            .home
            .path()
            .join("runs")
            .join(id)
            .join("nodes/n-0001.json");
        serde_json::from_slice(&std::fs::read(path).unwrap()).unwrap()
    }

    fn wait_exit_recorded(&self, id: &str, attempt: u32) {
        let deadline = Instant::now() + Duration::from_secs(20);
        while Instant::now() < deadline {
            let node = self.node(id);
            if node["worker_exit"].is_object() && node["retry_attempts"] == attempt {
                return;
            }
            std::thread::sleep(Duration::from_millis(50));
        }
        panic!("attempt {attempt} exit never recorded: {}", self.node(id));
    }
}

fn git(repo: &Path, args: &[&str]) -> String {
    let output = Command::new("git")
        .current_dir(repo)
        .args(args)
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "git {args:?}: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    String::from_utf8(output.stdout).unwrap().trim().to_string()
}

fn kinds(path: &Path) -> Vec<String> {
    std::fs::read_to_string(path)
        .unwrap_or_default()
        .lines()
        .filter_map(|line| serde_json::from_str::<Value>(line).ok())
        .filter_map(|e| e["kind"].as_str().map(str::to_string))
        .collect()
}

fn wait_event_count(path: &Path, kind: &str, wanted: usize) {
    let deadline = Instant::now() + Duration::from_secs(30);
    while Instant::now() < deadline {
        if kinds(path).iter().filter(|k| *k == kind).count() >= wanted {
            return;
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    let failures: Vec<String> = std::fs::read_to_string(path)
        .unwrap_or_default()
        .lines()
        .filter(|l| l.contains("evidence.failed"))
        .map(str::to_string)
        .collect();
    panic!(
        "timed out waiting for {wanted} {kind}: {:?} {failures:?}",
        kinds(path)
    );
}

#[test]
fn refused_resident_round_preserves_the_last_round_and_rechecks_its_native_session() {
    let f = Fixture::new("pi");
    let resolver = f.ctrl.path().join("resolve");
    let reply = f.ctrl.path().join("reply");
    let requests = f.ctrl.path().join("requests");
    std::fs::write(
        &resolver,
        format!(
            "#!/bin/sh\n/bin/cat >> '{}'\nexec /bin/cat '{}'\n",
            requests.display(),
            reply.display()
        ),
    )
    .unwrap();
    std::fs::set_permissions(&resolver, std::fs::Permissions::from_mode(0o700)).unwrap();
    let allow = |model: &str| {
        std::fs::write(
            &reply,
            json!({"model": model, "args": ["--model", model]}).to_string(),
        )
        .unwrap();
    };
    allow("fixture/first");
    let created = f
        .cmd()
        .env("TASKFLEET_MODEL_RESOLVER", &resolver)
        .args([
            "run",
            "create",
            "--kind",
            "spinoff",
            "--headless",
            "--title",
            "resolver resident",
            "--task",
            "first round",
            "--source-branch",
            "main",
            "--resident",
            "--name",
            "checker",
            "--json",
        ])
        .output()
        .unwrap();
    assert!(
        created.status.success(),
        "{}",
        String::from_utf8_lossy(&created.stderr)
    );
    let id = serde_json::from_slice::<Value>(&created.stdout).unwrap()["data"]["run_id"]
        .as_str()
        .unwrap()
        .to_string();
    let first = f.argv(0);
    assert_eq!(flag_value(&first, "--model"), "fixture/first");
    let session = flag_value(&first, "--session");
    f.commit("ROUND", "completed work");
    f.report_round(&id, "first round done");
    f.end_attempt(0, 0);
    f.wait_exit_recorded(&id, 0);
    let before = f.node(&id);
    let head = git(&f.worktree, &["rev-parse", "HEAD"]);
    f.advance_main("OTHER");
    let mut refusal = json!({"code": "model_unavailable", "message": "Use another model for this round.", "detail": {"alternatives": ["fixture/other"]}});
    std::fs::write(&reply, refusal.to_string()).unwrap();
    let failed = f.fail(&["run", "message", &id, "another round", "--json"]);
    assert_eq!(failed["error"]["code"], refusal["code"]);
    assert_eq!(failed["error"]["message"], refusal["message"]);
    assert_eq!(f.node(&id), before);
    assert_eq!(git(&f.worktree, &["rev-parse", "HEAD"]), head);
    assert!(!f.ctrl.path().join("argv-1").exists());
    let show = f.show(&id);
    let recorded = &show["manifest"]["model_refusal"];
    assert_eq!(recorded["code"], refusal["code"]);
    assert_eq!(recorded["message"], refusal["message"]);
    assert_eq!(recorded["detail"], refusal["detail"]);
    assert_eq!(
        recorded["selection"],
        json!({"harness": "pi", "profile": "res", "profile_source": "user-default", "model_args": ["--model", "fixture/first"]})
    );
    assert_eq!(recorded["launch"], json!({"kind": "resume", "round": 2}));
    assert_eq!(show["manifest"]["model"], "fixture/first");
    assert_eq!(show["resident"]["round_state"], "refused");
    assert_eq!(show["resident"]["last_round"]["open"], true);
    let list = f.ok(&["run", "list", "--json"]);
    assert_eq!(&list["data"]["runs"][0]["model_refusal"], recorded);
    assert_eq!(
        list["data"]["runs"][0]["resident"]["round_state"],
        "refused"
    );
    let waited = f.ok(&["run", "wait", &id, "--timeout", "10s", "--json"]);
    assert_eq!(&waited["data"]["runs"][0]["model_refusal"], recorded);
    assert_eq!(
        waited["data"]["runs"][0]["model_refusal_history"],
        json!([recorded])
    );

    refusal["detail"]["alternatives"] = json!(["fixture/next"]);
    std::fs::write(&reply, refusal.to_string()).unwrap();
    f.fail(&["run", "message", &id, "try again", "--json"]);
    let retry_show = f.show(&id);
    let latest = &retry_show["manifest"]["model_refusal"];
    assert_eq!(latest["detail"], refusal["detail"]);
    assert_eq!(
        retry_show["manifest"]["model_refusal_history"],
        json!([latest])
    );
    // Resolver-selected arguments cannot take over our native session. This
    // must fail even before the rebase onto the independently advanced main.
    std::fs::write(
        &reply,
        r#"{"model":"fixture/bad","args":["--session","other"]}"#,
    )
    .unwrap();
    let invalid = f.fail(&["run", "message", &id, "invalid resolver reply", "--json"]);
    assert_eq!(invalid["error"]["code"], "model_resolver_failed");
    assert_eq!(git(&f.worktree, &["rev-parse", "HEAD"]), head);
    assert_eq!(f.node(&id), before);
    f.ok(&["run", "land", &id, "--json"]);
    assert_eq!(
        git(f.tools.repo_path(), &["show", "main:ROUND"]),
        "completed work"
    );

    allow("fixture/next");
    f.ok(&["run", "message", &id, "retry the round", "--json"]);
    let second = f.argv(1);
    assert_eq!(flag_value(&second, "--session"), session);
    assert_eq!(flag_value(&second, "--model"), "fixture/next");
    let show = f.show(&id);
    assert!(show["manifest"].get("model_refusal").is_none());
    assert_eq!(show["manifest"]["model"], "fixture/next");
    assert_eq!(show["resident"]["round_state"], "working");
    assert_eq!(show["manifest"]["model_refusal_history"], json!([latest]));
    let list = f.ok(&["run", "list", "--json"]);
    assert_eq!(
        list["data"]["runs"][0]["model_refusal_history"],
        json!([latest])
    );
    f.report_round(&id, "second round done");
    let waited = f.ok(&["run", "wait", &id, "--timeout", "10s", "--json"]);
    assert!(waited["data"]["runs"][0].get("model_refusal").is_none());
    assert_eq!(
        waited["data"]["runs"][0]["model_refusal_history"],
        json!([latest])
    );
    let calls: Vec<Value> = std::fs::read_to_string(requests)
        .unwrap()
        .lines()
        .map(|line| serde_json::from_str(line).unwrap())
        .collect();
    assert_eq!(calls.len(), 5);
    for call in &calls[1..] {
        assert_eq!(call["launch_dir"], json!(f.worktree));
        assert_eq!(call["args"], json!(["--model", "fixture/first"]));
        assert_eq!(call["resume_session"]["harness"], "pi");
        assert_eq!(call["resume_session"]["path"], session);
    }
}

/// The real callback's explicit-selection branch reads argv rather than
/// the prior transcript model, and returns both exact Pi selectors.
struct RoundResolver {
    path: PathBuf,
    reply: PathBuf,
    requests: PathBuf,
}

impl RoundResolver {
    fn new(f: &Fixture) -> Self {
        let path = f.ctrl.path().join("resolver");
        let reply = f.ctrl.path().join("reply");
        let requests = f.ctrl.path().join("requests");
        std::fs::write(
            &path,
            format!(
                "#!/bin/sh\n/bin/cat >> '{}'\nexec /bin/cat '{}'\n",
                requests.display(),
                reply.display()
            ),
        )
        .unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o700)).unwrap();
        Self {
            path,
            reply,
            requests,
        }
    }

    fn reply(&self, value: Value) {
        std::fs::write(&self.reply, value.to_string()).unwrap();
    }

    fn allow(&self, provider: &str, pair: &str) {
        self.reply(json!({"model": pair, "args": ["--thinking", "high", "--provider", provider, "--model", pair]}));
    }

    fn calls(&self) -> Vec<Value> {
        std::fs::read_to_string(&self.requests)
            .unwrap()
            .lines()
            .map(|line| serde_json::from_str(line).unwrap())
            .collect()
    }
}

#[test]
fn one_round_model_respects_policy_and_restores_pinned_selection() {
    let f = Fixture::new("pi");
    let r = RoundResolver::new(&f);
    // Pin the original model in the profile itself, not just as a workspace fallback.
    let config = f.home.path().join("config.toml");
    let pinned = std::fs::read_to_string(&config).unwrap().replace(
        r#""],telemetry="#,
        r#"","--provider","first","--model","first/original","--thinking","high"],telemetry="#,
    );
    std::fs::write(config, pinned).unwrap();
    let id = f.create("checker", &[]);
    let first = f.argv(0);
    assert_eq!(flag_value(&first, "--model"), "first/original");
    let session = flag_value(&first, "--session");
    let message = |pair: &str| {
        let mut cmd = f.cmd();
        cmd.args([
            "run",
            "message",
            &id,
            "message for round two",
            "--json",
            "--idempotency-key",
            "round-two",
            "--round-model",
            pair,
        ]);
        cmd
    };
    let running = message("second/allowed").output().unwrap();
    assert_eq!(error_code(&running), "worker_running");
    assert!(!kinds(&f.events(&id)).contains(&"worker.message.attempted".into()));

    f.commit("ROUND", "preserve me");
    f.report_round(&id, "first round done");
    f.end_attempt(0, 0);
    f.wait_exit_recorded(&id, 0);
    let before = f.node(&id);
    let head = git(&f.worktree, &["rev-parse", "HEAD"]);
    f.advance_main("OTHER");
    let session_before = std::fs::read(session).unwrap();
    r.reply(json!({"code":"model_unavailable", "message":"Use a permitted background model."}));
    let refused = message("second/allowed")
        .env("TASKFLEET_MODEL_RESOLVER", &r.path)
        .output()
        .unwrap();
    assert_eq!(error_code(&refused), "model_unavailable");
    // A resolver must not substitute a different pair, or attest to the
    // requested pair while giving Pi different argv.
    r.allow("second", "second/replacement");
    assert_eq!(
        error_code(&message("second/allowed").output().unwrap()),
        "model_resolver_failed"
    );
    r.reply(json!({"model": "second/allowed", "args": ["--provider", "second", "--model", "second/replacement"]}));
    assert_eq!(
        error_code(&message("second/allowed").output().unwrap()),
        "model_resolver_failed"
    );
    assert_eq!(f.node(&id), before);
    assert_eq!(git(&f.worktree, &["rev-parse", "HEAD"]), head);
    assert_eq!(std::fs::read(session).unwrap(), session_before);
    assert!(!f.ctrl.path().join("argv-1").exists());

    r.allow("second", "second/allowed");
    let started = message("second/allowed").output().unwrap();
    assert!(
        started.status.success(),
        "{}",
        String::from_utf8_lossy(&started.stderr)
    );
    let receipt: Value = serde_json::from_slice(&started.stdout).unwrap();
    assert_eq!(receipt["data"]["resumed"]["round_model"], "second/allowed");
    let second = f.argv(1);
    assert_eq!(flag_value(&second, "--session"), session);
    assert_eq!(flag_value(&second, "--model"), "second/allowed");
    assert_eq!(flag_value(&second, "--provider"), "second");
    let show = f.show(&id);
    assert_eq!(show["manifest"]["model"], "second/allowed");
    assert!(show["manifest"].get("model_refusal").is_none());
    assert_eq!(show["resident"]["round_model"], "second/allowed");
    let replayed = message("second/allowed").output().unwrap();
    assert_eq!(
        serde_json::from_slice::<Value>(&replayed.stdout).unwrap(),
        receipt
    );
    assert_eq!(
        error_code(&message("second/replacement").output().unwrap()),
        "idempotency_key_conflict"
    );
    let changed = f.fail(&[
        "run",
        "message",
        &id,
        "message for round TWO",
        "--json",
        "--idempotency-key",
        "round-two",
        "--round-model",
        "second/allowed",
    ]);
    assert_eq!(changed["error"]["code"], "idempotency_key_conflict");
    assert_eq!(r.calls().len(), 4);
    assert_eq!(r.calls()[0]["resume_session"], Value::Null);
    assert_eq!(
        r.calls()[0]["args"],
        json!([
            "--provider",
            "second",
            "--model",
            "second/allowed",
            "--thinking",
            "high"
        ])
    );
    assert!(!std::fs::read_to_string(f.events(&id))
        .unwrap()
        .contains("message for round two"));

    // A reply in the override round can become the newest transcript model.
    record_pi_reply_model(session, "second", "allowed");
    f.report_round(&id, "second round done");
    f.end_attempt(1, 0);
    f.wait_exit_recorded(&id, 1);
    r.reply(json!({"model": "first/original", "args": []}));
    let unpinned = f.fail(&["run", "message", &id, "third round", "--json"]);
    assert_eq!(unpinned["error"]["code"], "model_resolver_failed");
    assert!(!f.ctrl.path().join("argv-2").exists());
    r.allow("first", "first/original");
    f.ok(&["run", "message", &id, "third round", "--json"]);
    let third = f.argv(2);
    assert_eq!(flag_value(&third, "--session"), session);
    assert_eq!(flag_value(&third, "--model"), "first/original");
    let calls = r.calls();
    assert_eq!(calls[5]["resume_session"], Value::Null);
    assert_eq!(
        calls[5]["args"],
        json!([
            "--provider",
            "first",
            "--model",
            "first/original",
            "--thinking",
            "high"
        ])
    );
    let show = f.show(&id);
    assert_eq!(show["manifest"]["model"], "first/original");
    assert!(show["resident"].get("round_model").is_none());
    // Launching the usual model doesn't guarantee a reply. The third round
    // reports without one, leaving the temporary model in the transcript.
    f.report_round(&id, "third round ended without reply");
    f.end_attempt(2, 0);
    f.wait_exit_recorded(&id, 2);
    f.ok(&["run", "message", &id, "fourth round", "--json"]);
    let fourth = f.argv(3);
    assert_eq!(flag_value(&fourth, "--session"), session);
    assert_eq!(flag_value(&fourth, "--model"), "first/original");
    assert_eq!(r.calls()[6]["resume_session"], Value::Null);
    assert_eq!(
        kinds(&f.events(&id))
            .iter()
            .filter(|kind| *kind == "node.resumed")
            .count(),
        3
    );
}

#[test]
fn keyed_round_model_does_not_relaunch_after_acceptance_then_crash() {
    let f = Fixture::new("pi");
    let r = RoundResolver::new(&f);
    let id = f.create("checker", &[]);
    f.argv(0);
    f.report_round(&id, "ready");
    f.end_attempt(0, 0);
    f.wait_exit_recorded(&id, 0);
    r.allow("fixture", "fixture/other");
    let args = [
        "run",
        "message",
        &id,
        "start this round",
        "--round-model",
        "fixture/other",
        "--idempotency-key",
        "crash-test",
        "--json",
    ];
    use std::process::Stdio;
    let mut child = f
        .cmd()
        .args(args)
        .env("TASKFLEET_MODEL_RESOLVER", &r.path)
        .env("NATIVE_TEST_ABORT_RESUME_GATE", f.ctrl.path())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    let deadline = Instant::now() + Duration::from_secs(10);
    let ready = f.ctrl.path().join("ready");
    while !ready.exists() && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(20));
    }
    child.kill().unwrap();
    std::fs::write(f.ctrl.path().join("abort"), "").unwrap();
    assert!(!child.wait().unwrap().success());
    assert!(ready.exists(), "resume never reached the pre-launch gate");
    let events = kinds(&f.events(&id));
    assert_eq!(
        events
            .iter()
            .filter(|kind| *kind == "worker.message.attempted")
            .count(),
        1
    );
    assert!(!events.contains(&"node.resumed".into()));
    let error = f.fail(&args);
    assert_eq!(error["error"]["code"], "resident_resume_unknown");
    assert_eq!(error["error"]["details"]["delivery"], "unknown");
    assert!(!f.ctrl.path().join("argv-1").exists());
    assert_eq!(r.calls().len(), 1);
    assert_eq!(f.show(&id)["resident"]["last_round"]["open"], true);
    let fresh = f.fail(&["run", "message", &id, "start with usual model", "--json"]);
    assert_eq!(fresh["error"]["code"], "resident_resume_unknown");
    assert_eq!(fresh["error"]["details"], error["error"]["details"]);
}

#[test]
fn a_failed_override_still_probes_the_usual_model_on_the_next_message() {
    let f = Fixture::new("pi");
    let r = RoundResolver::new(&f);
    let id = f.create("checker", &["--model-fallback", "first/original"]);
    let first = f.argv(0);
    let session = flag_value(&first, "--session");
    f.report_round(&id, "ready");
    f.end_attempt(0, 0);
    f.wait_exit_recorded(&id, 0);
    r.allow("second", "second/temporary");
    std::fs::write(f.ctrl.path().join("abort"), "").unwrap();
    let failed = f
        .cmd()
        .env("TASKFLEET_MODEL_RESOLVER", &r.path)
        .env("NATIVE_TEST_ABORT_RESUME_GATE", f.ctrl.path())
        .args([
            "run",
            "message",
            &id,
            "try another",
            "--round-model",
            "second/temporary",
            "--json",
        ])
        .output()
        .unwrap();
    assert_eq!(error_code(&failed), "resume_launch_failed");
    // A launch failure can happen after Pi starts and writes a reply.
    // Simulate that fact without racing the production launcher handshake.
    record_pi_reply_model(session, "second", "temporary");
    r.allow("first", "first/original");
    f.ok(&["run", "message", &id, "use usual model", "--json"]);
    assert_eq!(r.calls()[1]["resume_session"], Value::Null);
    assert_eq!(r.calls()[1]["args"], json!(["--model", "first/original"]));
    assert_eq!(flag_value(&f.argv(1), "--model"), "first/original");
}

fn record_pi_reply_model(session: &str, provider: &str, model: &str) {
    use std::io::Write as _;
    let mut transcript = std::fs::OpenOptions::new()
        .append(true)
        .open(session)
        .unwrap();
    writeln!(
        transcript,
        "{}",
        json!({"type":"message", "id":"cafef00d", "parentId":null,
        "message":{"role":"assistant", "provider":provider, "model":model, "content":[]}})
    )
    .unwrap();
}

fn error_code(output: &std::process::Output) -> String {
    assert!(
        !output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stdout)
    );
    serde_json::from_slice::<Value>(&output.stderr).unwrap()["error"]["code"]
        .as_str()
        .unwrap()
        .to_owned()
}

fn flag_value<'a>(argv: &'a [String], flag: &str) -> &'a str {
    let at = argv
        .iter()
        .position(|a| a == flag)
        .unwrap_or_else(|| panic!("{flag} missing from {argv:?}"));
    &argv[at + 1]
}

#[test]
fn pi_resident_reports_lands_rebases_and_resumes_the_same_session() {
    let f = Fixture::new("pi");
    let id = f.create(
        "proto",
        &[
            "--model-fallback",
            "fixture/vendor/model",
            "--pi-trust-default",
            "approve",
        ],
    );
    let first = f.argv(0);
    assert!(first.iter().any(|arg| arg == "--approve"));
    let shown = f.show(&id);
    assert_eq!(shown["manifest"]["pi_trust_default"], "approve");
    assert_eq!(
        shown["pi_trust"],
        json!({"flag":"approve", "source":"caller_default"})
    );
    assert_eq!(flag_value(&first, "--model"), "fixture/vendor/model");
    let session = flag_value(&first, "--session").to_string();
    assert!(first
        .iter()
        .any(|a| a.contains("Named resident worker `proto`")));
    assert!(first
        .iter()
        .any(|a| a.contains(&format!("taskfleet node round-report {id}"))));

    // A second live run cannot take the same name in this repository.
    let repo = f.tools.repo_path().to_str().unwrap().to_string();
    let dup = f.fail(&[
        "--output",
        "json",
        "run",
        "create",
        "--kind",
        "spinoff",
        "--headless",
        "--title",
        "dup",
        "--task",
        "x",
        "--source-branch",
        "main",
        "--source-repo",
        &repo,
        "--resident",
        "--name",
        "proto",
    ]);
    assert_eq!(dup["error"]["code"], "resident_name_in_use");

    // Round 1: the worker commits, reports, and its process ends.
    f.commit("ROUND1", "first round");
    let reported = f.report_round(&id, "round one: built the prototype");
    assert_eq!(reported["data"]["round"], 1);
    assert_eq!(reported["data"]["attempt"], 0);
    let marker = f
        .home
        .path()
        .join(".creating")
        .join(format!("round-{id}-0.reported"));
    assert!(marker.exists(), "the Pi adapter's stop marker is written");
    // Wait settles at once on the round report (no awaiting-input grace).
    let started = Instant::now();
    let waited = f.ok(&["run", "wait", "proto", "--timeout", "30s", "--json"]);
    assert!(started.elapsed() < Duration::from_secs(10));
    let outcome = &waited["data"]["runs"][0];
    assert_eq!(outcome["round_reported"], true);
    assert_eq!(outcome["status"], "pending");
    assert_eq!(
        outcome["resident"]["last_round"]["summary"],
        "round one: built the prototype"
    );
    f.end_attempt(0, 0);
    f.wait_exit_recorded(&id, 0);

    // The told exit after the round report is a round end: waiting, not attention.
    std::thread::sleep(Duration::from_millis(1500));
    let shown = f.show("proto");
    assert_eq!(shown["status"], "pending");
    assert_eq!(shown["attention_required"], false);
    assert_eq!(shown["resident"]["round_state"], "waiting");
    assert_eq!(shown["resident"]["worker_running"], false);
    assert_eq!(shown["resident"]["rounds_reported"], 1);

    // Land: rebase onto the advanced source and fast-forward it; nothing ends.
    f.advance_main("SOURCE1");
    let landed = f.ok(&["run", "land", "proto", "--json"]);
    assert_eq!(landed["data"]["landed"], true);
    assert_eq!(landed["data"]["commits"], 1);
    let main_tip = git(f.tools.repo_path(), &["rev-parse", "main"]);
    assert_eq!(landed["data"]["integrated_oid"], main_tip);
    assert!(
        f.tools.repo_path().join("ROUND1").exists(),
        "round work is on main"
    );
    assert!(f.worktree.exists(), "worktree stays");
    let again = f.ok(&["run", "land", "proto", "--json"]);
    assert_eq!(again["data"]["landed"], false);
    assert_eq!(again["data"]["reason"], "nothing-to-land");
    let shown = f.show(&id);
    assert_eq!(shown["status"], "pending");
    assert_eq!(
        shown["resident"]["last_landing"]["integrated_oid"],
        main_tip
    );

    // Message: main moved again, so the worktree is rebased before resuming.
    let source2 = f.advance_main("SOURCE2");
    let msg = f.ok(&[
        "run",
        "message",
        "proto",
        "Jari chose A1; riff on it",
        "--json",
    ]);
    assert_eq!(msg["data"]["delivery"], "resumed");
    assert_eq!(msg["data"]["resumed"]["attempt"], 1);
    assert_eq!(msg["data"]["resumed"]["round"], 2);
    assert_eq!(msg["data"]["resumed"]["rebase"]["state"], "rebased");
    assert_eq!(msg["data"]["resumed"]["rebase"]["source_oid"], source2);
    assert!(
        f.worktree.join("SOURCE2").exists(),
        "main was rebased into the worker tree"
    );
    let second = f.argv(1);
    assert!(
        second.iter().any(|arg| arg == "--approve"),
        "reuse recorded default without the create flag"
    );
    assert_eq!(flag_value(&second, "--model"), "fixture/vendor/model");
    assert_eq!(
        flag_value(&second, "--session"),
        session,
        "same native session"
    );
    let input = second.last().unwrap();
    assert!(input.contains("Taskfleet round 2"), "{input}");
    assert!(input.contains("Jari chose A1; riff on it"));
    assert!(input.contains("rebased your branch"));
    let node = f.node(&id);
    assert_eq!(node["retry_attempts"], 1);
    assert!(node["worker_exit"].is_null());
    assert_eq!(node["evidence"]["attempt"], 1);
    assert_eq!(
        node["evidence"]["live_session_path"],
        format!(
            ".creating/pi-sessions/{id}/{}",
            Path::new(&session).file_name().unwrap().to_str().unwrap()
        )
    );
    assert!(node["resident"]["last_round"]["closed_by"].is_string());
    // The message text is the worker's input, never an event-log entry.
    let log = std::fs::read_to_string(f.events(&id)).unwrap();
    assert!(!log.contains("riff on it"));
    let shown = f.show("proto");
    assert_eq!(shown["resident"]["round_state"], "working");

    // Mid-round, a land is refused: a worker process is writing the tree.
    let busy = f.fail(&["run", "land", "proto", "--wait-exit", "0s", "--json"]);
    assert_eq!(busy["error"]["code"], "worker_running");

    f.report_round(&id, "round two");
    f.end_attempt(1, 0);
    f.wait_exit_recorded(&id, 1);

    // A saved denial wins on the next launch, without changing the recorded default.
    let store_dir = f.home.path().join(".pi/agent");
    std::fs::create_dir_all(&store_dir).unwrap();
    let source = f.tools.repo_path().canonicalize().unwrap();
    std::fs::write(
        store_dir.join("trust.json"),
        json!({source.to_str().unwrap(): false}).to_string(),
    )
    .unwrap();
    assert_eq!(
        f.show(&id)["pi_trust"]["source"],
        "caller_default",
        "show describes the last launch, not a fresh lookup"
    );
    f.ok(&["run", "message", "proto", "Round three", "--json"]);
    let third = f.argv(2);
    assert!(third.iter().any(|arg| arg == "--no-approve"));
    assert!(!third.iter().any(|arg| arg == "--approve"));
    assert_eq!(
        f.show(&id)["pi_trust"],
        json!({"flag":"no-approve", "source":"store"})
    );

    // Finish: the parent merges the final round; the run ends and tears down.
    f.report_round(&id, "round three");
    f.end_attempt(2, 0);
    f.wait_exit_recorded(&id, 2);
    let merged = f.ok(&["run", "merge", "proto", "--json"]);
    assert_eq!(merged["data"]["merged"], true);
    wait_event_count(&f.events(&id), "supervisor.exited", 1);
    assert_eq!(f.show(&id)["status"], "done");
    assert_no_creating_leftovers(f.home.path(), &id);
}

/// A terminal run leaves nothing of its own under `.creating`: no Pi message
/// adapter or socket, no resident round marker, no staging tree, and (once its
/// evidence is archived) no private Pi session directory. While evidence is
/// pending the session store is deliberately kept for the retry, and
/// `run upgrade-lock` ignores it by design.
fn assert_no_creating_leftovers(home: &Path, id: &str) {
    assert_no_control_files(home, id);
    let sessions = home.join(".creating/pi-sessions").join(id);
    assert!(
        !sessions.exists(),
        "terminal run {id} leaked {}",
        sessions.display()
    );
}

fn assert_no_control_files(home: &Path, id: &str) {
    let creating = home.join(".creating");
    let mut leaked: Vec<String> = std::fs::read_dir(&creating).map_or_else(
        |_| Vec::new(),
        |entries| {
            entries
                .filter_map(Result::ok)
                .map(|e| e.file_name().to_string_lossy().into_owned())
                .filter(|name| name.contains(id))
                .collect()
        },
    );
    if creating.join("runs").join(id).exists() {
        leaked.push(format!("runs/{id}"));
    }
    assert!(leaked.is_empty(), "terminal run {id} leaked {leaked:?}");
}

/// Remove the run's live Pi transcript so terminal evidence capture keeps
/// failing (and the supervisor keeps preserving and retrying), and stand in
/// for the socket the real Pi adapter would have bound.
fn break_evidence_and_bind_socket(f: &Fixture, id: &str, attempt: u32) {
    let sessions = f.home.path().join(".creating/pi-sessions").join(id);
    for entry in std::fs::read_dir(&sessions).unwrap() {
        std::fs::remove_file(entry.unwrap().path()).unwrap();
    }
    std::fs::write(
        f.home
            .path()
            .join(".creating")
            .join(format!("message-{id}-{attempt}.sock")),
        "",
    )
    .unwrap();
}

/// A cancelled resident whose terminal evidence cannot be archived: its round
/// marker, adapter and socket are still removed on the first teardown tick,
/// while evidence stays pending for retry. Before, all three outlived the run
/// and `run upgrade-lock` refused on them.
#[test]
fn terminal_resident_leaves_no_round_marker_even_when_evidence_is_pending() {
    let f = Fixture::new("pi");
    let id = f.create("leaky", &[]);
    f.report_round(&id, "round one");
    f.end_attempt(0, 0);
    f.wait_exit_recorded(&id, 0);
    let creating = f.home.path().join(".creating");
    assert!(creating.join(format!("round-{id}-0.reported")).exists());
    assert!(creating.join(format!("message-{id}.ts")).exists());
    break_evidence_and_bind_socket(&f, &id, 0);
    f.ok(&["run", "cancel", &id, "--json"]);
    wait_event_count(&f.events(&id), "worker.evidence.failed", 1);
    assert_eq!(f.show(&id)["status"], "cancelled");
    assert_no_control_files(f.home.path(), &id);
}

/// A one-shot Pi worker that fails without merging, with evidence capture
/// failing: the adapter and socket go with the terminal transition, not with
/// evidence success.
#[test]
fn failed_one_shot_pi_run_leaves_no_message_adapter() {
    let f = Fixture::new("pi");
    let repo = f.tools.repo_path().to_str().unwrap().to_string();
    let created = f.ok(&[
        "--output",
        "json",
        "run",
        "create",
        "--kind",
        "spinoff",
        "--headless",
        "--title",
        "one-shot",
        "--task",
        "analyse",
        "--source-branch",
        "main",
        "--source-repo",
        &repo,
    ]);
    let id = created["data"]["run_id"].as_str().unwrap().to_string();
    wait_event_count(&f.events(&id), "supervisor.started", 1);
    f.argv(0);
    assert!(f
        .home
        .path()
        .join(".creating")
        .join(format!("message-{id}.ts"))
        .exists());
    break_evidence_and_bind_socket(&f, &id, 0);
    let changed = f.fail(&[
        "run",
        "message",
        &id,
        "one-shot worker",
        "--round-model",
        "fixture/other",
        "--json",
    ]);
    assert_eq!(changed["error"]["code"], "round_model_unsupported");
    assert!(!kinds(&f.events(&id)).contains(&"worker.message.attempted".into()));
    f.end_attempt(0, 3);
    wait_event_count(&f.events(&id), "worker.evidence.failed", 1);
    assert_eq!(f.show(&id)["status"], "failed");
    assert_no_control_files(f.home.path(), &id);
}

#[test]
fn claude_resident_resumes_by_session_id_and_refuses_mid_round_without_inbox() {
    let f = Fixture::new("claude");
    let id = f.create(
        "review-fix",
        &["--model-fallback", "claude-bridge/fixture-model"],
    );
    let first = f.argv(0);
    assert_eq!(flag_value(&first, "--model"), "fixture-model");
    let session = flag_value(&first, "--session-id").to_string();
    assert!(first.iter().any(|a| a == "--print"));
    assert_eq!(f.node(&id)["claude_session_id"], session);

    // The stub never ran Claude's hook, so no usable inbox was recorded.
    let busy = f.fail(&["run", "message", "review-fix", "hello", "--json"]);
    assert_eq!(busy["error"]["code"], "message_undeliverable");
    assert!(
        busy["error"]["message"]
            .as_str()
            .unwrap()
            .contains("no usable recorded inbox socket"),
        "{busy}"
    );

    f.report_round(&id, "findings listed");
    // Even a failing exit after the round report ends the round, not the run.
    f.end_attempt(0, 3);
    f.wait_exit_recorded(&id, 0);
    std::thread::sleep(Duration::from_millis(1500));
    assert_eq!(f.show(&id)["status"], "pending");
    let changed = f.fail(&[
        "run",
        "message",
        &id,
        "change model",
        "--round-model",
        "anthropic/other",
        "--json",
    ]);
    assert_eq!(changed["error"]["code"], "round_model_unsupported");
    assert!(!f.ctrl.path().join("argv-1").exists());

    let msg = f.ok(&["run", "message", &id, "check the fix", "--json"]);
    assert_eq!(msg["data"]["resumed"]["rebase"]["state"], "up-to-date");
    let second = f.argv(1);
    assert_eq!(flag_value(&second, "--model"), "fixture-model");
    assert_eq!(flag_value(&second, "--resume"), session);
    assert!(!second.iter().any(|a| a == "--session-id"));
    assert!(second.iter().any(|a| a == "--settings"));
    assert!(second.iter().any(|a| a == "--print"));
    assert!(second.last().unwrap().contains("check the fix"));
    assert_eq!(f.node(&id)["claude_session_id"], session);

    let cancelled = f.ok(&["run", "cancel", "review-fix", "--json"]);
    assert!(cancelled["ok"].as_bool().unwrap_or(true));
    f.end_attempt(1, 0);
}

#[test]
fn idle_expiry_preserves_unlanded_work_then_goes_dormant_and_revives() {
    let f = Fixture::new("pi");
    let id = f.create("researcher", &["--idle-expiry", "1s"]);
    f.commit("FINDINGS", "unlanded");
    f.report_round(&id, "findings");
    f.end_attempt(0, 0);
    f.wait_exit_recorded(&id, 0);

    // Unlanded work: preserved, attention raised, never merged.
    wait_event_count(&f.events(&id), "node.resident_attention", 1);
    let shown = f.show("researcher");
    assert_eq!(shown["attention_required"], true);
    assert!(shown["attention"]["reason"]
        .as_str()
        .unwrap()
        .contains("unlanded"));
    assert!(f.worktree.join("FINDINGS").exists());
    assert!(!f.tools.repo_path().join("FINDINGS").exists());
    let waited = f.ok(&["run", "wait", "researcher", "--timeout", "10s", "--json"]);
    assert_eq!(waited["data"]["runs"][0]["attention_required"], true);

    // Landing clears the attention; the next expiry finds everything landed and
    // removes only the worktree (branch and session stay).
    f.ok(&["run", "land", "researcher", "--json"]);
    wait_event_count(&f.events(&id), "node.resident_dormant", 1);
    assert!(!f.worktree.exists());
    let branch = f.node(&id)["branch"].as_str().unwrap().to_string();
    git(f.tools.repo_path(), &["rev-parse", "--verify", &branch]);
    let shown = f.show(&id);
    assert_eq!(shown["resident"]["round_state"], "dormant");
    assert_eq!(shown["attention_required"], false);
    let land = f.ok(&["run", "land", "researcher", "--json"]);
    assert_eq!(land["data"]["reason"], "dormant");

    // A check needs the actual checkout even for a dormant resident, but a
    // refusal must not keep the temporarily recreated worktree or change its
    // landing state. Start with a resolver path that cannot run.
    let resolver = f.ctrl.path().join("resolve-dormant");
    let blocked = f
        .cmd()
        .env("TASKFLEET_MODEL_RESOLVER", &resolver)
        .args(["run", "message", &id, "one follow-up question", "--json"])
        .output()
        .unwrap();
    assert_eq!(
        blocked.status.code(),
        Some(2),
        "{}",
        String::from_utf8_lossy(&blocked.stderr)
    );
    let error = serde_json::from_slice::<Value>(&blocked.stderr).unwrap();
    assert_eq!(error["error"]["code"], "model_resolver_failed");
    let shown = f.show(&id);
    assert_eq!(shown["resident"]["round_state"], "refused");
    assert!(shown["resident"]["dormant_since"].is_string());
    assert!(!f.worktree.exists());
    git(f.tools.repo_path(), &["rev-parse", "--verify", &branch]);

    // Preserve rather than roll back if a faulty resolver has written files;
    // even ignored files are not ours to delete.
    std::fs::write(
        f.tools.repo_path().join(".git/info/exclude"),
        "resolver-cache\n",
    )
    .unwrap();
    std::fs::write(
        &resolver,
        r#"#!/bin/sh
printf '%s\n' 'keep this' > resolver-cache
printf '%s\n' '{"code":"model_interactive_only","message":"This model is for chat only."}'
"#,
    )
    .unwrap();
    std::fs::set_permissions(&resolver, std::fs::Permissions::from_mode(0o700)).unwrap();
    let refused = f.fail(&["run", "message", &id, "still blocked", "--json"]);
    assert_eq!(refused["error"]["code"], "model_interactive_only");
    let cache = f.worktree.join("resolver-cache");
    assert_eq!(std::fs::read_to_string(&cache).unwrap(), "keep this\n");
    std::fs::remove_file(cache).unwrap();
    git(
        f.tools.repo_path(),
        &["worktree", "remove", f.worktree.to_str().unwrap()],
    );
    std::fs::write(&resolver, "#!/bin/sh\nprintf '%s\\n' '{\"model\":\"fixture/revived\",\"args\":[\"--model\",\"fixture/revived\"]}'\n").unwrap();

    // A working resolver now allows the next message to restore the checkout
    // and resume without depending on the caller's environment.
    let msg = f.ok(&[
        "run",
        "message",
        "researcher",
        "one follow-up question",
        "--json",
    ]);
    assert_eq!(msg["data"]["resumed"]["worktree_recreated"], true);
    assert!(f.worktree.join("FINDINGS").exists());
    let second = f.argv(1);
    assert_eq!(
        flag_value(&second, "--session"),
        flag_value(&f.argv(0), "--session")
    );
    let shown = f.show(&id);
    assert_eq!(shown["resident"]["round_state"], "working");
    assert_eq!(shown["manifest"]["model"], "fixture/revived");
    f.ok(&["run", "cancel", &id, "--json"]);
    f.end_attempt(1, 0);
    wait_event_count(&f.events(&id), "supervisor.exited", 1);
    assert_no_creating_leftovers(f.home.path(), &id);
}

#[test]
fn resident_flags_and_round_reports_are_validated() {
    let f = Fixture::new("pi");
    let repo = f.tools.repo_path().to_str().unwrap().to_string();
    let base = [
        "--output",
        "json",
        "run",
        "create",
        "--headless",
        "--title",
        "t",
        "--task",
        "x",
        "--source-branch",
        "main",
        "--source-repo",
        repo.as_str(),
    ];
    let fanout = f.fail(
        &[
            &base[..],
            &["--kind", "fan-out", "--resident", "--name", "x1"],
        ]
        .concat(),
    );
    assert_eq!(fanout["error"]["code"], "invalid_arguments");
    let interactive = f.fail(
        &[
            &base[..],
            &[
                "--kind",
                "spinoff",
                "--interactive",
                "--resident",
                "--name",
                "x1",
            ],
        ]
        .concat(),
    );
    assert_eq!(interactive["error"]["code"], "invalid_arguments");
    let bad = f.fail(
        &[
            &base[..],
            &["--kind", "spinoff", "--resident", "--name", "7up"],
        ]
        .concat(),
    );
    assert_eq!(bad["error"]["code"], "invalid_resident_name");

    // An ordinary run has no rounds; a name that matches nothing keeps the id error.
    let plain = f.ok(&[&base[..], &["--kind", "spinoff"]].concat());
    let plain_id = plain["data"]["run_id"].as_str().unwrap();
    let refused = f.fail(&["node", "round-report", plain_id, "--summary", "x", "--json"]);
    assert_eq!(refused["error"]["code"], "not_resident");
    let not_resident = f.fail(&["run", "interrupt", plain_id, "--json"]);
    assert_eq!(not_resident["error"]["code"], "not_resident");
    let unknown = f.fail(&["run", "show", "nobody-here", "--json"]);
    assert_eq!(unknown["error"]["code"], "invalid_run_id");
    f.ok(&["run", "cancel", plain_id, "--json"]);
    f.end_attempt(0, 0);
}

#[test]
fn rebase_conflicts_land_nothing_and_become_the_rounds_first_task() {
    let f = Fixture::new("pi");
    let id = f.create("fixer", &[]);
    f.commit("CONFLICT", "worker side\n");
    let worker_tip = git(&f.worktree, &["rev-parse", "HEAD"]);
    f.report_round(&id, "fixed on my side");
    f.end_attempt(0, 0);
    f.wait_exit_recorded(&id, 0);
    std::fs::write(f.tools.repo_path().join("CONFLICT"), "main side\n").unwrap();
    git(f.tools.repo_path(), &["add", "CONFLICT"]);
    git(f.tools.repo_path(), &["commit", "-qm", "main side"]);
    let main_before = git(f.tools.repo_path(), &["rev-parse", "main"]);

    // Land refuses and leaves the worker's tree exactly as it was.
    let refused = f.fail(&["run", "land", "fixer", "--json"]);
    assert_eq!(refused["error"]["code"], "land_conflict");
    assert_eq!(git(&f.worktree, &["rev-parse", "HEAD"]), worker_tip);
    assert_eq!(
        git(f.tools.repo_path(), &["rev-parse", "main"]),
        main_before
    );
    assert_eq!(git(&f.worktree, &["status", "--porcelain"]), "");

    // The message rebases anyway and hands the conflict to the worker.
    let msg = f.ok(&["run", "message", "fixer", "continue", "--json"]);
    let rebase = &msg["data"]["resumed"]["rebase"];
    assert_eq!(rebase["state"], "conflicts");
    assert_eq!(rebase["files"], serde_json::json!(["CONFLICT"]));
    let input = f.argv(1).last().unwrap().clone();
    assert!(input.contains("stopped on conflicts"), "{input}");
    assert!(input.contains("`CONFLICT`"));
    let blocked = f.fail(&["run", "land", "fixer", "--wait-exit", "0s", "--json"]);
    assert_eq!(blocked["error"]["code"], "worker_running");
    f.ok(&["run", "cancel", &id, "--json"]);
    f.end_attempt(1, 0);
}

#[test]
fn a_dormant_resident_settles_with_its_saved_pane_as_evidence() {
    let f = Fixture::new("pi");
    // Make the fake tmux refuse to capture a closed window, like real tmux.
    let id = {
        let repo = f.tools.repo_path().to_str().unwrap().to_string();
        let output = f
            .cmd()
            .env("NATIVE_TEST_CAPTURE_REQUIRES_WINDOW", "1")
            .args([
                "--output",
                "json",
                "run",
                "create",
                "--kind",
                "spinoff",
                "--headless",
                "--title",
                "dormant",
                "--task",
                "x",
                "--source-branch",
                "main",
                "--source-repo",
                &repo,
                "--resident",
                "--name",
                "sleeper",
                "--idle-expiry",
                "1s",
            ])
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        let v: Value = serde_json::from_slice(&output.stdout).unwrap();
        v["data"]["run_id"].as_str().unwrap().to_string()
    };
    wait_event_count(&f.events(&id), "supervisor.started", 1);
    // A clean round: drop the materializer's untracked handoff note.
    std::fs::remove_dir_all(f.worktree.join("history")).unwrap();
    f.report_round(&id, "nothing to land");
    f.end_attempt(0, 0);
    f.wait_exit_recorded(&id, 0);
    wait_event_count(&f.events(&id), "node.resident_dormant", 1);
    f.ok(&["run", "cancel", "sleeper", "--json"]);
    wait_event_count(&f.events(&id), "supervisor.exited", 1);
    let shown = f.show(&id);
    assert_eq!(shown["status"], "cancelled");
    assert_eq!(shown["evidence"]["status"], "complete", "{shown}");
    let pane = f
        .home
        .path()
        .join("runs")
        .join(&id)
        .join("evidence/n-0001/final-pane.log");
    assert_eq!(
        std::fs::read_to_string(pane).unwrap(),
        "fixture final pane\n"
    );
    assert_no_creating_leftovers(f.home.path(), &id);
}

/// Resident names are scoped by (repository, creator session): two
/// conversations may each have a `reviewer`, each reaches its own by name, an
/// attributed caller never reaches another session's run by name, and an
/// unattributed caller sees the ambiguity with every full run id.
#[test]
fn resident_names_are_scoped_by_creator_session() {
    const A: &str = "pi:11111111-1111-4111-8111-111111111111";
    const B: &str = "pi:22222222-2222-4222-8222-222222222222";
    const C: &str = "pi:33333333-3333-4333-8333-333333333333";
    let home = TestHome::new();
    let repo = TempDir::new().unwrap();
    git(repo.path(), &["init", "-q", "-b", "main"]);
    git(
        repo.path(),
        &[
            "-c",
            "user.name=F",
            "-c",
            "user.email=f@example.invalid",
            "commit",
            "-q",
            "--allow-empty",
            "-m",
            "init",
        ],
    );
    let run = |session: Option<&str>, args: &[&str]| {
        let mut command = Command::new(env!("CARGO_BIN_EXE_taskfleet"));
        command
            .env("TASKFLEET_HOME", home.path())
            .env("HOME", home.path())
            .env_remove("TASKFLEET_CREATOR_SESSION")
            .current_dir(repo.path())
            .args(args);
        if let Some(session) = session {
            command.env("TASKFLEET_CREATOR_SESSION", session);
        }
        let output = command.output().unwrap();
        let body = if output.status.success() {
            &output.stdout
        } else {
            &output.stderr
        };
        let value: Value = serde_json::from_slice(body).unwrap_or_else(|e| {
            panic!("{args:?}: {e}: {}", String::from_utf8_lossy(&output.stderr))
        });
        (output.status.success(), value)
    };
    let create = |session: Option<&str>, name: &str| {
        run(
            session,
            &[
                "--output",
                "json",
                "run",
                "create",
                "--kind",
                "spinoff",
                "--headless",
                "--title",
                "t",
                "--task",
                "x",
                "--source-branch",
                "main",
                "--source-repo",
                ".",
                "--resident",
                "--name",
                name,
                "--skip-materialize",
            ],
        )
    };
    let (ok, a) = create(Some(A), "reviewer");
    assert!(ok, "{a}");
    let a_id = a["data"]["run_id"].as_str().unwrap().to_string();
    let (ok, b) = create(Some(B), "reviewer");
    assert!(ok, "another session may reuse the name: {b}");
    let b_id = b["data"]["run_id"].as_str().unwrap().to_string();

    // The same session cannot hold two live runs of one name.
    let (ok, dup) = create(Some(A), "reviewer");
    assert!(!ok);
    assert_eq!(dup["error"]["code"], "resident_name_in_use");
    assert!(dup["error"]["message"].as_str().unwrap().contains(&a_id));

    // Each session resolves the name to its own run.
    let show = |session: Option<&str>| run(session, &["run", "show", "reviewer", "--json"]);
    assert_eq!(show(Some(A)).1["data"]["run_id"], a_id);
    assert_eq!(show(Some(B)).1["data"]["run_id"], b_id);

    // An attributed session without such a run is refused, never routed to
    // another conversation's worker; the error names the full ids.
    let (ok, other) = show(Some(C));
    assert!(!ok);
    assert_eq!(other["error"]["code"], "resident_name_other_session");
    let mut both = vec![a_id.clone(), b_id.clone()];
    both.sort();
    assert_eq!(other["error"]["expected"], serde_json::json!(both));
    // `run message` and `run land` share the resolver.
    let (ok, msg) = run(Some(C), &["run", "message", "reviewer", "hi", "--json"]);
    assert!(!ok);
    assert_eq!(msg["error"]["code"], "resident_name_other_session");

    // An unattributed caller (a terminal user) sees the ambiguity, with ids.
    let (ok, ambiguous) = show(None);
    assert!(!ok);
    assert_eq!(ambiguous["error"]["code"], "ambiguous_run_name");
    let message = ambiguous["error"]["message"].as_str().unwrap();
    assert!(
        message.contains(&a_id) && message.contains(&b_id),
        "{message}"
    );
    assert_eq!(ambiguous["error"]["expected"].as_array().unwrap().len(), 2);

    // `run list --creator-session` lists one conversation's runs.
    let (ok, listed) = run(
        Some(B),
        &["run", "list", "--creator-session", "current", "--json"],
    );
    assert!(ok, "{listed}");
    let ids: Vec<&str> = listed["data"]["runs"]
        .as_array()
        .unwrap()
        .iter()
        .map(|r| r["run_id"].as_str().unwrap())
        .collect();
    assert_eq!(ids, vec![b_id.as_str()]);
    let (ok, unset) = run(
        None,
        &["run", "list", "--creator-session", "current", "--json"],
    );
    assert!(!ok);
    assert_eq!(unset["error"]["code"], "creator_session_unset");

    // A verb acting by name from session A touches only A's run.
    let (ok, cancelled) = run(Some(A), &["run", "cancel", "reviewer", "--json"]);
    assert!(ok, "{cancelled}");
    assert_eq!(
        show(None).1["data"]["run_id"],
        b_id,
        "B's run is now unique"
    );
    let (ok, b_shown) = run(None, &["run", "show", &b_id, "--json"]);
    assert!(ok);
    assert_eq!(b_shown["data"]["status"], "pending");

    // An unattributed creator forms its own scope.
    let (ok, plain) = create(None, "reviewer");
    assert!(ok, "{plain}");
    let plain_id = plain["data"]["run_id"].as_str().unwrap().to_string();
    assert_eq!(show(None).1["data"]["run_id"], plain_id);
    assert_eq!(show(Some(B)).1["data"]["run_id"], b_id);
    let (ok, dup) = create(None, "reviewer");
    assert!(!ok);
    assert_eq!(dup["error"]["code"], "resident_name_in_use");
}

/// `run interrupt` (issue `resident-interrupt-round`): the parent stops a
/// resident's current round. Pi gets SIGTERM after the round is recorded as
/// interrupted; the exit is a round end (waiting), the dirty worktree and the
/// native session stay, `run wait` reports the interrupted round, and the
/// next message resumes the same session and says the round was interrupted.
#[test]
fn pi_resident_interrupt_stops_the_round_and_message_resumes_it() {
    let f = Fixture::new("pi");
    let id = f.create("helper", &[]);
    let first = f.argv(0);
    let session = flag_value(&first, "--session").to_string();
    std::fs::write(f.worktree.join("HALF-DONE"), "uncommitted").unwrap();

    // Dry run plans the signal and records nothing.
    let plan = f.ok(&["run", "interrupt", "helper", "--dry-run", "--json"]);
    assert_eq!(plan["data"]["outcome"], "would-interrupt");
    assert_eq!(plan["data"]["signals"], serde_json::json!(["SIGTERM"]));
    assert_eq!(plan["data"]["worker_state"], "live");
    assert!(!kinds(&f.events(&id)).contains(&"node.round_reported".to_string()));

    let stopped = f.ok(&["run", "interrupt", "helper", "--json"]);
    assert_eq!(stopped["data"]["outcome"], "interrupted", "{stopped}");
    assert_eq!(stopped["data"]["signals"], serde_json::json!(["SIGTERM"]));
    assert_eq!(stopped["data"]["round"], 1);
    assert_eq!(stopped["data"]["harness"], "pi");
    let node = f.node(&id);
    assert!(node["worker_exit"].is_object(), "the told exit was awaited");
    assert_eq!(node["resident"]["last_round"]["interrupted"], true);
    assert!(
        f.home
            .path()
            .join(".creating")
            .join(format!("round-{id}-0.reported"))
            .exists(),
        "the Pi stop marker is written as for a round report"
    );

    // The signalled exit after the recorded interrupt is a round end.
    std::thread::sleep(Duration::from_millis(1500));
    let shown = f.show("helper");
    assert_eq!(shown["status"], "pending");
    assert_eq!(shown["attention_required"], false);
    assert_eq!(shown["resident"]["round_state"], "waiting");
    assert_eq!(shown["resident"]["last_round"]["interrupted"], true);
    assert!(f.worktree.join("HALF-DONE").exists(), "worktree untouched");
    let waited = f.ok(&["run", "wait", "helper", "--timeout", "10s", "--json"]);
    let outcome = &waited["data"]["runs"][0];
    assert_eq!(outcome["round_reported"], true);
    assert_eq!(outcome["round_interrupted"], true);
    let text = f
        .cmd()
        .args([
            "--output",
            "text",
            "run",
            "wait",
            "helper",
            "--timeout",
            "10s",
        ])
        .output()
        .unwrap();
    assert!(String::from_utf8_lossy(&text.stdout).contains("round_interrupted=true"));

    // Interrupting again does nothing: no worker process runs.
    let again = f.ok(&["run", "interrupt", &id, "--json"]);
    assert_eq!(again["data"]["outcome"], "between-rounds");
    assert_eq!(again["data"]["signals"], serde_json::json!([]));

    // The next message resumes the same session and tells the worker.
    let msg = f.ok(&[
        "run",
        "message",
        "helper",
        "stop the refactor; only fix the test",
        "--json",
    ]);
    assert_eq!(msg["data"]["delivery"], "resumed");
    assert_eq!(msg["data"]["resumed"]["attempt"], 1);
    assert_eq!(msg["data"]["resumed"]["round"], 2);
    assert_eq!(msg["data"]["resumed"]["rebase"]["state"], "up-to-date");
    assert!(
        f.worktree.join("HALF-DONE").exists(),
        "uncommitted work survives the resume"
    );
    let second = f.argv(1);
    assert_eq!(
        flag_value(&second, "--session"),
        session,
        "same native session"
    );
    let input = second.last().unwrap();
    assert!(input.contains("interrupted your previous round"), "{input}");
    assert!(input.contains("only fix the test"));
    assert_eq!(f.show(&id)["resident"]["round_state"], "working");

    // A worker that reported its own round is left to stop by itself.
    f.report_round(&id, "fixed the test");
    let reported = f.ok(&["run", "interrupt", "helper", "--json"]);
    assert_eq!(reported["data"]["outcome"], "round-reported");
    assert_eq!(reported["data"]["signals"], serde_json::json!([]));
    assert_ne!(f.node(&id)["resident"]["last_round"]["interrupted"], true);
    f.end_attempt(1, 0);
    f.wait_exit_recorded(&id, 1);
    f.ok(&["run", "cancel", &id, "--json"]);
}

/// Claude: SIGINT to the verified `--print` process; the next message resumes
/// the same Claude session with `--resume`.
#[test]
fn claude_resident_interrupt_uses_sigint_and_resumes_the_session() {
    let f = Fixture::new("claude");
    let id = f.create("reviewer", &[]);
    let session = flag_value(&f.argv(0), "--session-id").to_string();

    let stopped = f.ok(&["run", "interrupt", "reviewer", "--json"]);
    assert_eq!(stopped["data"]["outcome"], "interrupted", "{stopped}");
    assert_eq!(stopped["data"]["signals"], serde_json::json!(["SIGINT"]));
    assert_eq!(stopped["data"]["harness"], "claude");
    assert!(f.node(&id)["worker_exit"].is_object());

    std::thread::sleep(Duration::from_millis(1500));
    let shown = f.show(&id);
    assert_eq!(
        shown["status"], "pending",
        "a signalled exit after the interrupt is no failure"
    );
    assert_eq!(shown["resident"]["round_state"], "waiting");
    assert_eq!(shown["resident"]["last_round"]["interrupted"], true);

    let msg = f.ok(&[
        "run",
        "message",
        "reviewer",
        "review only the API",
        "--json",
    ]);
    assert_eq!(msg["data"]["delivery"], "resumed");
    let second = f.argv(1);
    assert_eq!(flag_value(&second, "--resume"), session);
    assert!(second
        .last()
        .unwrap()
        .contains("interrupted your previous round"));
    f.ok(&["run", "cancel", &id, "--json"]);
    f.end_attempt(1, 0);
}

impl Fixture {
    /// Run `run upgrade-lock` with an activation that succeeds only while the
    /// inhibit marker excludes admission, plus `extra` shell in front of it.
    fn upgrade(&self, flags: &[&str], extra: &str) -> std::process::Output {
        let marker = self.home.path().join(".worker-admission-inhibited");
        let script = format!("{extra}test -f '{}'", marker.display());
        let mut args = vec!["--json", "run", "upgrade-lock", "--wait-secs", "5"];
        args.extend_from_slice(flags);
        args.extend_from_slice(&["--", "/bin/sh", "-c", &script]);
        self.cmd().args(&args).output().unwrap()
    }

    /// A resident that reported round one and whose worker exited.
    fn waiting(&self, name: &str) -> String {
        let id = self.create(name, &[]);
        self.argv(0);
        self.commit("ROUND1", "first round");
        self.report_round(&id, "round one");
        self.end_attempt(0, 0);
        self.wait_exit_recorded(&id, 0);
        assert_eq!(self.show(&id)["resident"]["round_state"], "waiting");
        id
    }

    fn supervisor_live(&self, id: &str) -> bool {
        self.show(id)["supervisor"]["alive"] == true
    }
}

fn refusal(out: &std::process::Output) -> Value {
    assert!(
        !out.status.success(),
        "upgrade unexpectedly succeeded: {}",
        String::from_utf8_lossy(&out.stdout)
    );
    serde_json::from_slice::<Value>(&out.stderr)
        .unwrap_or_else(|e| panic!("{e}: {}", String::from_utf8_lossy(&out.stderr)))["error"]
        .clone()
}

/// The `.creating` files a waiting Pi resident keeps between rounds, with
/// their bytes: the round marker, the message adapter, a stale socket path
/// the real adapter leaves, and the private Pi session.
fn kept_files(home: &Path, id: &str) -> Vec<(PathBuf, Vec<u8>)> {
    let creating = home.join(".creating");
    let socket = creating.join(format!("message-{id}-0.sock"));
    if !socket.exists() {
        std::fs::write(&socket, "").unwrap();
    }
    let mut files = vec![
        creating.join(format!("round-{id}-0.reported")),
        creating.join(format!("message-{id}.ts")),
        socket,
    ];
    for entry in std::fs::read_dir(creating.join("pi-sessions").join(id)).unwrap() {
        files.push(entry.unwrap().path());
    }
    files
        .into_iter()
        .map(|path| {
            let bytes = std::fs::read(&path)
                .unwrap_or_else(|e| panic!("{} missing before upgrade: {e}", path.display()));
            (path, bytes)
        })
        .collect()
}

/// A resident waiting between rounds does not block a fleet upgrade: the gate
/// stops its old supervisor, keeps its worktree and `.creating` files exactly
/// as they were, holds a `run message` off while the activation runs, and the
/// next message after the upgrade resumes the same session with a supervisor
/// started by the then-installed binary.
#[test]
fn waiting_resident_lets_upgrade_through_and_resumes_after_it() {
    let f = Fixture::new("pi");
    let id = f.waiting("helper");
    let session = flag_value(&f.argv(0), "--session").to_string();
    let kept = kept_files(f.home.path(), &id);
    assert!(f.supervisor_live(&id));

    // The activation tries to resume the resident mid-upgrade; admission is
    // held exclusively, so the message is refused and starts no attempt.
    let probe = f.ctrl.path().join("message-during-activation.json");
    let during = format!(
        "'{}' --json run message {id} 'too early' 2> '{}' && exit 9; ",
        env!("CARGO_BIN_EXE_taskfleet"),
        probe.display()
    );
    let out = f.upgrade(&[], &during);
    assert!(
        out.status.success(),
        "stdout={} stderr={}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    let data = serde_json::from_slice::<Value>(&out.stdout).unwrap()["data"].clone();
    assert_eq!(data["quiescent"], true, "{data}");
    assert!(data["receipt"].is_null());
    assert_eq!(data["accepted_live_runs"], serde_json::json!([]));
    assert_eq!(data["waiting_residents"][0]["run_id"], id);
    assert_eq!(data["waiting_residents"][0]["supervisor_stopped"], true);
    let busy: Value = serde_json::from_slice(&std::fs::read(&probe).unwrap()).unwrap();
    assert_eq!(busy["error"]["code"], "admission_busy", "{busy}");
    assert!(!f.ctrl.path().join("argv-1").exists());
    assert!(!f.home.path().join(".worker-admission-inhibited").exists());

    // Nothing of the resident changed but its stopped supervisor.
    wait_event_count(&f.events(&id), "supervisor.exited", 1);
    assert!(!f.supervisor_live(&id));
    for (path, bytes) in &kept {
        assert_eq!(
            std::fs::read(path).ok().as_ref(),
            Some(bytes),
            "{} changed across the upgrade",
            path.display()
        );
    }
    assert!(f.worktree.join("ROUND1").exists());
    let shown = f.show(&id);
    assert_eq!(shown["status"], "pending");
    assert_eq!(shown["resident"]["round_state"], "waiting");

    // The next message resumes the same native session and brings up a
    // supervisor again.
    let msg = f.ok(&["run", "message", &id, "round two please", "--json"]);
    assert_eq!(msg["data"]["delivery"], "resumed");
    assert_eq!(msg["data"]["resumed"]["attempt"], 1);
    let second = f.argv(1);
    assert_eq!(flag_value(&second, "--session"), session);
    assert!(second.last().unwrap().contains("round two please"));
    wait_event_count(&f.events(&id), "supervisor.started", 2);
    assert!(f.supervisor_live(&id));

    // Mid-round, the same resident blocks the upgrade again.
    let refused = refusal(&f.upgrade(&[], ""));
    assert_eq!(refused["code"], "upgrade_not_quiescent", "{refused}");
    assert_eq!(refused["details"]["run_ids"], serde_json::json!([id]));
    assert!(f.supervisor_live(&id));

    f.ok(&["run", "cancel", &id, "--json"]);
    f.end_attempt(1, 0);
}

/// A resident still in its round refuses: before its report, and after the
/// report while the worker process has not exited yet.
#[test]
fn mid_round_resident_still_refuses_upgrade() {
    let f = Fixture::new("pi");
    let id = f.create("busy", &[]);
    f.argv(0);
    let refused = refusal(&f.upgrade(&[], ""));
    assert_eq!(refused["code"], "upgrade_not_quiescent", "{refused}");
    assert_eq!(refused["details"]["run_ids"], serde_json::json!([id]));

    f.report_round(&id, "round one");
    let refused = refusal(&f.upgrade(&[], ""));
    assert_eq!(refused["code"], "upgrade_not_quiescent", "{refused}");
    let reasons = &refused["details"]["runs"][0]["reasons"];
    assert!(
        reasons
            .as_array()
            .unwrap()
            .iter()
            .any(|r| r == "agent_live"),
        "{refused}"
    );
    assert!(f.supervisor_live(&id));
    assert!(!f.home.path().join(".worker-admission-inhibited").exists());

    f.ok(&["run", "cancel", &id, "--json"]);
    f.end_attempt(0, 0);
}

/// Refusals that still apply beside a waiting resident (an unpublished
/// creation, a declared target state schema the resident is not at) are
/// decided before anything is touched: its supervisor keeps running and
/// admission is unchanged.
#[test]
fn refusals_beside_a_waiting_resident_touch_nothing() {
    let f = Fixture::new("pi");
    let id = f.waiting("idle");

    let staging = f
        .home
        .path()
        .join(".creating/runs/01m5ch0zbz0qn6hbv5cevcqhpk");
    std::fs::create_dir_all(&staging).unwrap();
    let refused = refusal(&f.upgrade(&[], ""));
    assert_eq!(refused["code"], "upgrade_state_unverifiable", "{refused}");
    assert!(f.supervisor_live(&id));
    std::fs::remove_dir(&staging).unwrap();

    let refused = refusal(&f.upgrade(&["--allow-live-runs", "--target-state-schema", "1"], ""));
    assert_eq!(
        refused["code"], "upgrade_state_schema_incompatible",
        "{refused}"
    );
    assert_eq!(
        refused["details"]["mismatched_run_ids"],
        serde_json::json!([id])
    );
    assert!(f.supervisor_live(&id));
    assert!(!f.home.path().join(".worker-admission-inhibited").exists());

    f.ok(&["run", "cancel", &id, "--json"]);
}
