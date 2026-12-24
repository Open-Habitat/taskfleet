//! CLI eligibility and attempt-bound acknowledged delivery, without ambient Pi/tmux.
use std::io::{BufRead, BufReader, Write};
use std::os::unix::fs::PermissionsExt as _;
use std::os::unix::net::UnixListener;
use std::process::{Command, Output, Stdio};

use serde_json::{json, Value};
use taskfleet_core::{append_and_apply_event, ensure_root, new_run_id, NodeId, RunPaths};
use tempfile::TempDir;

const SESSION: &str = "12345678-1234-1234-1234-123456789abc";

struct Fixture {
    home: TempDir,
    paths: RunPaths,
    node: NodeId,
}

impl Fixture {
    fn new(owner: &str, harness: &str) -> Self {
        Self::new_with_resident(owner, harness, false)
    }

    fn new_resident(owner: &str, harness: &str) -> Self {
        Self::new_with_resident(owner, harness, true)
    }

    fn new_with_resident(owner: &str, harness: &str, resident: bool) -> Self {
        let home = TempDir::new().unwrap();
        ensure_root(home.path()).unwrap();
        let id = new_run_id();
        let paths = RunPaths::new(home.path().join("runs").join(&id), &id).unwrap();
        std::fs::create_dir_all(&paths.root).unwrap();
        let mut created_run = json!({
            "kind":"spinoff", "lifecycle":"autonomous", "title":"message fixture",
            "agent_owner":owner,
            "agent_selection": {
                "schema_version":1, "profile":"fixture", "selection_source":"cli",
                "interaction":"autonomous", "capability":"capable", "residency":"local",
                "selected":{"candidate_index":0,"harness":harness,"command":[harness],
                    "telemetry": if harness == "pi" { Some("worker-v1") } else { None }},
                "fallback":[]
            }
        });
        if resident {
            created_run["resident"] = json!({"name":"fixture-resident","idle_expiry_secs":3600});
        }
        append_and_apply_event(&paths, "run.created", None, None, created_run).unwrap();
        let node = NodeId::parse_str("n-0001").unwrap();
        let mut created = json!({
            "kind":"spinoff",
            "pi_session_id": if harness == "pi" { Some(SESSION) } else { None },
            "pi_session_cwd": if harness == "pi" { Some(home.path()) } else { None },
            "pi_session_path": if harness == "pi" {
                Some(format!(".creating/pi-sessions/{id}/pi-session-{SESSION}.jsonl"))
            } else { None },
            "attempt": if harness == "pi" { 2 } else { 0 }
        });
        if harness == "claude" {
            created["claude_session_id"] = json!(SESSION);
        }
        append_and_apply_event(&paths, "node.created", Some(&node), None, created).unwrap();
        std::fs::create_dir_all(home.path().join(".creating")).unwrap();
        if harness == "pi" {
            std::fs::write(
                home.path().join(format!(".creating/message-{id}.ts")),
                "fixture",
            )
            .unwrap();
        }
        Self { home, paths, node }
    }

    fn event(&self, kind: &str, data: Value) {
        append_and_apply_event(&self.paths, kind, Some(&self.node), None, data).unwrap();
    }

    fn node_created_event(&self, kind: &str, data: Value) {
        append_and_apply_event(&self.paths, kind, Some(&self.node), None, data).unwrap();
    }

    fn socket(&self, attempt: u32) -> std::path::PathBuf {
        self.home.path().join(format!(
            ".creating/message-{}-{attempt}.sock",
            self.paths.run_id
        ))
    }

    fn claude_inbox(&self, attempt: u32, socket: &std::path::Path) {
        self.node_created_event(
            "worker.claude_inbox",
            json!({"attempt":attempt,"session_id":SESSION,"socket":socket}),
        );
    }

    fn message(&self) -> Output {
        Command::new(env!("CARGO_BIN_EXE_taskfleet"))
            .env("HOME", self.home.path())
            .env("TASKFLEET_HOME", self.home.path())
            .args([
                "--output",
                "json",
                "run",
                "message",
                self.paths.run_id.as_str(),
                "private steering",
            ])
            .output()
            .unwrap()
    }

    fn message_with(&self, extra: &[&str], text: &str) -> Output {
        let mut args = vec![
            "--output".to_string(),
            "json".into(),
            "run".into(),
            "message".into(),
            self.paths.run_id.as_str().to_string(),
        ];
        args.extend(extra.iter().map(|s| (*s).to_string()));
        args.push(text.to_string());
        Command::new(env!("CARGO_BIN_EXE_taskfleet"))
            .env("HOME", self.home.path())
            .env("TASKFLEET_HOME", self.home.path())
            .args(args)
            .output()
            .unwrap()
    }

    fn message_body_with_key(&self, key: &str, path: &std::path::Path) -> Output {
        Command::new(env!("CARGO_BIN_EXE_taskfleet"))
            .env("HOME", self.home.path())
            .env("TASKFLEET_HOME", self.home.path())
            .args([
                "--output",
                "json",
                "run",
                "message",
                self.paths.run_id.as_str(),
                "--idempotency-key",
                key,
                "--body-file",
                path.to_str().unwrap(),
            ])
            .output()
            .unwrap()
    }

    fn refused(&self, code: &str, reason: &str) {
        let out = self.message();
        assert!(!out.status.success());
        assert_eq!(out.stdout, [] as [u8; 0]);
        let error: Value = serde_json::from_slice(&out.stderr).unwrap();
        assert_eq!(error["error"]["code"], code, "{error}");
        assert!(
            error["error"]["message"].as_str().unwrap().contains(reason),
            "{error}"
        );
        assert!(!std::fs::read_to_string(self.paths.events())
            .unwrap()
            .contains("worker.message.attempted"));
    }

    fn hook(&self, event: &str, socket: Option<&std::path::Path>, prompt: Option<&str>) -> Output {
        self.hook_with_accept(event, socket, prompt, true)
    }

    fn hook_with_accept(
        &self,
        event: &str,
        socket: Option<&std::path::Path>,
        prompt: Option<&str>,
        inbox_accept: bool,
    ) -> Output {
        let mut payload = json!({"session_id":SESSION,"hook_event_name":event});
        if let Some(prompt) = prompt {
            payload["prompt"] = json!(prompt);
        }
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_taskfleet"));
        cmd.env("HOME", self.home.path())
            .env("TASKFLEET_HOME", self.home.path())
            .env_remove("CLAUDE_CODE_MESSAGING_SOCKET")
            .args([
                "claude-hook",
                "--state-root",
                self.home.path().to_str().unwrap(),
                "--run-id",
                self.paths.run_id.as_str(),
                "--node-id",
                "n-0001",
                "--attempt",
                "0",
                "--session-id",
                SESSION,
            ]);
        if inbox_accept {
            cmd.arg("--inbox-accept");
        }
        cmd.stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        if let Some(socket) = socket {
            cmd.env("CLAUDE_CODE_MESSAGING_SOCKET", socket);
        }
        let mut child = cmd.spawn().unwrap();
        child
            .stdin
            .take()
            .unwrap()
            .write_all(&serde_json::to_vec(&payload).unwrap())
            .unwrap();
        child.wait_with_output().unwrap()
    }

    fn node(&self) -> Value {
        serde_json::from_slice(&std::fs::read(self.paths.node(&self.node)).unwrap()).unwrap()
    }
}

fn accepted_listener_from(listener: UnixListener) -> std::thread::JoinHandle<Value> {
    std::thread::spawn(move || {
        let (socket, _) = listener.accept().unwrap();
        socket
            .set_read_timeout(Some(std::time::Duration::from_secs(5)))
            .unwrap();
        let mut line = String::new();
        BufReader::new(&socket).read_line(&mut line).unwrap();
        serde_json::from_str(&line).unwrap()
    })
}

fn accepted_listener(path: std::path::PathBuf) -> std::thread::JoinHandle<Value> {
    accepted_listener_from(UnixListener::bind(path).unwrap())
}

#[test]
fn pending_and_running_workers_reach_matching_acknowledged_adapter() {
    for status in ["pending", "running"] {
        let f = Fixture::new("taskfleet", "pi");
        if status == "running" {
            f.event("node.status", json!({"status":status}));
        }
        let listener = UnixListener::bind(f.socket(2)).unwrap();
        // Bound the fixture too: a regression must fail, never hang on accept.
        listener.set_nonblocking(true).unwrap();
        let worker = std::thread::spawn(move || {
            let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
            let mut socket = loop {
                match listener.accept() {
                    Ok((socket, _)) => break socket,
                    Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                        assert!(
                            std::time::Instant::now() < deadline,
                            "adapter never contacted"
                        );
                        std::thread::sleep(std::time::Duration::from_millis(10));
                    }
                    Err(e) => panic!("accept: {e}"),
                }
            };
            socket
                .set_read_timeout(Some(std::time::Duration::from_secs(5)))
                .unwrap();
            let mut line = String::new();
            BufReader::new(&socket).read_line(&mut line).unwrap();
            let request: Value = serde_json::from_str(&line).unwrap();
            assert_eq!(request["session"], SESSION);
            assert_eq!(request["message"], "private steering");
            writeln!(
                socket,
                "{}",
                json!({"id":request["id"], "session":SESSION, "accepted":true})
            )
            .unwrap();
        });
        let out = f.message();
        worker.join().unwrap();
        assert!(
            out.status.success(),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
        let receipt: Value = serde_json::from_slice(&out.stdout).unwrap();
        assert_eq!(receipt["data"]["delivery"], "accepted");
        assert_eq!(receipt["data"]["read_or_acted"], "unconfirmed");
        assert!(receipt["data"].get("received_by_model").is_none());
        let events = std::fs::read_to_string(f.paths.events()).unwrap();
        assert!(events.contains("worker.message.attempted"));
        assert!(events.contains("worker.message.result"));
        assert!(!events.contains("private steering"));
    }
}

#[test]
fn claude_pending_and_running_workers_reach_recorded_inbox_socket() {
    for status in ["pending", "running"] {
        let f = Fixture::new("taskfleet", "claude");
        if status == "running" {
            f.event("node.status", json!({"status":status}));
        }
        let socket = f.home.path().join("inbox.sock");
        f.claude_inbox(0, &socket);
        let worker = accepted_listener(socket.clone());
        let out = f.message();
        let frame = worker.join().unwrap();
        assert!(
            out.status.success(),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
        let receipt: Value = serde_json::from_slice(&out.stdout).unwrap();
        assert_eq!(receipt["data"]["delivery"], "accepted");
        assert_eq!(receipt["data"]["read_or_acted"], "unconfirmed");
        assert_eq!(receipt["data"]["received_by_model"], false);
        let id = receipt["data"]["message_id"].as_str().unwrap();
        assert_eq!(frame["type"], "user");
        assert_eq!(frame["message"]["role"], "user");
        assert_eq!(frame["from"], "uds:taskfleet-parent");
        assert_eq!(frame["msg_id"], id);
        let content = frame["message"]["content"].as_str().unwrap();
        assert!(content.starts_with(&format!("[taskfleet-parent-message {id}]\n\n")));
        assert!(content.ends_with("private steering"));
        let events = std::fs::read_to_string(f.paths.events()).unwrap();
        assert!(events.contains("claude-inbox-v1"));
        assert!(events.contains("worker.message.result"));
        assert!(!events.contains("private steering"));
    }
}

#[test]
fn claude_repeat_with_same_key_does_not_deliver_twice_and_conflict_refuses() {
    let f = Fixture::new("taskfleet", "claude");
    let socket = f.home.path().join("inbox.sock");
    f.claude_inbox(0, &socket);
    let worker = accepted_listener(socket);
    let first = f.message_with(&["--idempotency-key", "handoff-1"], "private steering");
    let frame = worker.join().unwrap();
    assert!(
        first.status.success(),
        "{}",
        String::from_utf8_lossy(&first.stderr)
    );
    let first: Value = serde_json::from_slice(&first.stdout).unwrap();
    let id = first["data"]["message_id"].as_str().unwrap().to_string();
    assert_eq!(frame["msg_id"], id);

    // The listener is gone; a replay must return the recorded receipt without
    // attempting another socket connection.
    let second = f.message_with(&["--idempotency-key", "handoff-1"], "private steering");
    assert!(
        second.status.success(),
        "{}",
        String::from_utf8_lossy(&second.stderr)
    );
    let second: Value = serde_json::from_slice(&second.stdout).unwrap();
    assert_eq!(second["data"]["message_id"], id);
    assert_eq!(second["data"]["delivery"], "accepted");
    let events = std::fs::read_to_string(f.paths.events()).unwrap();
    assert_eq!(events.matches("worker.message.attempted").count(), 1);
    assert_eq!(events.matches("worker.message.result").count(), 1);

    let changed = f.message_with(&["--idempotency-key", "handoff-1"], "different text");
    assert!(!changed.status.success());
    let error: Value = serde_json::from_slice(&changed.stderr).unwrap();
    assert_eq!(error["error"]["code"], "idempotency_key_conflict");
    let events = std::fs::read_to_string(f.paths.events()).unwrap();
    assert_eq!(events.matches("worker.message.attempted").count(), 1);
}

#[test]
fn claude_repeat_after_unknown_result_refuses_without_sending() {
    use hmac::{Hmac, Mac};
    use sha2::Sha256;
    let f = Fixture::new("taskfleet", "claude");
    let socket = f.home.path().join("inbox.sock");
    let _listener = UnixListener::bind(&socket).unwrap();
    f.claude_inbox(0, &socket);
    let secret = [7u8; 32];
    let key_path = f.paths.root.join(".resident-message-key");
    std::fs::write(&key_path, secret).unwrap();
    std::fs::set_permissions(&key_path, std::fs::Permissions::from_mode(0o600)).unwrap();
    let id = "11111111-1111-4111-8111-111111111111";
    let delivered = format!("[taskfleet-parent-message {id}]\n\nprivate steering");
    let mut mac = Hmac::<Sha256>::new_from_slice(&secret).unwrap();
    mac.update(id.as_bytes());
    mac.update(&[0]);
    mac.update(delivered.as_bytes());
    let tag = format!("{:x}", mac.finalize().into_bytes());
    append_and_apply_event(
        &f.paths,
        "worker.message.attempted",
        Some(&f.node),
        Some("claude-message:unknown-key"),
        json!({
            "message_id": id,
            "sender": "fixture",
            "sender_uid": unsafe { libc::geteuid() },
            "adapter": "claude-inbox-v1",
            "bytes": 16,
            "attempt": 0,
            "body_tag": tag,
        }),
    )
    .unwrap();
    let out = f.message_with(&["--idempotency-key", "unknown-key"], "private steering");
    assert!(!out.status.success());
    let error: Value = serde_json::from_slice(&out.stderr).unwrap();
    assert_eq!(error["error"]["code"], "message_outcome_unknown", "{error}");
    assert_eq!(error["error"]["details"]["message_id"], id);
    assert_eq!(error["error"]["details"]["delivery"], "unknown");
    let events = std::fs::read_to_string(f.paths.events()).unwrap();
    assert_eq!(events.matches("worker.message.attempted").count(), 1);
    assert!(!events.contains("worker.message.result"));
    // A model receipt resolves the same key as delivered, still without sending.
    f.event(
        "worker.message.receipt",
        json!({"message_id": id, "attempt_seq": 2, "attempt": 0, "received_by_model": true, "source": "fixture"}),
    );
    let replay = f.message_with(&["--idempotency-key", "unknown-key"], "private steering");
    assert!(
        replay.status.success(),
        "{}",
        String::from_utf8_lossy(&replay.stderr)
    );
    let replay: Value = serde_json::from_slice(&replay.stdout).unwrap();
    assert_eq!(replay["data"]["message_id"], id);
    assert_eq!(replay["data"]["delivery"], "accepted");
    let events = std::fs::read_to_string(f.paths.events()).unwrap();
    assert_eq!(events.matches("worker.message.attempted").count(), 1);
    assert!(!events.contains("worker.message.result"));
}

#[test]
fn terminal_and_exited_workers_are_refused_before_delivery() {
    for status in ["done", "failed", "cancelled"] {
        let f = Fixture::new("taskfleet", "pi");
        f.event("run.status", json!({"status":status}));
        f.refused("worker_not_active", "terminal");
        let f = Fixture::new("taskfleet", "pi");
        f.event("node.status", json!({"status":status}));
        f.refused("worker_not_active", "terminal");
    }
    let f = Fixture::new("taskfleet", "pi");
    f.event("worker.exited", json!({"exit_code":0}));
    f.refused("worker_not_active", "recorded worker exit");
}

#[test]
fn caller_owned_workers_remain_unsupported() {
    for harness in ["pi", "claude"] {
        Fixture::new("caller", harness).refused("message_unsupported", "Pi and Claude");
    }
}

#[test]
fn claude_worker_without_usable_inbox_is_refused_with_a_reason() {
    let f = Fixture::new("taskfleet", "claude");
    f.refused("message_undeliverable", "no usable recorded inbox socket");
    // A recorded path that is not a live socket is refused too.
    let not_socket = f.home.path().join("not-a-socket");
    std::fs::write(&not_socket, "").unwrap();
    f.claude_inbox(0, &not_socket);
    f.refused("message_undeliverable", "no usable recorded inbox socket");
}

#[test]
fn missing_and_wrong_attempt_sockets_are_undeliverable_not_unsupported() {
    let f = Fixture::new("taskfleet", "pi");
    f.refused(
        "message_undeliverable",
        "current-attempt Pi adapter is unavailable",
    );
    let _old_attempt = UnixListener::bind(f.socket(1)).unwrap();
    f.refused("message_undeliverable", "no message sent");
}

#[test]
fn older_worker_without_bundled_extension_is_unsupported() {
    let f = Fixture::new("taskfleet", "pi");
    std::fs::remove_file(
        f.home
            .path()
            .join(format!(".creating/message-{}.ts", f.paths.run_id)),
    )
    .unwrap();
    let _socket = UnixListener::bind(f.socket(2)).unwrap();
    f.refused("message_unsupported", "no bundled Pi message adapter");
}

#[test]
fn claude_hook_records_inbox_and_authorized_steering_receipt_without_clearing_permission() {
    let f = Fixture::new("taskfleet", "claude");
    let socket = f.home.path().join("inbox.sock");
    let listener = UnixListener::bind(&socket).unwrap();
    let hook = f.hook("SessionStart", Some(&socket), None);
    assert!(
        hook.status.success(),
        "{}",
        String::from_utf8_lossy(&hook.stderr)
    );
    assert_eq!(hook.stdout, [] as [u8; 0]);
    assert_eq!(
        f.node()["claude_inbox"],
        json!({"attempt":0,"session_id":SESSION,"socket":socket})
    );

    // A pending permission request is durable awaiting_input.
    f.event(
        "node.awaiting_input",
        json!({"discussion_items": [{
            "topic": "Claude reported a permission prompt; inspect the worker before deciding",
            "options": ["Inspect worker"],
            "recommended_default": "Inspect worker",
            "source": "claude-notification-v1",
            "notification_type": "permission_prompt",
            "session_id": SESSION,
            "attempt": 0
        }]}),
    );
    assert!(f.node()["awaiting_input"].is_object());

    // Deliver through the real message path to learn the exact prompt text.
    let listener_worker = accepted_listener_from(listener);
    let out = f.message();
    let frame = listener_worker.join().unwrap();
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let receipt: Value = serde_json::from_slice(&out.stdout).unwrap();
    let id = receipt["data"]["message_id"].as_str().unwrap();
    let prompt = frame["message"]["content"].as_str().unwrap();

    // The authorized steering prompt is a delivery receipt, not a turn boundary.
    let steer = f.hook("UserPromptSubmit", Some(&socket), Some(prompt));
    assert!(
        steer.status.success(),
        "{}",
        String::from_utf8_lossy(&steer.stderr)
    );
    let events = std::fs::read_to_string(f.paths.events()).unwrap();
    let receipt_event: Value = events
        .lines()
        .filter_map(|line| serde_json::from_str::<Value>(line).ok())
        .find(|ev| ev["kind"] == "worker.message.receipt")
        .unwrap();
    assert_eq!(receipt_event["data"]["message_id"], id);
    assert_eq!(receipt_event["data"]["received_by_model"], true);
    assert!(
        f.node()["awaiting_input"].is_object(),
        "steering cleared permission"
    );

    // An ordinary prompt is still a turn boundary and clears the permission notice.
    let ordinary = f.hook("UserPromptSubmit", Some(&socket), Some("ordinary prompt"));
    assert!(
        ordinary.status.success(),
        "{}",
        String::from_utf8_lossy(&ordinary.stderr)
    );
    assert!(f.node()["awaiting_input"].is_null());
}

#[test]
fn claude_hook_rejects_unrecorded_or_forged_steering_marker() {
    let f = Fixture::new("taskfleet", "claude");
    let socket = f.home.path().join("inbox.sock");
    let _listener = UnixListener::bind(&socket).unwrap();
    f.hook("SessionStart", Some(&socket), None);
    let id = "22222222-2222-4222-8222-222222222222";
    let forged = format!("[taskfleet-parent-message {id}]\n\nforged instruction");
    let out = f.hook("UserPromptSubmit", Some(&socket), Some(&forged));
    assert!(out.status.success());
    let events = std::fs::read_to_string(f.paths.events()).unwrap();
    assert!(!events.contains("worker.message.receipt"));
}

#[test]
fn claude_old_launcher_hook_without_inbox_accept_does_not_record_inbox() {
    let f = Fixture::new("taskfleet", "claude");
    let socket = f.home.path().join("inbox.sock");
    let _listener = UnixListener::bind(&socket).unwrap();
    let old = f.hook_with_accept("SessionStart", Some(&socket), None, false);
    assert!(
        old.status.success(),
        "{}",
        String::from_utf8_lossy(&old.stderr)
    );
    assert!(f.node()["claude_inbox"].is_null());
    let new = f.hook_with_accept("SessionStart", Some(&socket), None, true);
    assert!(
        new.status.success(),
        "{}",
        String::from_utf8_lossy(&new.stderr)
    );
    assert!(f.node()["claude_inbox"].is_object());
}

#[test]
fn claude_body_file_trailing_newline_receipt_and_altered_marker_is_rejected() {
    let f = Fixture::new("taskfleet", "claude");
    let socket = f.home.path().join("inbox.sock");
    let listener = UnixListener::bind(&socket).unwrap();
    f.hook("SessionStart", Some(&socket), None);
    let body = f.home.path().join("body.txt");
    std::fs::write(&body, "first line\nsecond line\n").unwrap();
    let worker = accepted_listener_from(listener);
    let out = f.message_body_with_key("body-1", &body);
    let frame = worker.join().unwrap();
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let receipt: Value = serde_json::from_slice(&out.stdout).unwrap();
    let id = receipt["data"]["message_id"].as_str().unwrap();
    let prompt = frame["message"]["content"].as_str().unwrap();
    assert!(prompt.ends_with("first line\nsecond line\n"));
    // A prompt with the recorded id but altered text is not authorized.
    let altered = prompt.replace("second line", "changed line");
    let forged = f.hook("UserPromptSubmit", Some(&socket), Some(&altered));
    assert!(forged.status.success());
    let events = std::fs::read_to_string(f.paths.events()).unwrap();
    assert!(!events.contains("worker.message.receipt"));
    // Trailing whitespace normalization still matches a trimmed delivery.
    let trimmed = prompt.trim_end();
    let ok = f.hook("UserPromptSubmit", Some(&socket), Some(trimmed));
    assert!(
        ok.status.success(),
        "{}",
        String::from_utf8_lossy(&ok.stderr)
    );
    let events = std::fs::read_to_string(f.paths.events()).unwrap();
    let receipt_event: Value = events
        .lines()
        .filter_map(|line| serde_json::from_str::<Value>(line).ok())
        .find(|ev| ev["kind"] == "worker.message.receipt")
        .unwrap();
    assert_eq!(receipt_event["data"]["message_id"], id);
}

#[test]
fn claude_resident_keyed_live_message_is_not_replayed_as_a_new_round() {
    let f = Fixture::new_resident("taskfleet", "claude");
    let socket = f.home.path().join("inbox.sock");
    f.claude_inbox(0, &socket);
    let worker = accepted_listener(socket);
    let first = f.message_with(&["--idempotency-key", "handoff-1"], "private steering");
    let _frame = worker.join().unwrap();
    assert!(
        first.status.success(),
        "{}",
        String::from_utf8_lossy(&first.stderr)
    );
    let first: Value = serde_json::from_slice(&first.stdout).unwrap();
    let id = first["data"]["message_id"].as_str().unwrap().to_string();
    f.event(
        "node.round_reported",
        json!({"attempt": 0, "summary": "round one done"}),
    );
    let repeat = f.message_with(&["--idempotency-key", "handoff-1"], "private steering");
    assert!(!repeat.status.success());
    let error: Value = serde_json::from_slice(&repeat.stderr).unwrap();
    assert_eq!(error["error"]["code"], "message_not_received", "{error}");
    assert_eq!(error["error"]["details"]["message_id"], id);
    assert_eq!(error["error"]["details"]["received_by_model"], false);
    let events = std::fs::read_to_string(f.paths.events()).unwrap();
    assert_eq!(events.matches("worker.message.attempted").count(), 1);
    assert!(!events.contains("node.resumed"));

    // Once the model receipt exists, the between-rounds repeat returns it.
    f.event(
        "worker.message.receipt",
        json!({"message_id": id, "attempt_seq": 2, "attempt": 0, "received_by_model": true, "source": "fixture"}),
    );
    let repeat = f.message_with(&["--idempotency-key", "handoff-1"], "private steering");
    assert!(
        repeat.status.success(),
        "{}",
        String::from_utf8_lossy(&repeat.stderr)
    );
    let repeat: Value = serde_json::from_slice(&repeat.stdout).unwrap();
    assert_eq!(repeat["data"]["message_id"], id);
    assert_eq!(repeat["data"]["delivery"], "accepted");
    assert_eq!(repeat["data"]["received_by_model"], true);
    let conflict = f.message_with(&["--idempotency-key", "handoff-1"], "different text");
    assert!(!conflict.status.success());
    let error: Value = serde_json::from_slice(&conflict.stderr).unwrap();
    assert_eq!(error["error"]["code"], "idempotency_key_conflict");

    // A new round attempt does not claim delivery to the new session.
    f.event(
        "node.resumed",
        json!({"attempt": 1, "message_id": "round-two", "claude_session_id": SESSION}),
    );
    let changed = f.message_with(&["--idempotency-key", "handoff-1"], "private steering");
    assert!(!changed.status.success());
    let error: Value = serde_json::from_slice(&changed.stderr).unwrap();
    assert_eq!(error["error"]["code"], "message_attempt_changed", "{error}");
    assert_eq!(error["error"]["details"]["delivery"], "accepted");
    assert_eq!(error["error"]["details"]["received_by_model"], true);
    let events = std::fs::read_to_string(f.paths.events()).unwrap();
    assert_eq!(events.matches("worker.message.attempted").count(), 1);
}
