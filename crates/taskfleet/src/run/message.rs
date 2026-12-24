//! Worker steering through the terminal Pi extension or the structured outbox.
//! Neither a live PID, a pipe write, nor tmux send-keys proves receipt. The
//! audit records intent and outcome, not text, and acceptance is not a read receipt.

use std::io::{BufRead, BufReader, Read, Write};
use std::os::unix::net::UnixStream;
use std::path::Path;
use std::time::Duration;

use serde::Serialize;
use serde_json::{json, Value};
use taskfleet_core::{
    append_and_apply_unlocked, read_all_events, read_manifest_opt, read_node_opt, AgentOwner,
    NodeId, RunLock, Status,
};

use crate::error::CliError;
use crate::output::{self, OutputFormat, OutputSpec};
use crate::run::{from_core, parse_node_id};

const MAX_MESSAGE: usize = 32 * 1024;
/// Adapter label of a Taskfleet steering message injected into a Claude inbox.
pub(crate) const CLAUDE_INBOX_ADAPTER: &str = "claude-inbox-v1";
/// First line prefix of a Claude steering message. The worker context names
/// this exact header so a worker can tell the parent's message apart.
const PARENT_MESSAGE_HEADER_PREFIX: &str = "[taskfleet-parent-message ";
const CLAUDE_INBOX_FROM: &str = "uds:taskfleet-parent";

/// The exact prompt text handed to a Claude worker, with the message id that a
/// `UserPromptSubmit` hook can correlate with Taskfleet's attempted event.
pub(crate) fn claude_delivery_text(id: &str, text: &str) -> String {
    format!("{PARENT_MESSAGE_HEADER_PREFIX}{id}]\n\n{text}")
}

/// Keyed tag of a delivered Claude prompt. Trailing whitespace is normalized
/// so a client that trims a body-file newline still matches the recorded tag.
pub(crate) fn claude_body_tag(
    paths: &taskfleet_core::RunPaths,
    id: &str,
    delivered: &str,
    create: bool,
) -> Result<String, CliError> {
    super::message_journal::body_tag(paths, id, delivered.trim_end(), create)
}

/// Parse a steering message id from a prompt's first header line. This is only
/// a candidate: the hook authorizes it against the recorded attempted event.
pub(crate) fn steering_message_id(prompt: &str) -> Option<&str> {
    let rest = prompt.strip_prefix(PARENT_MESSAGE_HEADER_PREFIX)?;
    let (id, _) = rest.split_once("]\n\n")?;
    let uuid = id.len() == 36
        && id.bytes().enumerate().all(|(i, b)| {
            if matches!(i, 8 | 13 | 18 | 23) {
                b == b'-'
            } else {
                b.is_ascii_digit() || (b'a'..=b'f').contains(&b)
            }
        });
    uuid.then_some(id)
}

/// A recorded Claude inbox path is usable only while it is an owned socket.
pub(crate) fn usable_claude_socket(path: &Path) -> bool {
    use std::os::unix::fs::{FileTypeExt as _, MetadataExt as _};
    if !path.is_absolute() {
        return false;
    }
    std::fs::symlink_metadata(path)
        .is_ok_and(|meta| meta.file_type().is_socket() && meta.uid() == unsafe { libc::geteuid() })
}

fn validate_claude_key(key: &str) -> Result<String, CliError> {
    if key.trim().is_empty() || key.len() > 256 || key.chars().any(char::is_control) {
        return Err(CliError::user(
            "invalid_idempotency_key",
            "--idempotency-key must be nonblank, at most 256 bytes, and contain no control characters",
        ));
    }
    Ok(format!("claude-message:{key}"))
}

#[derive(Serialize)]
struct Receipt<'a> {
    run_id: &'a str,
    node: &'a str,
    message_id: &'a str,
    delivery: &'static str,
    read_or_acted: &'static str,
    attempt_seq: u64,
    /// Resident resume details (ADR 0003); absent for adapter delivery.
    #[serde(skip_serializing_if = "Option::is_none")]
    resumed: Option<&'a crate::run::resume::Resumed>,
    /// Whether a model receipt was recorded; absent for Pi/resumed receipts.
    #[serde(skip_serializing_if = "Option::is_none")]
    received_by_model: Option<bool>,
}

fn check_text(text: &str) -> Result<(), CliError> {
    if text.trim().is_empty() || text.len() > MAX_MESSAGE || text.contains('\0') {
        return Err(CliError::user(
            "invalid_message",
            "message must be nonblank UTF-8, at most 32768 bytes, without NUL",
        ));
    }
    Ok(())
}

/// Strict request/response boundary, injectable without a real harness in tests.
fn exchange(
    stream: &mut UnixStream,
    id: &str,
    session: &str,
    text: &str,
) -> Result<bool, CliError> {
    stream
        .set_read_timeout(Some(Duration::from_secs(3)))
        .map_err(io)?;
    stream
        .set_write_timeout(Some(Duration::from_secs(3)))
        .map_err(io)?;
    let request = json!({"id":id,"session":session,"message":text});
    serde_json::to_writer(&mut *stream, &request)
        .map_err(|e| CliError::system("message_protocol", e.to_string()))?;
    stream.write_all(b"\n").map_err(io)?;
    let mut reply = Vec::new();
    let reader = BufReader::new(stream);
    reader
        .take(4096)
        .read_until(b'\n', &mut reply)
        .map_err(io)?;
    if reply.last() != Some(&b'\n') {
        return Err(CliError::system(
            "message_ack_unknown",
            "adapter did not return a complete acknowledgement; delivery may have happened",
        ));
    }
    let value: Value = serde_json::from_slice(&reply).map_err(|_| {
        CliError::system(
            "message_ack_unknown",
            "invalid adapter acknowledgement; delivery may have happened",
        )
    })?;
    if value.get("id").and_then(Value::as_str) != Some(id)
        || value.get("session").and_then(Value::as_str) != Some(session)
    {
        return Err(CliError::system(
            "message_ack_unknown",
            "adapter identity mismatch; delivery may have happened",
        ));
    }
    value
        .get("accepted")
        .and_then(Value::as_bool)
        .ok_or_else(|| {
            CliError::system(
                "message_ack_unknown",
                "adapter acknowledgement lacks accepted flag; delivery may have happened",
            )
        })
}

fn io(error: std::io::Error) -> CliError {
    CliError::system(
        "message_ack_unknown",
        format!("adapter communication failed; delivery may have happened: {error}"),
    )
}

pub(super) struct Args<'a> {
    pub run_id: &'a str,
    pub node: &'a str,
    pub text: Option<&'a str>,
    pub body_file: Option<&'a Path>,
    pub wait_exit: Duration,
    pub idempotency_key: Option<&'a str>,
    pub round_model: Option<&'a str>,
    pub follow_up: bool,
    pub target: Option<&'a str>,
    pub origin: Option<&'a str>,
    pub spec: &'a OutputSpec,
    pub warnings: &'a [String],
}

pub(super) fn run(args: Args<'_>) -> Result<(), CliError> {
    let Args {
        run_id,
        node,
        text,
        body_file,
        wait_exit,
        idempotency_key,
        round_model,
        follow_up,
        target,
        origin,
        spec,
        warnings,
    } = args;
    if target.is_some() || origin.is_some() {
        #[cfg(target_os = "linux")]
        if let (Some(target), Some(key), Some(file), None, false, "n-0001") =
            (target, idempotency_key, body_file, text, follow_up, node)
        {
            let chat = super::structured_owner::conversation::require_person(origin);
            chat?;
            return super::structured_owner::conversation::prompt(
                run_id, target, key, file, spec, warnings,
            );
        }
        return Err(CliError::user("invalid_conversation_message", "conversation messages require a full run ID, --target, --origin person, --idempotency-key and private --body-file; follow-up is not supported"));
    }
    let node_id = parse_node_id(node)?;
    let root = crate::home::root_dir()?;
    let paths = crate::run::resident::resolve_run_ref(&root, run_id)?;
    let Some(manifest) = read_manifest_opt(&paths).map_err(from_core)? else {
        return Err(CliError::user(
            "run_not_found",
            format!("run {} not found", paths.run_id),
        ));
    };
    if manifest.successor_run_id.is_some() {
        return Err(CliError::user(
            "successor_exists",
            format!(
                "run {} has a successor; continue or message that successor instead of reviving the old worker",
                paths.run_id
            ),
        ));
    }
    let round_model = round_model
        .map(super::resume::RoundModel::parse)
        .transpose()?;
    if round_model.is_some() {
        if manifest.resident.is_none() || !manifest.transport.is_terminal() {
            return Err(CliError::user(
                "round_model_unsupported",
                "--round-model is only supported when starting a new round of a named resident using Pi's terminal transport (no message sent)",
            ));
        }
        let harness = super::resume::recorded_selection(&manifest)
            .selected
            .harness;
        if harness != "pi" {
            return Err(CliError::user(
                "round_model_unsupported",
                format!("--round-model requires Pi; changing models while resuming a {harness} session is not supported (no message sent)"),
            ));
        }
    }
    if manifest.conversation.is_some() {
        return Err(CliError::user("conversation_target_required", "conversation messages require --target from run show, --origin person and a private --body-file"));
    }
    let text = match (text, body_file) {
        (Some(text), None) => text.to_owned(),
        (None, Some(path)) => {
            let file = std::fs::File::open(path).map_err(|e| {
                CliError::user(
                    "invalid_message_file",
                    format!("open {}: {e}", path.display()),
                )
            })?;
            let mut bytes = Vec::new();
            file.take((MAX_MESSAGE + 1) as u64)
                .read_to_end(&mut bytes)
                .map_err(|e| {
                    CliError::user(
                        "invalid_message_file",
                        format!("read {}: {e}", path.display()),
                    )
                })?;
            String::from_utf8(bytes).map_err(|e| {
                CliError::user(
                    "invalid_message_file",
                    format!("{} is not UTF-8: {e}", path.display()),
                )
            })?
        }
        _ => {
            return Err(CliError::user(
                "invalid_message",
                "provide text or --body-file",
            ))
        }
    };
    check_text(&text)?;
    #[cfg(target_os = "linux")]
    if !manifest.transport.is_terminal() {
        return super::structured_owner::parent::message(
            &paths,
            &node_id,
            idempotency_key,
            follow_up,
            &text,
            wait_exit,
            spec,
            warnings,
        );
    }
    crate::run::require_terminal_transport(&manifest)?;
    let manifest_harness = manifest
        .agent_selection
        .as_ref()
        .map(|a| a.selected.harness.as_str());
    if follow_up
        || (idempotency_key.is_some()
            && manifest.resident.is_none()
            && manifest_harness != Some("claude"))
    {
        return Err(CliError::user(
            "structured_controls_unsupported",
            "--follow-up requires structured transport; --idempotency-key requires structured transport, a live Claude worker, or a new resident round",
        ));
    }
    // A resident between rounds (ADR 0003) is resumed from its native session;
    // a mid-round Pi resident keeps the acknowledged adapter path below, and a
    // mid-round Claude resident now takes the live inbox path too.
    if manifest.resident.is_some() {
        let node_data = read_node_opt(&paths, &node_id)
            .map_err(from_core)?
            .ok_or_else(|| CliError::user("node_not_found", format!("node {node} not found")))?;
        let between_rounds = node_data.worker_exit.is_some()
            || node_data
                .resident
                .as_deref()
                .and_then(taskfleet_core::ResidentState::open_round)
                .is_some_and(|r| r.attempt == node_data.retry_attempts);
        let pi = manifest_harness == Some("pi");
        if !pi {
            if let Some(key) = idempotency_key {
                let namespaced = validate_claude_key(key)?;
                if let Some(prior) = claude_replay_shared(
                    &paths,
                    &node_id,
                    node_data.retry_attempts,
                    &namespaced,
                    &text,
                )? {
                    if between_rounds && !prior.received {
                        return Err(CliError::user(
                            "message_not_received",
                            "the worker reported its round before the model received this message; use a new key to start the next round (no message sent on this call)",
                        )
                        .with_details(json!({
                            "message_id": prior.id,
                            "attempt_seq": prior.seq,
                            "delivery": "accepted",
                            "received_by_model": false,
                        })));
                    }
                    return emit_replayed(
                        &paths,
                        node,
                        &prior.id,
                        prior.seq,
                        Some(prior.received),
                        spec,
                        warnings,
                    );
                }
            }
        }
        let resident_replay = if pi {
            idempotency_key.is_some()
        } else if let Some(key) = idempotency_key {
            has_resident_resume_intent(&paths, &node_id, key)?
        } else {
            false
        };
        if round_model.is_some()
            || resident_replay
            || between_rounds
            || node_data.status.is_terminal()
            || manifest.status.is_terminal()
        {
            let (id, seq, resumed) = super::resume::resume(
                &root,
                &paths,
                &node_id,
                &text,
                wait_exit,
                idempotency_key,
                round_model,
            )?;
            let payload = Receipt {
                run_id: paths.run_id.as_str(),
                node,
                message_id: &id,
                delivery: "resumed",
                read_or_acted: "unconfirmed",
                attempt_seq: seq,
                resumed: Some(&resumed),
                received_by_model: None,
            };
            return match spec.format {
                OutputFormat::Text => {
                    println!(
                        "message {id}: resumed round {} as attempt {} (read/acted unconfirmed)",
                        resumed.round, resumed.attempt
                    );
                    output::emit_text_warnings(warnings);
                    Ok(())
                }
                _ => output::emit_envelope(&payload, spec, warnings),
            };
        }
    }
    let prepared = {
        let guard = RunLock::acquire_existing(&paths.lock()).map_err(from_core)?;
        let witness = guard.witness();
        taskfleet_core::replay_unapplied_unlocked(&witness, &paths).map_err(from_core)?;
        let manifest = read_manifest_opt(&paths)
            .map_err(from_core)?
            .ok_or_else(|| CliError::user("run_not_found", "run disappeared"))?;
        let node_data = read_node_opt(&paths, &node_id)
            .map_err(from_core)?
            .ok_or_else(|| CliError::user("node_not_found", format!("node {node} not found")))?;
        let harness = manifest
            .agent_selection
            .as_ref()
            .map(|a| a.selected.harness.as_str());
        if manifest.agent_owner != AgentOwner::Taskfleet
            || !matches!(harness, Some("pi" | "claude"))
        {
            return Err(CliError::user(
                "message_unsupported",
                "only Taskfleet-launched Pi and Claude workers support live delivery",
            ));
        }
        if manifest.status.is_terminal() || node_data.status.is_terminal() {
            return Err(CliError::user(
                "worker_not_active",
                format!("node {node} belongs to a terminal run or is terminal"),
            ));
        }
        if node_data.worker_exit.is_some() {
            return Err(CliError::user(
                "worker_not_active",
                format!("node {node} has a recorded worker exit"),
            ));
        }
        // Native workers start Pending, with their session already recorded.
        // Running is not a liveness signal: the attempt-specific channel below
        // must accept delivery for either eligible lifecycle state.
        if !matches!(node_data.status, Status::Pending | Status::Running) {
            return Err(CliError::user(
                "worker_not_active",
                format!("node {node} is neither pending nor running"),
            ));
        }
        if manifest.resident.is_some()
            && (node_data.worker_exit.is_some()
                || node_data
                    .resident
                    .as_deref()
                    .and_then(taskfleet_core::ResidentState::open_round)
                    .is_some_and(|r| r.attempt == node_data.retry_attempts))
        {
            return Err(CliError::user(
                "worker_between_rounds",
                "resident worker reported its round or exited; repeat `run message` to resume the next round (no message sent)",
            ));
        }
        if harness == Some("pi") {
            let evidence = node_data.evidence.as_ref().ok_or_else(|| {
                CliError::user(
                    "message_unsupported",
                    "worker has no native Pi session identity",
                )
            })?;
            let socket = taskfleet_core::staging_dir(&root).join(format!(
                "message-{}-{}.sock",
                paths.run_id, evidence.attempt
            ));
            let extension =
                taskfleet_core::staging_dir(&root).join(format!("message-{}.ts", paths.run_id));
            if !extension.is_file() {
                return Err(CliError::user(
                    "message_unsupported",
                    "this worker has no bundled Pi message adapter (older runs are unsupported)",
                ));
            }
            if !socket.exists() {
                return Err(CliError::user(
                    "message_undeliverable",
                    "current-attempt Pi adapter is unavailable; it may still be starting or already shut down (no message sent)",
                ));
            }
            let id = uuid::Uuid::new_v4().to_string();
            let seq = append_and_apply_unlocked(&witness, &paths, "worker.message.attempted", Some(&node_id), Some(&id), json!({"message_id":id,"sender":whoami(),"sender_uid":unsafe { libc::geteuid() },"adapter":"pi-extension-v1","bytes":text.len(),"attempt":evidence.attempt})).map_err(from_core)?;
            Prepared {
                kind: PreparedKind::Pi,
                id,
                seq,
                socket,
                session: evidence.session_id.clone(),
                body: text.clone(),
                replayed: false,
                received_by_model: None,
            }
        } else {
            let attempt = node_data.retry_attempts;
            let session = node_data.claude_session_id.clone().ok_or_else(|| {
                CliError::user(
                    "message_unsupported",
                    "Claude worker has no recorded session identity",
                )
            })?;
            let namespaced_key = idempotency_key.map(validate_claude_key).transpose()?;
            let events = read_all_events(&paths.events()).map_err(from_core)?;
            if let Some(key) = namespaced_key.as_deref() {
                if let Some(prior) = claude_replay(&paths, &events, &node_id, attempt, key, &text)?
                {
                    Prepared {
                        kind: PreparedKind::Claude,
                        id: prior.id,
                        seq: prior.seq,
                        socket: std::path::PathBuf::new(),
                        session,
                        body: String::new(),
                        replayed: true,
                        received_by_model: Some(prior.received),
                    }
                } else {
                    let socket = claude_inbox_socket(&node_data, attempt, &session)?;
                    let id = uuid::Uuid::new_v4().to_string();
                    let delivered = claude_delivery_text(&id, &text);
                    let body_tag = claude_body_tag(&paths, &id, &delivered, true)?;
                    let seq = append_and_apply_unlocked(
                        &witness,
                        &paths,
                        "worker.message.attempted",
                        Some(&node_id),
                        Some(key),
                        json!({
                            "message_id": id,
                            "sender": whoami(),
                            "sender_uid": unsafe { libc::geteuid() },
                            "adapter": CLAUDE_INBOX_ADAPTER,
                            "bytes": text.len(),
                            "attempt": attempt,
                            "body_tag": body_tag,
                        }),
                    )
                    .map_err(from_core)?;
                    Prepared {
                        kind: PreparedKind::Claude,
                        id,
                        seq,
                        socket,
                        session,
                        body: delivered,
                        replayed: false,
                        received_by_model: Some(false),
                    }
                }
            } else {
                let socket = claude_inbox_socket(&node_data, attempt, &session)?;
                let id = uuid::Uuid::new_v4().to_string();
                let delivered = claude_delivery_text(&id, &text);
                let body_tag = claude_body_tag(&paths, &id, &delivered, true)?;
                let seq = append_and_apply_unlocked(
                    &witness,
                    &paths,
                    "worker.message.attempted",
                    Some(&node_id),
                    Some(&id),
                    json!({
                        "message_id": id,
                        "sender": whoami(),
                        "sender_uid": unsafe { libc::geteuid() },
                        "adapter": CLAUDE_INBOX_ADAPTER,
                        "bytes": text.len(),
                        "attempt": attempt,
                        "body_tag": body_tag,
                    }),
                )
                .map_err(from_core)?;
                Prepared {
                    kind: PreparedKind::Claude,
                    id,
                    seq,
                    socket,
                    session,
                    body: delivered,
                    replayed: false,
                    received_by_model: Some(false),
                }
            }
        }
    };
    if prepared.replayed {
        return emit_replayed(
            &paths,
            node,
            &prepared.id,
            prepared.seq,
            prepared.received_by_model,
            spec,
            warnings,
        );
    }
    let id = prepared.id;
    let seq = prepared.seq;
    let status = match prepared.kind {
        PreparedKind::Pi => {
            let result = deliver(&prepared.socket, &id, &prepared.session, &text);
            let status = match &result {
                Ok(true) => "accepted",
                Ok(false) => "rejected",
                Err(error) if error.code == "message_undeliverable" => "failed",
                Err(_) => "unknown",
            };
            (result.map(|_| ()), status)
        }
        PreparedKind::Claude => {
            let result = deliver_claude(&prepared.socket, &id, &prepared.body);
            let status = match &result {
                Ok(()) => "accepted",
                Err(error) if error.code == "message_undeliverable" => "failed",
                Err(_) => "unknown",
            };
            (result, status)
        }
    };
    let (result, status) = status;
    let audit_error = |error: taskfleet_core::Error| {
        from_core(error).with_details(json!({
            "message_id":id,"attempt_seq":seq,"delivery":status,
            "audit":"result_not_recorded","read_or_acted":"unconfirmed"
        }))
    };
    let guard = RunLock::acquire_existing(&paths.lock()).map_err(audit_error)?;
    append_and_apply_unlocked(
        &guard.witness(),
        &paths,
        "worker.message.result",
        Some(&node_id),
        Some(&id),
        json!({"message_id":id,"attempt_seq":seq,"delivery":status,"read_or_acted":"unconfirmed"}),
    )
    .map_err(audit_error)?;
    let payload = Receipt {
        run_id: paths.run_id.as_str(),
        node,
        message_id: &id,
        delivery: status,
        read_or_acted: "unconfirmed",
        attempt_seq: seq,
        resumed: None,
        received_by_model: (prepared.kind == PreparedKind::Claude).then_some(false),
    };
    if let Err(error) = result {
        return Err(
            error.with_details(json!({"message_id":id,"delivery":status,"attempt_seq":seq}))
        );
    }
    if status == "rejected" {
        return Err(
            CliError::user("message_rejected", "Pi adapter rejected the message")
                .with_details(json!({"message_id":id,"delivery":status})),
        );
    }
    match spec.format {
        OutputFormat::Text => {
            if prepared.kind == PreparedKind::Claude {
                println!(
                    "message {id}: accepted by Claude inbox socket (model receipt pending; read/acted unconfirmed)"
                );
            } else {
                println!("message {id}: accepted by Pi (read/acted unconfirmed)");
            }
            output::emit_text_warnings(warnings);
            Ok(())
        }
        _ => output::emit_envelope(&payload, spec, warnings),
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum PreparedKind {
    Pi,
    Claude,
}

struct Prepared {
    kind: PreparedKind,
    id: String,
    seq: u64,
    socket: std::path::PathBuf,
    session: String,
    body: String,
    replayed: bool,
    received_by_model: Option<bool>,
}

fn claude_inbox_socket(
    node: &taskfleet_core::Node,
    attempt: u32,
    session: &str,
) -> Result<std::path::PathBuf, CliError> {
    let socket = node
        .claude_inbox
        .as_ref()
        .filter(|inbox| {
            inbox.attempt == attempt
                && inbox.session_id == session
                && node.claude_session_id.as_deref() == Some(inbox.session_id.as_str())
                && usable_claude_socket(Path::new(&inbox.socket))
        })
        .map(|inbox| inbox.socket.clone())
        .ok_or_else(|| {
            CliError::user(
                "message_undeliverable",
                "Claude worker has no usable recorded inbox socket; it may still be starting, run in bare mode, or have an unavailable inbox (no message sent)",
            )
        })?;
    Ok(std::path::PathBuf::from(socket))
}

fn has_resident_resume_intent(
    paths: &taskfleet_core::RunPaths,
    node_id: &NodeId,
    key: &str,
) -> Result<bool, CliError> {
    let key = format!("resident-message:{key}");
    RunLock::with_shared_lock(&paths.lock(), || {
        let events = read_all_events(&paths.events())?;
        Ok(events.iter().any(|ev| {
            ev.kind == "worker.message.attempted"
                && ev.node_id.as_ref() == Some(node_id)
                && ev.idempotency_key.as_deref() == Some(key.as_str())
                && ev.data["adapter"] == "resident-resume-v2"
        }))
    })
    .map_err(from_core)
}

fn emit_replayed(
    paths: &taskfleet_core::RunPaths,
    node: &str,
    id: &str,
    seq: u64,
    received_by_model: Option<bool>,
    spec: &OutputSpec,
    warnings: &[String],
) -> Result<(), CliError> {
    let payload = Receipt {
        run_id: paths.run_id.as_str(),
        node,
        message_id: id,
        delivery: "accepted",
        read_or_acted: "unconfirmed",
        attempt_seq: seq,
        resumed: None,
        received_by_model,
    };
    match spec.format {
        OutputFormat::Text => {
            println!(
                "message {id}: already accepted by Claude inbox socket (model receipt {}; read/acted unconfirmed)",
                if received_by_model == Some(true) {
                    "recorded"
                } else {
                    "not recorded"
                }
            );
            output::emit_text_warnings(warnings);
            Ok(())
        }
        _ => output::emit_envelope(&payload, spec, warnings),
    }
}

fn claude_replay_shared(
    paths: &taskfleet_core::RunPaths,
    node_id: &NodeId,
    attempt: u32,
    key: &str,
    text: &str,
) -> Result<Option<ClaudePrior>, CliError> {
    let events = RunLock::with_shared_lock(&paths.lock(), || read_all_events(&paths.events()))
        .map_err(from_core)?;
    claude_replay(paths, &events, node_id, attempt, key, text)
}

#[derive(Clone, Debug)]
struct ClaudePrior {
    id: String,
    seq: u64,
    received: bool,
}

fn claude_replay(
    paths: &taskfleet_core::RunPaths,
    events: &[taskfleet_core::Event],
    node_id: &NodeId,
    attempt: u32,
    key: &str,
    text: &str,
) -> Result<Option<ClaudePrior>, CliError> {
    let Some(intent) = events.iter().find(|ev| {
        ev.kind == "worker.message.attempted"
            && ev.node_id.as_ref() == Some(node_id)
            && ev.idempotency_key.as_deref() == Some(key)
            && ev.data["adapter"] == CLAUDE_INBOX_ADAPTER
    }) else {
        return Ok(None);
    };
    let id = intent.data["message_id"].as_str().ok_or_else(|| {
        CliError::system(
            "invalid_message_receipt",
            "Claude attempt has no message ID",
        )
    })?;
    let delivered = claude_delivery_text(id, text);
    let tag = claude_body_tag(paths, id, &delivered, false)?;
    if intent.data["body_tag"].as_str() != Some(tag.as_str()) {
        return Err(CliError::user(
            "idempotency_key_conflict",
            "this key already accepted a different Claude message (no message sent)",
        ));
    }
    let intent_attempt = intent.data["attempt"].as_u64();
    let received = events.iter().any(|ev| {
        ev.kind == "worker.message.receipt"
            && ev.node_id.as_ref() == Some(node_id)
            && ev.data["message_id"].as_str() == Some(id)
            && ev.data["attempt"].as_u64() == intent_attempt
    });
    if intent_attempt != Some(u64::from(attempt)) {
        let recorded = events
            .iter()
            .find(|ev| {
                ev.kind == "worker.message.result"
                    && ev.node_id.as_ref() == Some(node_id)
                    && ev.data["message_id"].as_str() == Some(id)
                    && ev.data["attempt_seq"].as_u64() == Some(intent.seq)
            })
            .and_then(|ev| ev.data["delivery"].as_str())
            .map(str::to_string);
        let delivery = if received {
            "accepted".to_string()
        } else {
            recorded.unwrap_or_else(|| "unknown".to_string())
        };
        return Err(CliError::user(
            "message_attempt_changed",
            "this key was already used for a message in an earlier worker attempt; it is not delivered again (no message sent on this call)",
        )
        .with_details(json!({
            "message_id": id,
            "attempt_seq": intent.seq,
            "delivery": delivery,
            "received_by_model": received,
            "attempt": intent_attempt,
        })));
    }
    if received {
        return Ok(Some(ClaudePrior {
            id: id.to_string(),
            seq: intent.seq,
            received: true,
        }));
    }
    if let Some(result) = events.iter().find(|ev| {
        ev.kind == "worker.message.result"
            && ev.node_id.as_ref() == Some(node_id)
            && ev.data["message_id"].as_str() == Some(id)
            && ev.data["attempt_seq"].as_u64() == Some(intent.seq)
    }) {
        let delivery = result.data["delivery"].as_str().unwrap_or("unknown");
        if delivery == "accepted" {
            return Ok(Some(ClaudePrior {
                id: id.to_string(),
                seq: intent.seq,
                received: false,
            }));
        }
        let code = if delivery == "failed" {
            "message_not_delivered"
        } else {
            "message_outcome_unknown"
        };
        return Err(CliError::user(
            code,
            "a Claude message with this key was already attempted without a confirmed socket delivery; inspect the run (no message sent on this call)",
        )
        .with_details(json!({
            "message_id": id,
            "attempt_seq": intent.seq,
            "delivery": delivery,
            "received_by_model": received,
        })));
    }
    Err(CliError::user(
        "message_outcome_unknown",
        "a Claude message with this key was already attempted and its delivery is unknown; inspect the run (no message sent on this call)",
    )
    .with_details(json!({
        "message_id": id,
        "attempt_seq": intent.seq,
        "delivery": "unknown",
        "received_by_model": received,
    })))
}

fn deliver_claude(socket: &Path, id: &str, content: &str) -> Result<(), CliError> {
    if !usable_claude_socket(socket) {
        return Err(CliError::user(
            "message_undeliverable",
            "Claude inbox socket is no longer usable (no message sent)",
        ));
    }
    let mut stream = UnixStream::connect(socket).map_err(|e| {
        CliError::user(
            "message_undeliverable",
            format!("Claude inbox socket is not accepting connections (no message sent): {e}"),
        )
    })?;
    stream
        .set_write_timeout(Some(Duration::from_secs(3)))
        .map_err(|e| {
            CliError::system(
                "message_ack_unknown",
                format!("Claude inbox write setup failed; delivery may have happened: {e}"),
            )
        })?;
    let frame = json!({
        "type": "user",
        "message": {"role": "user", "content": content},
        "from": CLAUDE_INBOX_FROM,
        "msg_id": id,
    });
    let mut line = serde_json::to_vec(&frame)
        .map_err(|e| CliError::system("message_protocol", e.to_string()))?;
    line.push(b'\n');
    stream.write_all(&line).map_err(|e| {
        CliError::system(
            "message_ack_unknown",
            format!("Claude inbox write failed; delivery may have happened: {e}"),
        )
    })?;
    let _ = stream.shutdown(std::net::Shutdown::Write);
    Ok(())
}

fn deliver(socket: &Path, id: &str, session: &str, text: &str) -> Result<bool, CliError> {
    let mut stream = UnixStream::connect(socket).map_err(|e| {
        CliError::user(
            "message_undeliverable",
            format!("adapter is not accepting connections (no message sent): {e}"),
        )
    })?;
    exchange(&mut stream, id, session, text)
}

fn whoami() -> String {
    std::env::var("USER").unwrap_or_else(|_| "unknown".into())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::net::UnixListener;
    #[test]
    fn stub_ack_requires_matching_identity_and_does_not_echo_body() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("socket");
        let listener = UnixListener::bind(path.clone()).unwrap();
        let worker = std::thread::spawn(move || {
            let (socket, _) = listener.accept().unwrap();
            let mut line = String::new();
            BufReader::new(&socket).read_line(&mut line).unwrap();
            let request: Value = serde_json::from_str(&line).unwrap();
            assert_eq!(request["message"], "private instruction");
            (&socket)
                .write_all(b"{\"id\":\"m1\",\"session\":\"s1\",\"accepted\":true}\n")
                .unwrap();
        });
        let mut stream = UnixStream::connect(path).unwrap();
        assert!(exchange(&mut stream, "m1", "s1", "private instruction").unwrap());
        worker.join().unwrap();
        assert!(check_text("  ").is_err());
    }
    #[test]
    fn stale_socket_is_definitely_undeliverable() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("socket");
        drop(UnixListener::bind(&path).unwrap());
        let error = deliver(&path, "m", "s", "text").unwrap_err();
        assert_eq!(error.code, "message_undeliverable");
    }
    #[test]
    fn wrong_ack_is_not_receipt() {
        let (mut client, mut server) = UnixStream::pair().unwrap();
        std::thread::spawn(move || {
            let _ = server.write_all(b"{\"id\":\"wrong\",\"session\":\"s\",\"accepted\":true}\n");
        });
        assert!(exchange(&mut client, "m", "s", "text").is_err());
    }
}
