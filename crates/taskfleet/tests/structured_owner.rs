#![cfg(target_os = "linux")]

mod common;

use std::io::Write;
use std::os::unix::fs::PermissionsExt;
use std::os::unix::process::ExitStatusExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};

use serde_json::{json, Value};
use taskfleet_core::structured::{
    delivery::{self, Answer, Dialog, Fact as Delivery},
    AttemptChange, AttemptClaim, AttemptControl, AttemptControlFact, AttemptEpoch, AttemptSession,
    AttemptTransition, FixtureActivity, OwnerObservation, ProcessBirth, StructuredExit,
    ATTEMPT_CONTROL, ATTEMPT_TRANSITION,
};
use taskfleet_core::{NodeId, RunPaths};
use uuid::Uuid;

const INPUT: &[u8] = b"private fixture canary\n";

#[test]
fn isolated_pending_structured_start_blocks_activation_even_with_overrides() {
    let f = Fixture::new();
    checked(
        f.cmd()
            .args(["run", "init-isolated", "--json"])
            .output()
            .unwrap(),
    );
    let run = f.publish();
    let record = f.root().join("formats/5/records").join(&run);
    let events = std::fs::read(record.join("events.jsonl")).unwrap();
    assert!(!f.root().join("runs").exists());
    assert!(!f.manager_log.exists());
    let activation = f.root().join("activation-ran");
    let result = f
        .cmd()
        .args([
            "run",
            "upgrade-lock",
            "--allow-live-runs",
            "--target-state-schema",
            "5",
            "--abandon-stale-creations",
            "--",
            "/usr/bin/touch",
        ])
        .arg(&activation)
        .output()
        .unwrap();
    assert!(!result.status.success());
    let error: Value = serde_json::from_slice(&result.stderr).unwrap();
    assert_eq!(error["error"]["code"], "upgrade_state_unverifiable");
    assert!(error["error"]["message"]
        .as_str()
        .unwrap()
        .contains("pending launch"));
    assert!(!activation.exists() && !f.root().join(".worker-admission-inhibited").exists());
    assert_eq!(std::fs::read(record.join("events.jsonl")).unwrap(), events);
}
const FIXTURE: &str = "#!/bin/sh\nprintf 'worker entered\n' > .entered\nprintf 'READY\n'\n";

#[test]
fn isolated_structured_transcript_resolves_against_logical_home() {
    let p = ReadyPi::with_layout(true);
    let shown = data(p.run("show", &[]));
    let listed = p.list();
    let record = format!("formats/5/records/{}", p.id);
    for row in [shown, listed] {
        assert_eq!(row["run_root"], record);
        assert_eq!(
            row["node_transcripts"][0]["live"],
            json!({
                "anchor": "state-root", "availability": "available", "path": format!("{record}/pi-rpc-session.jsonl")
            })
        );
    }
}

struct Fixture {
    home: common::TestHome,
    repo: PathBuf,
    executable: PathBuf,
    manager: PathBuf,
    preflight: PathBuf,
    manager_log: PathBuf,
    pi: bool,
    codex: bool,
}

impl Fixture {
    fn new() -> Self {
        let home = common::TestHome::new();
        let root = home.path().canonicalize().unwrap();
        let repo = root.join("repo");
        std::fs::create_dir(&repo).unwrap();
        for args in [
            vec!["init", "-q", "--initial-branch=main"],
            vec![
                "-c",
                "user.name=Alice",
                "-c",
                "user.email=alice@example.org",
                "commit",
                "-q",
                "--allow-empty",
                "-m",
                "initial",
            ],
        ] {
            checked(
                Command::new("git")
                    .current_dir(&repo)
                    .args(args)
                    .env("GIT_CONFIG_GLOBAL", "/dev/null")
                    .output()
                    .unwrap(),
            );
        }
        // Trusted preparation hook leaves evidence we can count after a crash.
        std::fs::write(
            repo.join(".workmux.yaml"),
            "post_create:\n  - echo setup >> .setup-count\n",
        )
        .unwrap();
        let executable = root.join("fixture");
        exec_file(&executable, FIXTURE);
        let manager_log = root.join("manager.log");
        let manager = root.join("systemd-run");
        exec_file(
            &manager,
            r"#!/usr/bin/python3
import json, os, sys
args = sys.argv[1:]
if '--version' in args:
    assert args == ['--user', '--expand-environment=no', '--version']
    print('systemd ' + os.environ.get('FAKE_SYSTEMD_VERSION', '255'))
    sys.exit(0)
assert '--service-type=exec' in args
assert '--property=KillMode=control-group' in args
assert '--property=Restart=no' in args
assert '--property=Delegate=no' in args
assert '--property=TimeoutStopSec=3s' in args
assert '--property=StandardError=null' in args
command = args[args.index('--')+1:]
assert len(command) == 5 and command[1:3] == ['attempt', 'owner']
with open(os.environ['FAKE_MANAGER_LOG'], 'a') as f:
    f.write(json.dumps(args) + '\n')
# Acknowledging StartTransientUnit does not prove a claim or grant retry.
",
        );
        let preflight = root.join("systemctl");
        exec_file(
            &preflight,
            "#!/bin/sh\n[ -z \"$FAKE_NO_MANAGER\" ] || exit 1\nprintf '255.1\\n'\n",
        );
        let this = Self {
            home,
            repo,
            executable,
            manager,
            preflight,
            manager_log,
            pi: false,
            codex: false,
        };
        common::create_private_dir_all(&this.root().join("runtime"));
        this
    }

    fn root(&self) -> PathBuf {
        self.home.path().canonicalize().unwrap()
    }

    fn cmd(&self) -> Command {
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_taskfleet"));
        cmd.env("TASKFLEET_HOME", self.root())
            .env("TASKFLEET_LOG", "info")
            .env("TASKFLEET_TEST_STRUCTURED_HOME", self.root())
            .env("TASKFLEET_TEST_SYSTEMCTL_BIN", &self.preflight)
            .env("HOME", self.root())
            .env("XDG_RUNTIME_DIR", self.root().join("runtime"))
            .env("SYSTEMD_RUN_BIN", &self.manager)
            .env("FAKE_MANAGER_LOG", &self.manager_log)
            .env("TMUX_BIN", "/nonexistent/tmux")
            .env("WORKMUX_BIN", "/nonexistent/workmux")
            .env_remove("TMUX")
            .env_remove("FAKE_NO_MANAGER")
            .env_remove("FAKE_SYSTEMD_VERSION")
            .env_remove("TASKFLEET_TEST_DIRECT_CRASH_AT");
        cmd
    }

    fn create(&self, cut: Option<&str>, no_hooks: bool) -> Output {
        let mut cmd = self.cmd();
        cmd.args(["attempt", "create", "--repo"])
            .arg(&self.repo)
            .args(["--source", "main", "--fixture"])
            .arg(&self.executable)
            .args(["--key", "same-operation"]);
        if let Some(cut) = cut {
            cmd.env("TASKFLEET_TEST_DIRECT_CRASH_AT", cut);
        }
        if no_hooks {
            cmd.arg("--no-hooks");
        }
        if self.pi {
            cmd.arg("--pi-rpc-fixture");
        } else if self.codex {
            cmd.arg("--codex-rpc-fixture");
        }
        let mut cmd = cmd
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        cmd.stdin.take().unwrap().write_all(INPUT).unwrap();
        cmd.wait_with_output().unwrap()
    }

    fn publish(&self) -> String {
        assert_eq!(
            self.create(Some("published"), true).status.signal(),
            Some(libc::SIGKILL)
        );
        let output = checked(self.create(None, true));
        let data: Value = serde_json::from_slice(&output.stdout).unwrap();
        assert_eq!(data["phase"], "published");
        data["run_id"].as_str().unwrap().into()
    }

    fn paths(&self, id: &str) -> RunPaths {
        let root = self.root();
        let native = root.join("formats/5");
        let records = if native.is_dir() {
            native.join("records")
        } else {
            root.join("runs")
        };
        RunPaths::new(records.join(id), id).unwrap()
    }

    fn node(&self, id: &str) -> taskfleet_core::Node {
        taskfleet_core::read_node(&self.paths(id), &NodeId::parse_str("n-0001").unwrap()).unwrap()
    }
}

fn exec_file(path: &Path, text: &str) {
    std::fs::write(path, text).unwrap();
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o700)).unwrap();
}

fn checked(output: Output) -> Output {
    assert!(
        output.status.success(),
        "{}\n{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    output
}

#[test]
fn creator_death_preserves_one_reservation_and_never_reruns_setup() {
    for cut in [
        "reservation",
        "request",
        "intent",
        "git",
        "setup",
        "manifest",
        "node",
        "delivery-body-written",
        "delivery-file-synced",
        "delivery-directory-synced",
        "delivery-intent",
        "prepared",
        "published",
    ] {
        let f = Fixture::new();
        assert_eq!(
            f.create(Some(cut), false).status.signal(),
            Some(libc::SIGKILL),
            "{cut}"
        );
        let replay = f.create(None, false);
        if cut == "published" {
            checked(replay);
        } else {
            assert!(!replay.status.success());
            assert!(
                String::from_utf8_lossy(&replay.stderr).contains("reserved but not published"),
                "{cut}: {:?}",
                replay.stderr
            );
        }
        assert!(
            !f.manager_log.exists(),
            "{cut}: no owner requested from staging or a lookup"
        );
        let worktrees = f.root().join("repo__worktrees");
        if let Ok(entries) = std::fs::read_dir(worktrees) {
            let entries: Vec<_> = entries.map(|e| e.unwrap().path()).collect();
            assert_eq!(entries.len(), 1, "{cut}");
            assert!(!entries[0].join(".entered").exists());
            let setup = std::fs::read_to_string(entries[0].join(".setup-count")).ok();
            assert_eq!(
                setup.as_deref(),
                (cut != "git").then_some("setup\n"),
                "{cut}"
            );
        }
    }
}

#[test]
fn fixture_requires_opt_in_and_failed_preflight_leaves_the_start_unspent() {
    let f = Fixture::new();
    let refused = f
        .cmd()
        .env_remove("TASKFLEET_TEST_STRUCTURED_HOME")
        .args(["attempt", "create", "--repo"])
        .arg(&f.repo)
        .args(["--source", "main", "--fixture"])
        .arg(&f.executable)
        .args(["--key", "not-opted-in"])
        .stdin(Stdio::null())
        .output()
        .unwrap();
    assert!(!refused.status.success());
    assert!(!f.root().join(".creating").exists());
    let id = f.publish();
    for (flag, value) in [("FAKE_SYSTEMD_VERSION", "253"), ("FAKE_NO_MANAGER", "yes")] {
        let refused = f
            .cmd()
            .env(flag, value)
            .args(["supervise", &id, "--once"])
            .output()
            .unwrap();
        assert!(!refused.status.success());
        assert!(f.node(&id).structured_attempt.unwrap().unit.is_none());
        assert!(!f.manager_log.exists());
    }
    checked(f.cmd().args(["supervise", &id, "--once"]).output().unwrap());
    assert_eq!(
        std::fs::read_to_string(&f.manager_log)
            .unwrap()
            .lines()
            .count(),
        1
    );
}

#[test]
fn supervisor_death_before_or_after_manager_request_never_requests_a_second_unit() {
    for (cut, effects) in [("launch-intent", 0), ("unit-requested", 1)] {
        let f = Fixture::new();
        let id = f.publish();
        let supervisor = f
            .cmd()
            .args(["supervise", &id, "--once"])
            .env("TASKFLEET_TEST_DIRECT_CRASH_AT", cut)
            .output()
            .unwrap();
        assert_eq!(
            supervisor.status.signal(),
            Some(libc::SIGKILL),
            "{cut}: {:?}",
            supervisor.stderr
        );
        checked(f.cmd().args(["supervise", &id, "--once"]).output().unwrap());
        let argv = std::fs::read_to_string(&f.manager_log).unwrap_or_default();
        assert_eq!(argv.lines().count(), effects);
        assert!(!argv.contains("private fixture canary"));
        let events = std::fs::read_to_string(f.paths(&id).events()).unwrap();
        assert_eq!(events.matches("launch-requested").count(), 1);
        assert!(!events.contains("private fixture canary"));
        assert!(f.node(&id).structured_attempt.unwrap().claim.is_none());
    }
}

fn transition(paths: &RunPaths, epoch: &AttemptEpoch, change: AttemptChange) {
    taskfleet_core::append_and_apply_event(
        paths,
        ATTEMPT_TRANSITION,
        Some(&epoch.node_id),
        None,
        serde_json::to_value(AttemptTransition {
            epoch: epoch.clone(),
            change,
        })
        .unwrap(),
    )
    .unwrap();
}

struct ReadyPi {
    f: Fixture,
    id: String,
    paths: RunPaths,
    epoch: AttemptEpoch,
    invocation: Uuid,
    session: AttemptSession,
    checkout: String,
}

impl ReadyPi {
    fn new() -> Self {
        Self::with_layout(false)
    }

    fn with_layout(isolated: bool) -> Self {
        let mut f = Fixture::new();
        if isolated {
            checked(
                f.cmd()
                    .args(["run", "init-isolated", "--json"])
                    .output()
                    .unwrap(),
            );
        }
        f.pi = true;
        let id = f.publish();
        let paths = f.paths(&id);
        let node = f.node(&id);
        let checkout = node.worktree_path.unwrap();
        let epoch = node.structured_attempt.unwrap().epoch;
        let invocation = Uuid::new_v4();
        let unit = "fixture-control.service".to_owned();
        let file = paths.root.join("pi-rpc-session.jsonl");
        let session = AttemptSession {
            session_id: Uuid::new_v4().to_string(),
            resume_handle: file.display().to_string(),
        };
        let header =
            json!({"type":"session", "version":3, "id":session.session_id, "cwd":checkout});
        common::write_private_file(&file, format!("{header}\n").as_bytes());
        // No real process: exercise control ingestion against an applied journal
        // prefix. The duplex Pi unit test drives real framing and active steering.
        common::write_private_file(&paths.supervisor_pid(), b"unreadable synthetic identity\n");
        let this = Self {
            f,
            id,
            paths,
            epoch,
            invocation,
            session,
            checkout,
        };
        transition(
            &this.paths,
            &this.epoch,
            AttemptChange::LaunchRequested { unit: unit.clone() },
        );
        transition(
            &this.paths,
            &this.epoch,
            AttemptChange::Claimed {
                unit,
                claim: AttemptClaim {
                    invocation_id: invocation,
                    boot_id: Uuid::new_v4(),
                    uid: unsafe { libc::geteuid() },
                    owner: birth(std::process::id()),
                },
            },
        );
        this.control(AttemptControlFact::Scope {
            cgroup: "/synthetic".into(),
        });
        transition(
            &this.paths,
            &this.epoch,
            AttemptChange::ChildRegistered {
                observation: this.observation(1),
                child: ProcessBirth {
                    pid: 1,
                    start_ticks: 2,
                },
            },
        );
        transition(
            &this.paths,
            &this.epoch,
            AttemptChange::SessionBound {
                observation: this.observation(2),
                session: this.session.clone(),
            },
        );
        this.control(AttemptControlFact::Authorize);
        let request = taskfleet_core::read_all_events(&this.paths.events())
            .unwrap()
            .into_iter()
            .find(|e| e.kind == delivery::EVENT)
            .unwrap();
        let initial = uuid(request.data["fact"]["request"]["id"].clone());
        let native = Uuid::new_v4();
        this.delivery(Delivery::Claim {
            id: initial,
            native,
        });
        this.delivery(Delivery::Ack {
            id: initial,
            native,
            accepted: true,
        });
        this
    }

    fn observation(&self, seq: u64) -> OwnerObservation {
        OwnerObservation {
            seq,
            invocation_id: self.invocation,
        }
    }

    fn event(&self, kind: &str, data: Value) {
        taskfleet_core::append_and_apply_event(
            &self.paths,
            kind,
            Some(&self.epoch.node_id),
            None,
            data,
        )
        .unwrap();
    }

    fn delivery(&self, fact: Delivery) {
        self.event(
            delivery::EVENT,
            json!(delivery::Entry {
                epoch: self.epoch.clone(),
                invocation_id: Some(self.invocation),
                fact
            }),
        );
    }

    fn control(&self, fact: AttemptControlFact) {
        self.event(
            ATTEMPT_CONTROL,
            json!(AttemptControl {
                epoch: self.epoch.clone(),
                invocation_id: Some(self.invocation),
                fact
            }),
        );
    }

    fn dialog(&self, answer: Answer, deadline: jiff::Timestamp) -> Uuid {
        let id = Uuid::new_v4();
        let native = Uuid::new_v4();
        common::write_private_file(&self.paths.root.join("structured-bodies").join(format!("d-{id}")),
            br#"{"title":"dialog-secret-canary","options":["allow","deny"],"id":"native-id-canary"}"#);
        self.delivery(Delivery::Dialog {
            dialog: Dialog {
                id,
                native,
                answer,
                deadline,
            },
        });
        id
    }

    fn run(&self, verb: &str, args: &[&str]) -> Output {
        self.f
            .cmd()
            .args(["run", verb, &self.id, "--json"])
            .args(args)
            .output()
            .unwrap()
    }

    fn message(&self, key: &str, bytes: &str, extra: &[&str]) -> Output {
        self.run(
            "message",
            &[&["--idempotency-key", key], extra, &["--", bytes]].concat(),
        )
    }

    fn reply(&self, id: Uuid, key: &str, bytes: &[u8]) -> Output {
        let mut child = self
            .f
            .cmd()
            .args([
                "run",
                "reply",
                &self.id,
                &id.to_string(),
                "--idempotency-key",
                key,
                "--json",
            ])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        child.stdin.take().unwrap().write_all(bytes).unwrap();
        child.wait_with_output().unwrap()
    }

    fn wait(&self, terminal: bool, code: i32) -> Value {
        let mut args = vec!["--fail-on-error", "--timeout", "150ms"];
        if terminal {
            args.push("--terminal");
        }
        let output = self.run("wait", &args);
        assert_eq!(
            output.status.code(),
            Some(code),
            "{}\n{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
        serde_json::from_slice::<Value>(&output.stdout).unwrap()["data"]["runs"][0].clone()
    }

    fn list(&self) -> Value {
        data(
            self.f
                .cmd()
                .args(["run", "list", "--json"])
                .output()
                .unwrap(),
        )["runs"]
            .as_array()
            .unwrap()
            .iter()
            .find(|r| r["run_id"] == self.id)
            .unwrap()
            .clone()
    }
}

fn uuid(value: Value) -> Uuid {
    serde_json::from_value(value).unwrap()
}

fn data(output: Output) -> Value {
    serde_json::from_slice::<Value>(&checked(output).stdout).unwrap()["data"].clone()
}

fn reject(output: Output, code: &str) {
    assert_eq!(output.status.code(), Some(1), "{output:?}");
    let error = serde_json::from_slice::<Value>(&output.stderr).unwrap();
    assert_eq!(error["error"]["code"], code, "{error}");
}

#[test]
fn parent_controls_keep_request_ids_and_private_typed_answers() {
    let p = ReadyPi::new();
    reject(p.run("message", &["hello"]), "delivery_key_required");
    reject(
        p.message("too-big", &"x".repeat(32 * 1024 + 1), &[]),
        "invalid_message",
    );
    let steer = data(p.message("steer", &"x".repeat(32 * 1024), &[]));
    let steer_id = uuid(steer["request_id"].clone());
    assert_eq!(steer["message_id"], steer["request_id"]);
    assert_eq!(steer["read_or_acted"], "unconfirmed");
    assert_eq!(steer["delivery"], "unsent");
    reject(p.message("steer", "changed", &[]), "delivery_key_conflict");
    let native = Uuid::new_v4();
    p.delivery(Delivery::Claim {
        id: steer_id,
        native,
    });
    p.delivery(Delivery::Ack {
        id: steer_id,
        native,
        accepted: false,
    });
    assert_eq!(
        data(p.message("steer", &"x".repeat(32 * 1024), &[]))["delivery"],
        "rejected"
    );

    let dialog = p.dialog(
        Answer::Confirm,
        jiff::Timestamp::now()
            .checked_add(std::time::Duration::from_secs(60))
            .unwrap(),
    );
    let detail = data(p.run("dialog", &[&dialog.to_string()]));
    assert_eq!(detail["detail"]["title"], "dialog-secret-canary");
    assert!(detail["detail"].get("id").is_none());
    let forbidden = p.f.root().join("detail.json");
    reject(
        p.f.cmd()
            .args([
                "run",
                "dialog",
                &p.id,
                &dialog.to_string(),
                "--output",
                forbidden.to_str().unwrap(),
            ])
            .output()
            .unwrap(),
        "private_dialog_stdout_only",
    );
    assert!(!forbidden.exists());
    reject(
        p.reply(dialog, "wrong-type", br#""answer-secret-canary""#),
        "invalid_dialog_answer",
    );
    reject(p.reply(Uuid::new_v4(), "foreign", b"true"), "dialog_closed");
    let answer = p.f.root().join("answer.json");
    std::fs::write(&answer, b"false").unwrap();
    std::fs::set_permissions(&answer, std::fs::Permissions::from_mode(0o644)).unwrap();
    let via_file = || {
        p.run(
            "reply",
            &[
                &dialog.to_string(),
                "--idempotency-key",
                "reply-key-canary",
                "--body-file",
                answer.to_str().unwrap(),
            ],
        )
    };
    reject(via_file(), "invalid_reply_file");
    std::fs::set_permissions(&answer, std::fs::Permissions::from_mode(0o600)).unwrap();
    let reply = data(via_file());
    reject(p.reply(dialog, "second", b"true"), "dialog_closed");
    assert_eq!(
        data(p.reply(dialog, "reply-key-canary", b"false"))["request_id"],
        reply["request_id"]
    );
    reject(
        p.reply(dialog, "reply-key-canary", b"false "),
        "delivery_key_conflict",
    );
    reject(p.run("dialog", &[&dialog.to_string()]), "dialog_closed");
    let reply_id = uuid(reply["request_id"].clone());
    p.delivery(Delivery::Claim {
        id: reply_id,
        native: Uuid::new_v4(),
    });
    p.delivery(Delivery::SentUnconfirmed { id: reply_id });
    let contested = p.dialog(
        Answer::Confirm,
        jiff::Timestamp::now()
            .checked_add(std::time::Duration::from_secs(60))
            .unwrap(),
    );
    let winner = std::thread::scope(|s| {
        let first = s.spawn(|| p.reply(contested, "race-a", b"true"));
        let second = p.reply(contested, "race-b", b"false");
        let first = first.join().unwrap();
        let (win, lose) = if first.status.success() {
            (first, second)
        } else {
            (second, first)
        };
        reject(lose, "dialog_closed");
        uuid(data(win)["request_id"].clone())
    });
    p.delivery(Delivery::Claim {
        id: winner,
        native: Uuid::new_v4(),
    });
    p.delivery(Delivery::SentUnconfirmed { id: winner });
    let ttl = std::time::Duration::from_secs(1);
    let expired = p.dialog(
        Answer::Confirm,
        jiff::Timestamp::now().checked_add(ttl).unwrap(),
    );
    std::thread::sleep(ttl);
    reject(p.reply(expired, "expired", b"true"), "dialog_closed");
    p.delivery(Delivery::ExpireDialog { id: expired });

    let follow = data(p.message("follow", "message-secret-canary", &["--follow-up"]));
    assert_eq!(follow["target"]["kind"], "follow_up");
    let follow_id = uuid(follow["request_id"].clone());
    p.delivery(Delivery::Claim {
        id: follow_id,
        native: Uuid::new_v4(),
    });
    p.control(AttemptControlFact::TransportLost);
    p.delivery(Delivery::Uncertain { id: follow_id });
    let read = data(p.run("receipt", &[&follow_id.to_string()]));
    assert_eq!(read["request_id"], follow["request_id"]);
    assert_eq!(read["delivery"], "uncertain");
    assert_eq!(
        data(p.message("follow", "message-secret-canary", &["--follow-up"])),
        read
    );
    reject(p.message("new", "fresh input", &[]), "delivery_unavailable");
    let events = std::fs::read_to_string(p.paths.events()).unwrap();
    let log = std::fs::read_to_string(p.f.root().join("logs/taskfleet.log.jsonl")).unwrap();
    assert!(log.contains("run message") && log.contains("run reply"));
    for private in [
        "message-secret-canary",
        "dialog-secret-canary",
        "native-id-canary",
        "answer-secret-canary",
        "reply-key-canary",
    ] {
        assert!(!events.contains(private));
        assert!(!log.contains(private));
    }
    let reply_sizes: Vec<_> = events
        .lines()
        .filter_map(|line| {
            let event: Value = serde_json::from_str(line).unwrap();
            let request = &event["data"]["fact"]["request"];
            (request["target"]["kind"] == "reply").then(|| request["bytes"].as_u64().unwrap())
        })
        .collect();
    assert_eq!(reply_sizes, [32768, 32768]);
}

#[test]
fn structured_wait_contract_preserves_ask_error_and_exit_grading() {
    let p = ReadyPi::new();
    let now = jiff::Timestamp::now();
    let deadline = now.checked_add(std::time::Duration::from_secs(60)).unwrap();
    let dialog = p.dialog(Answer::Text, deadline);
    let only_dialog = p.wait(false, 0);
    assert!(only_dialog.get("asked").is_none());
    // Worker-origin ask events on the fixture create path are still dormant.
    // Seed the existing read projection to test consumer coexistence without
    // bypassing the reducer's production authority gate for the fixture.
    let mut node = p.f.node(&p.id);
    node.open_ask = Some(Box::new(taskfleet_core::schema::OpenAsk {
        ask_id: 50,
        attempt: 0,
        question: "Proceed?".into(),
        options: vec![],
        default: "No".into(),
        idempotency_key: "synthetic-ask".into(),
        asked_at: now,
        expires_at: deadline,
        escalated_at: None,
        escalation_note: None,
    }));
    taskfleet_core::write_node(&p.paths, &node).unwrap();
    let show = data(p.run("show", &[]));
    let list = p.list();
    let wait = p.wait(false, 0);
    let terminal_wait = p.wait(true, 2);
    assert_eq!(show["attach"]["reason"], "structured-transport-no-display");
    assert!(show["attach"].get("command").is_none_or(Value::is_null));
    for scope in [&show, &list, &wait, &terminal_wait] {
        assert_eq!(scope["pending_dialog"]["id"], dialog.to_string());
        assert_eq!(scope["open_ask"]["ask_id"], 50);
        assert_eq!(scope["awaiting_input"], false);
        assert!(!scope.to_string().contains("dialog-secret-canary"));
    }
    let summary = |row: &Value| {
        json!({
            "status": row["status"], "transport": row["transport"], "ask_id": row["open_ask"]["ask_id"],
            "asked": row["asked"], "answer": row["pending_dialog"]["answer"], "landed": row["landed"],
            "transport_lost": row["transport_lost"], "reconnect_unverified": row["reconnect_unverified"],
            "attention_required": row["attention_required"], "turn_error": row["turn_error"],
            "turn_error_kind": row["turn_error_detail"]["kind"], "error": row["error"],
            "startup_blocked": row["startup_blocked"], "no_progress": row["no_progress"],
        })
    };
    node.open_ask = None;
    taskfleet_core::write_node(&p.paths, &node).unwrap();
    let reply = uuid(data(p.reply(dialog, "reply", br#""ok""#))["request_id"].clone());
    p.delivery(Delivery::Claim {
        id: reply,
        native: Uuid::new_v4(),
    });
    p.delivery(Delivery::SentUnconfirmed { id: reply });
    transition(
        &p.paths,
        &p.epoch,
        AttemptChange::Observed {
            observation: p.observation(3),
            activity: FixtureActivity::PiRateLimit,
        },
    );
    let errored = p.wait(false, 3);
    let error_terminal = p.wait(true, 2);
    assert_eq!(errored["turn_error_detail"]["kind"], "rate_limit");
    p.control(AttemptControlFact::ReconnectUnverified);
    assert_eq!(p.wait(false, 3)["reconnect_unverified"], true);
    p.control(AttemptControlFact::Reconnected);
    assert_eq!(p.wait(false, 3)["reconnect_unverified"], false);
    p.control(AttemptControlFact::TransportLost);
    let transport_loss = p.wait(false, 3);
    let transport_loss_terminal = p.wait(true, 2);
    p.event(
        "worker.exited",
        json!({"exit_code":0, "attempt":0, "structured_exit": StructuredExit {
            epoch: p.epoch.clone(), observation: p.observation(4),
        }}),
    );
    let clean = p.wait(false, 3);
    assert_eq!(clean["attention_required"], true);
    assert_eq!(clean["merged"], false);
    insta::assert_json_snapshot!(
        "structured_control_read_contract",
        json!({
            "show": summary(&show), "list": summary(&list), "wait": summary(&wait),
            "terminal_wait": summary(&terminal_wait), "final_turn_error": summary(&errored),
            "final_turn_error_terminal": summary(&error_terminal), "transport_lost": summary(&transport_loss),
            "transport_lost_terminal": summary(&transport_loss_terminal), "clean_unreported_exit": summary(&clean),
        })
    );
}

#[test]
fn structured_pi_discovery_rechecks_identity_without_a_resume_fallback() {
    let p = ReadyPi::new();
    let show = || data(p.run("show", &[]))["node_transcripts"][0].clone();
    let live = show();
    assert_eq!(live["session_id"], p.session.session_id);
    assert_eq!(live["attempt"], 0);
    assert_eq!(live["live"]["availability"], "available");
    assert_eq!(p.list()["node_transcripts"][0], live);
    assert_eq!(show(), live); // reconnect uses the same transcript identity
    let original_rel = "evidence/pi.original.jsonl";
    let original = p.paths.root.join(original_rel);
    common::create_private_dir_all(original.parent().unwrap());
    std::fs::rename(&p.session.resume_handle, &original).unwrap();
    let mut node = p.f.node(&p.id);
    // Archive writer activation is a release-step concern. Use the existing
    // archive projection to exercise its structured consumer contract here.
    node.evidence = Some(
        serde_json::from_value(json!({
            "attempt":0, "session_id":p.session.session_id,"original_cwd":p.checkout,
            "live_session_path":live["live"]["path"],"status":"complete",
            "transcript_path":original_rel,"resume_path":"evidence/rewritten.jsonl"
        }))
        .unwrap(),
    );
    taskfleet_core::write_node(&p.paths, &node).unwrap();
    let archive = show();
    assert_eq!(archive["original"]["availability"], "available");
    assert_eq!(archive["live"]["availability"], "missing");
    for key in ["session_id", "attempt", "node_id", "original_cwd"] {
        assert_eq!(live[key], archive[key]);
    }
    let foreign = p.f.root().join("foreign.jsonl");
    std::fs::rename(&original, &foreign).unwrap();
    assert_eq!(show()["original"]["availability"], "missing");
    std::os::unix::fs::symlink(&foreign, &original).unwrap();
    assert_eq!(show()["original"]["availability"], "unavailable");
    assert!(show()["original"]["path"].is_null());
    let evidence = node.evidence.as_mut().unwrap();
    evidence.transcript_path.clone_from(&evidence.resume_path);
    taskfleet_core::write_node(&p.paths, &node).unwrap();
    assert_eq!(show()["original"]["availability"], "not-recorded");
}

fn birth(pid: u32) -> ProcessBirth {
    let stat = std::fs::read_to_string(format!("/proc/{pid}/stat")).unwrap();
    let fields = stat.rsplit_once(") ").unwrap().1;
    ProcessBirth {
        pid,
        start_ticks: fields
            .split_ascii_whitespace()
            .nth(19)
            .unwrap()
            .parse()
            .unwrap(),
    }
}

#[test]
fn shim_requires_release_and_exact_registered_birth_in_a_published_tree() {
    for behavior in [
        "eof",
        "unregistered",
        "cancelled",
        "registered",
        "pi-pinned",
        "pi-incompatible",
        "codex-pinned",
        "codex-incompatible",
    ] {
        let mut f = Fixture::new();
        f.pi = behavior.starts_with("pi-");
        f.codex = behavior.starts_with("codex-");
        if f.pi {
            let version = if behavior == "pi-pinned" {
                "1.10.0"
            } else {
                "9.9.9"
            };
            exec_file(
                &f.executable,
                &format!(
                    r"#!/usr/bin/python3
import os, sys
args = sys.argv[1:]
if args == ['--version']:
    assert os.getcwd() == os.environ['HOME']
    print('{version}')
    sys.exit(0)
assert args[:3] == ['--mode', 'rpc', '--session']
assert args[4:] == ['--provider', 'fixture', '--model', 'model', '--no-approve',
    '--no-extensions', '--no-context-files', '--no-prompt-templates', '--no-skills',
    '--no-themes', '--agent-dir', os.path.join(os.environ['HOME'], 'pi-rpc-config')]
assert args[3] == os.path.join(os.environ['HOME'], 'pi-rpc-session.jsonl')
assert 'TASKFLEET_HOME' not in os.environ and 'TMUX' not in os.environ
open('.entered', 'w').close()
"
                ),
            );
        }
        if f.codex {
            let version = if behavior == "codex-pinned" {
                "0.156.1"
            } else {
                "9.9.9"
            };
            exec_file(
                &f.executable,
                &format!(
                    r"#!/usr/bin/python3
import os, sys
args = sys.argv[1:]
home = os.environ['CODEX_HOME']
assert home == os.environ['HOME'] and os.path.basename(home) == 'codex-fixture-home'
assert 'PRIVATE_LEAK_CANARY' not in os.environ and 'TASKFLEET_HOME' not in os.environ
if args == ['--version']:
    assert os.getcwd() == os.path.dirname(home)
    print('codex-cli {version}')
    sys.exit(0)
assert args == ['app-server', '--listen', 'stdio://']
assert os.getcwd() != home and os.getcwd() != os.path.dirname(home)
open('.entered', 'w').close()
"
                ),
            );
        }
        let id = f.publish();
        let paths = f.paths(&id);
        let node = f.node(&id);
        let checkout = node.worktree_path.unwrap();
        if f.codex {
            common::create_private_dir_all(&paths.root.join("codex-fixture-home"));
        }
        if f.pi {
            use sha2::{Digest, Sha256};
            let hash = Sha256::digest(format!("taskfleet-pi-session-v1\0{id}"));
            let session_id = Uuid::from_bytes(hash[..16].try_into().unwrap());
            let header =
                serde_json::json!({"type":"session", "version":3, "id":session_id,"cwd":checkout});
            common::write_private_file(
                &paths.root.join("pi-rpc-session.jsonl"),
                format!("{header}\n").as_bytes(),
            );
            common::create_private_dir_all(&paths.root.join("pi-rpc-config"));
        }
        let entry = PathBuf::from(checkout).join(".entered");
        let epoch = node.structured_attempt.unwrap().epoch;
        let unit = "fixture-held-exec.service".to_owned();
        let inv = Uuid::new_v4();
        transition(
            &paths,
            &epoch,
            AttemptChange::LaunchRequested { unit: unit.clone() },
        );
        transition(
            &paths,
            &epoch,
            AttemptChange::Claimed {
                unit,
                claim: AttemptClaim {
                    invocation_id: inv,
                    boot_id: Uuid::new_v4(),
                    uid: unsafe { libc::geteuid() },
                    owner: birth(std::process::id()),
                },
            },
        );
        let mut child = f
            .cmd()
            .args(["attempt", "held-exec", &id, &epoch.generation.to_string()])
            .env("PRIVATE_LEAK_CANARY", "synthetic-config")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        assert!(!entry.exists());
        if behavior != "unregistered" {
            transition(
                &paths,
                &epoch,
                AttemptChange::ChildRegistered {
                    observation: OwnerObservation {
                        invocation_id: inv,
                        seq: 1,
                    },
                    child: birth(child.id()),
                },
            );
        }
        if behavior == "cancelled" {
            checked(f.cmd().args(["attempt", "cancel", &id]).output().unwrap());
        }
        let mut input = child.stdin.take().unwrap();
        if behavior != "eof" {
            input.write_all(b"X").unwrap();
        }
        drop(input);
        let output = child.wait_with_output().unwrap();
        let eligible = matches!(behavior, "registered" | "pi-pinned" | "codex-pinned");
        assert_eq!(
            output.status.success(),
            eligible,
            "{behavior}: {:?}",
            String::from_utf8_lossy(&output.stderr)
        );
        assert_eq!(entry.exists(), eligible);
    }
}
