//! Model resolver coverage through the real native launch, publication, and
//! supervisor paths, with disposable Git, tmux, and worker fixtures.

use std::os::unix::fs::PermissionsExt as _;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};
use std::time::{Duration, Instant};

use serde_json::{json, Value};

mod common;
use common::{NativeSpawnTools, TestHome};

struct Fixture {
    home: TestHome,
    tools: NativeSpawnTools,
    worktree: PathBuf,
}

impl Fixture {
    fn new() -> Self {
        let home = TestHome::new();
        let tools = NativeSpawnTools::new();
        let worktree = tools.worktree("worker");
        for (file, body) in [
            (
                "resolve",
                r#"#!/bin/sh
/bin/pwd -P >> "$RESOLVER_FIXTURE/cwd"
printf '%s\0' "${ANTHROPIC_BASE_URL-<unset>}" "${CLAUDE_CONFIG_DIR-<unset>}" >> "$RESOLVER_FIXTURE/resolver-route"
/bin/cat >> "$RESOLVER_FIXTURE/requests"
if [ -e "$RESOLVER_FIXTURE/reject-agent-dir" ] && [ -n "${PI_CODING_AGENT_DIR:-}" ]; then
  printf '%s\n' '{"code":"worker_model_required","message":"Cannot verify an alternate Pi agent directory."}'
  exit 0
fi
exec /bin/cat "$RESOLVER_FIXTURE/reply"
"#,
            ),
            (
                "worker",
                r#"#!/bin/sh
name=$(/usr/bin/basename "$PWD")
printf '%s\0' "${ANTHROPIC_BASE_URL-<unset>}" "${CLAUDE_CONFIG_DIR-<unset>}" > "$RESOLVER_FIXTURE/worker-route-$name"
printf '%s\0' "$TASKFLEET_MODEL_RESOLVER" "$@" > "$RESOLVER_FIXTURE/argv-$name"
printf '%s' "${PI_CODING_AGENT_DIR-<unset>}" > "$RESOLVER_FIXTURE/agent-dir-$name"
while [ ! -e "$RESOLVER_FIXTURE/crash" ]; do /bin/sleep 0.05; done
case "$PWD" in *-retry) exec /bin/sleep 120;; esac
# Hard-kill only our own Taskfleet shim to exercise the crash backstop.
case "$(/bin/ps -o args= -p "$PPID")" in
  *"run-worker $TASKFLEET_RUN_ID "*) kill -KILL "$PPID" ;;
  *) exit 99 ;;
esac
exit 17
"#,
            ),
        ] {
            let path = home.path().join(file);
            std::fs::write(&path, body).unwrap();
            std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o700)).unwrap();
        }
        std::fs::write(
            home.path().join("config.toml"),
            format!(
                r#"[profiles.fixture]
description="fixture"
capability="fast"
residency="local"
agents=[{{harness="pi",command=["{}","--model","fixture/requested","--provider=fixture","--no-tools"],telemetry="worker-v1"}}]
[profile]
default="fixture"
"#,
                home.path().join("worker").display()
            ),
        )
        .unwrap();
        Self {
            home,
            tools,
            worktree,
        }
    }

    fn command(&self) -> Command {
        let mut command = Command::new(env!("CARGO_BIN_EXE_taskfleet"));
        command
            .env("TASKFLEET_HOME", self.home.path())
            .env("HOME", self.home.path())
            .env("RESOLVER_FIXTURE", self.home.path())
            .env("TASKFLEET_LOG", "info")
            .env_remove("TASKFLEET_MODEL_RESOLVER")
            .env_remove("TASKFLEET_CREATOR_SESSION")
            .env_remove("ANTHROPIC_BASE_URL")
            .env_remove("CLAUDE_CONFIG_DIR")
            .env_remove("PI_CODING_AGENT_DIR")
            .env_remove("TASKFLEET_PI_TRUST_DEFAULT");
        command
    }

    fn create(&self, tools: &NativeSpawnTools, checkout: &Path) -> Command {
        let mut cmd = self.command();
        tools.configure(&mut cmd, checkout, "headless");
        cmd.args([
            "--output",
            "json",
            "run",
            "create",
            "--kind",
            "spinoff",
            "--headless",
            "--source-branch",
            "main",
            "--title",
            "model resolver fixture",
            "--task",
            "do work",
        ]);
        cmd
    }

    fn resolver(&self) -> PathBuf {
        self.home.path().join("resolve")
    }

    fn reply(&self, reply: &Value) {
        std::fs::write(self.home.path().join("reply"), reply.to_string()).unwrap();
    }

    fn requests(&self) -> Vec<Value> {
        std::fs::read_to_string(self.home.path().join("requests"))
            .unwrap()
            .lines()
            .map(|line| serde_json::from_str(line).unwrap())
            .collect()
    }

    fn assert_argv(&self, name: &str, model: &str, resolver: Option<&Path>) {
        let path = self.home.path().join(format!("argv-{name}"));
        wait(|| path.exists());
        let actual = std::fs::read_to_string(path).unwrap();
        let args: Vec<_> = actual.split_terminator('\0').collect();
        assert_eq!(
            &args[..3],
            &[
                resolver.and_then(Path::to_str).unwrap_or(""),
                "--model",
                model
            ]
        );
    }

    fn assert_route(&self, checkout: &str, check: usize, url: &str, config: &str) {
        let expected = format!("{url}\0{config}\0");
        let resolver = std::fs::read_to_string(self.home.path().join("resolver-route")).unwrap();
        assert_eq!(
            resolver
                .split_inclusive('\0')
                .skip(check * 2)
                .take(2)
                .collect::<String>(),
            expected
        );
        assert_eq!(
            std::fs::read_to_string(self.home.path().join(format!("worker-route-{checkout}")))
                .unwrap(),
            expected
        );
    }

    fn show(&self, id: &str) -> Value {
        data(
            self.command()
                .args(["run", "show", id, "--json"])
                .output()
                .unwrap(),
        )
    }

    fn waited(&self, id: &str) -> Value {
        data(
            self.command()
                .args(["run", "wait", id, "--timeout", "10s", "--json"])
                .output()
                .unwrap(),
        )["runs"][0]
            .clone()
    }

    fn list_row(&self, id: &str) -> Value {
        data(
            self.command()
                .args(["run", "list", "--json"])
                .output()
                .unwrap(),
        )["runs"]
            .as_array()
            .unwrap()
            .iter()
            .find(|row| row["run_id"] == id)
            .unwrap()
            .clone()
    }
}

fn data(output: Output) -> Value {
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    serde_json::from_slice::<Value>(&output.stdout).unwrap()["data"].clone()
}

fn error(output: Output, exit: i32) -> Value {
    assert_eq!(
        output.status.code(),
        Some(exit),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert_eq!(output.stdout, [] as [u8; 0]);
    serde_json::from_slice::<Value>(&output.stderr).unwrap()["error"].clone()
}

fn wait(mut ready: impl FnMut() -> bool) {
    let deadline = Instant::now() + Duration::from_secs(25);
    while !ready() {
        assert!(
            Instant::now() < deadline,
            "fixture did not reach expected state"
        );
        std::thread::sleep(Duration::from_millis(30));
    }
}

fn allowed(model: &str) -> Value {
    json!({"model": model, "args": ["--model", model]})
}

#[test]
fn create_checks_worktree_and_child_inherits_resolver_without_a_child_edge_on_refusal() {
    let f = Fixture::new();
    f.reply(&allowed("fixture/allowed"));
    let url = "https://approved.example.invalid/quote'\n$(exit 99)";
    let skipped = f.home.path().join("first-dispatch-skipped");
    let created = data(
        f.create(&f.tools, &f.worktree)
            .args(["--agent-startup-timeout", "3"])
            .env("TASKFLEET_MODEL_RESOLVER", f.resolver())
            .env("NATIVE_TEST_STALE_ROUTE", "1")
            .env("NATIVE_TEST_SKIP_FIRST_DISPATCH", &skipped)
            .env("ANTHROPIC_BASE_URL", url)
            .output()
            .unwrap(),
    );
    assert!(skipped.is_file());
    let id = created["run_id"].as_str().unwrap();
    let events =
        std::fs::read_to_string(f.home.path().join("runs").join(id).join("events.jsonl")).unwrap();
    assert_eq!(
        events
            .lines()
            .filter(|line| line.contains("\"worker.launch_retried\""))
            .count(),
        1
    );
    f.assert_argv("worker", "fixture/allowed", Some(&f.resolver()));
    f.assert_route("worker", 0, url, "<unset>");
    assert!(!f.show(id).to_string().contains("approved.example.invalid"));
    assert_eq!(
        f.requests()[0],
        json!({
            "schema_version": 1, "harness": "pi", "profile": "fixture", "executable": f.home.path().join("worker"),
            "args": ["--model", "fixture/requested", "--provider=fixture", "--no-tools"], "launch_dir": f.worktree,
            "interaction": "autonomous", "resume_session": null,
        })
    );
    assert_eq!(
        std::fs::read_to_string(f.home.path().join("cwd"))
            .unwrap()
            .trim(),
        f.worktree.canonicalize().unwrap().to_str().unwrap()
    );
    assert_eq!(f.show(id)["manifest"]["model"], "fixture/allowed");
    assert_eq!(f.list_row(id)["model"], "fixture/allowed");

    let child_tools = NativeSpawnTools::new();
    let child_checkout = child_tools.worktree("child");
    let refused = json!({"code": "model_unavailable", "message": "Choose a different model.",
        "detail": {"provider": "fixture", "alternatives": ["other"]}});
    f.reply(&refused);
    let child = || {
        f.create(&child_tools, &child_checkout)
            .args([
                "--parent-run-id",
                id,
                "--parent-node-id",
                "n-0001",
                "--idempotency-key",
                "model-child",
            ])
            .output()
            .unwrap()
    };
    let rejected = error(child(), 1);
    let child_id = rejected["details"]["run_id"].as_str().unwrap();
    assert_eq!(rejected["code"], refused["code"]);
    assert_eq!(rejected["message"], refused["message"]);
    assert_eq!(f.requests()[1]["launch_dir"], json!(child_checkout));
    let recorded = &f.show(child_id)["manifest"]["model_refusal"];
    assert_refusal(
        recorded,
        &refused,
        json!({"kind": "child"}),
        json!(["--model", "fixture/requested", "--provider=fixture"]),
    );
    assert_eq!(&f.list_row(child_id)["model_refusal"], recorded);
    assert_eq!(&f.waited(child_id)["model_refusal"], recorded);
    assert_eq!(f.list_row(child_id)["status"], "failed");
    assert_eq!(error(child(), 1), rejected);
    assert_eq!(f.requests().len(), 2);
    assert!(!f.home.path().join("argv-child").exists());
    assert!(!child_checkout.exists());
    assert!(
        !std::fs::read_to_string(f.home.path().join("runs").join(id).join("events.jsonl"))
            .unwrap()
            .contains("child.spawned")
    );

    f.reply(&allowed("fixture/child"));
    let started = data(
        f.create(&child_tools, &child_checkout)
            .env("NATIVE_TEST_STALE_ROUTE", "1")
            .env("CLAUDE_CONFIG_DIR", "")
            .args([
                "--parent-run-id",
                id,
                "--parent-node-id",
                "n-0001",
                "--idempotency-key",
                "model-child-allowed",
            ])
            .output()
            .unwrap(),
    );
    f.assert_argv("child", "fixture/child", Some(&f.resolver()));
    f.assert_route("child", 2, "<unset>", "");
    assert_eq!(
        f.list_row(started["run_id"].as_str().unwrap())["model"],
        "fixture/child"
    );
}

#[test]
fn pi_worker_can_create_with_an_explicit_profile_and_the_native_agent_dir() {
    let f = Fixture::new();
    std::fs::write(f.home.path().join("reject-agent-dir"), "").unwrap();
    f.reply(&allowed("fixture/requested"));
    let creator = "12345678-1234-1234-1234-123456789abc";
    let parent = data(
        f.create(&f.tools, &f.worktree)
            .args(["--pi-trust-default", "approve"])
            .env("TASKFLEET_CREATOR_SESSION", format!("pi:{creator}"))
            .env("TASKFLEET_MODEL_RESOLVER", f.resolver())
            .output()
            .unwrap(),
    );
    let parent_id = parent["run_id"].as_str().unwrap();
    assert_eq!(
        f.show(parent_id)["created_by_session"]["session_id"],
        creator
    );

    let isolated_default = f.home.path().join(".pi/agent");
    let parent_dir = f.home.path().join("agent-dir-worker");
    wait(|| {
        std::fs::read_to_string(&parent_dir).is_ok_and(|s| s == isolated_default.to_str().unwrap())
    });

    // Tilde expansion with HOME unset independently gets the account home.
    // Use it as an input string only: keep state, Git config, resolver output,
    // and worker output isolated, and skip reading a real Pi trust store.
    let account = Command::new("/bin/bash")
        .args(["--noprofile", "--norc", "-c", "printf '%s' ~"])
        .env_remove("HOME")
        .env_remove("BASH_ENV")
        .output()
        .unwrap();
    assert!(account.status.success());
    let account_home = Path::new(std::str::from_utf8(&account.stdout).unwrap());
    assert!(account_home.is_absolute());
    let default = account_home.join(".pi/agent");
    f.reply(&json!({"model": "fixture/requested", "args": ["--model", "fixture/requested", "--no-approve"]}));

    let child_tools = NativeSpawnTools::new();
    let child_checkout = child_tools.worktree("child");
    let create_from_worker = |home: &Path, dir: &Path| {
        f.create(&child_tools, &child_checkout)
            .current_dir(&f.worktree)
            .env("HOME", home)
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .env("XDG_CONFIG_HOME", f.home.path().join("xdg"))
            .env("NATIVE_TEST_REPO", f.tools.repo_path())
            .args([
                "--profile",
                "fixture",
                "--model-fallback",
                "fixture/fallback",
            ])
            .env("TASKFLEET_RUN_ID", parent_id)
            .env("TASKFLEET_NODE_ID", "n-0001")
            .env("TASKFLEET_ATTEMPT", "0")
            .env("TASKFLEET_MODEL_RESOLVER", f.resolver())
            .env("PI_CODING_AGENT_DIR", dir)
            .env("NATIVE_TEST_SERVER_PI_AGENT_DIR", "/stale-agent-dir")
            .output()
            .unwrap()
    };
    let alternate = f.home.path().join("alternate-pi-agent");
    for (home, dir) in [
        (account_home, &alternate),
        (f.home.path(), &isolated_default),
    ] {
        assert_eq!(
            error(create_from_worker(home, dir), 1)["code"],
            "worker_model_required"
        );
        assert!(!child_checkout.exists());
    }

    let started = data(create_from_worker(account_home, &default));
    let child = f.show(started["run_id"].as_str().unwrap());
    assert_eq!(child["created_by_run_id"], parent_id);
    assert!(child["created_by_session"].is_null());
    assert_eq!(child["manifest"]["model"], "fixture/requested");
    let requests = f.requests();
    assert_eq!(requests[1], requests[3]);
    assert_eq!(requests[2], requests[3]);
    assert_eq!(requests[3]["profile"], "fixture");
    assert_eq!(
        requests[3]["args"],
        json!([
            "--model",
            "fixture/requested",
            "--provider=fixture",
            "--no-tools"
        ])
    );
    let dir = f.home.path().join("agent-dir-child");
    wait(|| std::fs::read_to_string(&dir).is_ok_and(|s| s == default.to_str().unwrap()));
}

fn assert_refusal(recorded: &Value, reply: &Value, launch: Value, model_args: Value) {
    assert_eq!(recorded["code"], reply["code"]);
    assert_eq!(recorded["message"], reply["message"]);
    assert_eq!(recorded.get("detail"), reply.get("detail"));
    assert_eq!(recorded["launch"], launch);
    assert_eq!(
        recorded["selection"],
        json!({"harness": "pi", "profile": "fixture", "profile_source": "user-default", "model_args": model_args})
    );
    assert!(recorded["at"]
        .as_str()
        .unwrap()
        .parse::<jiff::Timestamp>()
        .is_ok());
}

#[test]
fn create_refusal_keeps_detail_and_drops_bad_detail_without_allowing_a_launch() {
    let reply = json!({"code": "model_unavailable", "message": "Choose a different model."});
    let good = json!({"source": {"kind": "operator"}, "alternatives": ["first", "second"]});
    let nested = |arrays| {
        format!(
            r#"{{"deep":{}0{}}}"#,
            "[".repeat(arrays),
            "]".repeat(arrays)
        )
    };
    let at_depth_limit = nested(31); // 31 arrays plus the outer object
    for (raw_detail, expected_detail, warned) in [
        (Some(good.to_string()), Some(good), false),
        (None, None, false),
        (Some(r#"["not an object"]"#.into()), None, true),
        (Some("null".into()), None, true),
        (Some(r#"{"n":1e9999}"#.into()), None, true),
        (
            Some(at_depth_limit.clone()),
            Some(serde_json::from_str(&at_depth_limit).unwrap()),
            false,
        ),
        (Some(nested(32)), None, true),
        (Some(nested(125)), None, true),
        (
            Some(json!({"large": "x".repeat(16 * 1024)}).to_string()),
            None,
            true,
        ),
    ] {
        let f = Fixture::new();
        let mut expected = reply.clone();
        if let Some(detail) = expected_detail {
            expected["detail"] = detail;
        }
        let wire = raw_detail.map_or_else(|| reply.to_string(), |raw| {
            format!(r#"{{"code":"model_unavailable","message":"Choose a different model.","detail":{raw}}}"#)
        });
        std::fs::write(f.home.path().join("reply"), wire).unwrap();
        let rejected = error(
            f.create(&f.tools, &f.worktree)
                .env("TASKFLEET_MODEL_RESOLVER", f.resolver())
                .output()
                .unwrap(),
            1,
        );
        assert_eq!(rejected["code"], reply["code"]);
        assert_eq!(rejected["message"], reply["message"]);
        let id = rejected["details"]["run_id"].as_str().unwrap();
        let row = f.list_row(id);
        assert_eq!(row["status"], "failed");
        let recorded = &row["model_refusal"];
        assert_refusal(
            recorded,
            &expected,
            json!({"kind": "create"}),
            json!(["--model", "fixture/requested", "--provider=fixture"]),
        );
        assert_eq!(&f.show(id)["manifest"]["model_refusal"], recorded);
        assert_eq!(&f.waited(id)["model_refusal"], recorded);
        let log = std::fs::read_to_string(f.home.path().join("logs/taskfleet.log.jsonl")).unwrap();
        assert_eq!(
            log.contains("dropped invalid resolver refusal detail"),
            warned,
            "{log}"
        );
        assert!(!f.home.path().join("argv-worker").exists());
    }
}

#[test]
fn unsafe_route_handoff_stops_an_approved_launch() {
    let f = Fixture::new();
    let route_dir = f.home.path().join(".route-env");
    std::os::unix::fs::symlink(f.home.path(), &route_dir).unwrap();
    f.reply(&allowed("fixture/allowed"));
    let rejected = error(
        f.create(&f.tools, &f.worktree)
            .env("TASKFLEET_MODEL_RESOLVER", f.resolver())
            .output()
            .unwrap(),
        2,
    );
    assert_eq!(f.requests().len(), 1);
    assert!(rejected["message"]
        .as_str()
        .unwrap()
        .contains("route handoff directory is not private"));
    assert!(!f.home.path().join("argv-worker").exists());
}

#[test]
fn absent_resolver_preserves_profile_argv() {
    let f = Fixture::new();
    let result = data(f.create(&f.tools, &f.worktree).output().unwrap());
    f.assert_argv("worker", "fixture/requested", None);
    let row = f.list_row(result["run_id"].as_str().unwrap());
    assert!(row.get("model").is_none());
    assert!(row.get("model_refusal").is_none());
    assert!(!f.home.path().join("requests").exists());
}

#[test]
fn unavailable_or_invalid_resolver_fails_closed() {
    for reply in [
        None,
        Some("{definitely not JSON}"),
        Some(r#"{"model":"fixture/bad","args":["--session","other"]}"#),
    ] {
        let f = Fixture::new();
        let disabled = f.resolver().with_extension("disabled");
        if let Some(reply) = reply {
            std::fs::write(f.home.path().join("reply"), reply).unwrap();
        } else {
            std::fs::rename(f.resolver(), &disabled).unwrap();
        }
        let create = || {
            f.create(&f.tools, &f.worktree)
                .env("TASKFLEET_MODEL_RESOLVER", f.resolver())
                .args(["--idempotency-key", "retry-after-outage"])
                .output()
                .unwrap()
        };
        let rejected = error(create(), 2);
        assert_eq!(rejected["code"], "model_resolver_failed");
        assert!(!rejected.to_string().contains("definitely"));
        let refusal_id = rejected["details"]["run_id"].as_str().unwrap();
        assert_eq!(
            f.list_row(refusal_id)["model_refusal"]["code"],
            rejected["code"]
        );
        assert!(!f.home.path().join("argv-worker").exists());
        assert!(!f.worktree.exists());

        if reply.is_none() {
            std::fs::rename(&disabled, f.resolver()).unwrap();
        }
        f.reply(&allowed("fixture/restored"));
        let created = data(create());
        assert_ne!(created["run_id"], refusal_id);
        assert_eq!(f.list_row(refusal_id)["status"], "failed");
        f.assert_argv("worker", "fixture/restored", Some(&f.resolver()));
    }
}

#[test]
fn auto_retry_checks_the_recorded_selection_again() {
    auto_retry(false);
}

#[test]
fn refused_auto_retry_retains_the_original_model_and_refusal() {
    auto_retry(true);
}

fn auto_retry(refuse: bool) {
    let f = Fixture::new();
    std::fs::write(f.tools.repo_path().join(".git/info/exclude"), "history/\n").unwrap();
    f.reply(&allowed("fixture/first"));
    let result = data(
        f.create(&f.tools, &f.worktree)
            .env("TASKFLEET_MODEL_RESOLVER", f.resolver())
            .env("TASKFLEET_DEATH_GRACE_SECS", "0")
            .env("TASKFLEET_AGENT_RETRY_BACKOFF_SECS", "0")
            .env("NATIVE_TEST_RETRY_PATHS", "1")
            .env("NATIVE_TEST_STALE_ROUTE", "1")
            .env("CLAUDE_CONFIG_DIR", "/approved config")
            .output()
            .unwrap(),
    );
    let id = result["run_id"].as_str().unwrap();
    f.assert_argv("worker", "fixture/first", Some(&f.resolver()));
    let refusal = json!({"code": "model_unavailable", "message": "Retry cannot launch this model.",
        "detail": {"model": "fixture/first"}});
    let reply = if refuse {
        refusal.clone()
    } else {
        allowed("fixture/retry")
    };
    f.reply(&reply);
    // Retry must not consult the user's current profile to replace the candidate.
    std::fs::remove_file(f.home.path().join("config.toml")).unwrap();
    std::fs::write(f.home.path().join("crash"), "").unwrap();
    if refuse {
        wait(|| f.list_row(id)["status"] == "failed");
        let row = f.list_row(id);
        assert_eq!(row["model"], "fixture/first");
        let recorded = &row["model_refusal"];
        assert_refusal(
            recorded,
            &refusal,
            json!({"kind": "retry", "attempt": 1}),
            json!(["--model", "fixture/first"]),
        );
        assert_eq!(&f.show(id)["manifest"]["model_refusal"], recorded);
        assert_eq!(&f.waited(id)["model_refusal"], recorded);
        assert!(!f.home.path().join("argv-worker-retry").exists());
    } else {
        wait(|| f.list_row(id)["model"] == "fixture/retry");
        f.assert_argv("worker-retry", "fixture/retry", Some(&f.resolver()));
        f.assert_route("worker-retry", 1, "<unset>", "/approved config");
    }
    let requests = f.requests();
    assert_eq!(requests.len(), 2);
    assert_eq!(requests[1]["args"], json!(["--model", "fixture/first"]));
    assert_eq!(
        requests[1]["launch_dir"],
        json!(f.worktree.with_file_name("worker-retry"))
    );
}
