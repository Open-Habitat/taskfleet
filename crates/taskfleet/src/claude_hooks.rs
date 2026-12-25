//! Invocation-local Claude command hooks: harness facts, never pane inference.
//!
//! The helper is a harness subprocess, so a permission modal does not prevent
//! it running. Commands pin run/node/attempt/session and the re-entry binary;
//! payloads cannot select a run or execute a decision. No stdout is emitted:
//! in particular we never return a Claude permission decision or a blocking code.
//! Awaiting-input ingestion uses the existing event store and grace/notify path.
//! Bare idle notifications are ignored: background work can leave Claude idle
//! without requiring a human decision. No background-state inference is needed.

use std::io::Read as _;
use std::path::{Path, PathBuf};

use clap::Args;
use serde_json::{json, Value};
use taskfleet_core::{
    append_and_apply_unlocked, read_manifest_opt, read_node_opt, NodeId, RunLock, RunPaths,
};

use crate::error::CliError;
use crate::run::from_core;

const SOURCE: &str = "claude-notification-v1";
const RECEIPT_SOURCE: &str = "claude-user-prompt-submit-v1";
// Native progress hook JSON includes tool inputs/results, not just metadata.
// Keep ingestion bounded without rejecting ordinary large Read/Write payloads.
const MAX_BYTES: u64 = 16 * 1024 * 1024;
const RECOVERY: &[&str] = &[
    "PreToolUse",
    "PostToolUse",
    "PostToolUseFailure",
    "UserPromptSubmit",
    "Stop",
];

#[derive(Debug, Args)]
pub struct HookArgs {
    #[arg(long)]
    pub state_root: PathBuf,
    #[arg(long)]
    pub run_id: String,
    #[arg(long)]
    pub node_id: String,
    #[arg(long)]
    pub attempt: u32,
    #[arg(long)]
    pub session_id: String,
    /// Set only by launchers that also pass crossSessionInbound accept in their
    /// invocation-local settings. Pre-change launcher hooks lack it, so an
    /// upgraded binary does not record an inbox the client would hold and drop.
    #[arg(long)]
    pub inbox_accept: bool,
}

/// Inline settings avoid both staging-directory rename races and writes to
/// Claude's global/project configuration. Shell quoting is shared with launchers.
pub fn settings(
    exe: &Path,
    root: &Path,
    run: &str,
    node: &str,
    attempt: u32,
    session: &str,
) -> Value {
    let command = [
        exe.to_string_lossy().into_owned(),
        "claude-hook".into(),
        "--state-root".into(),
        root.to_string_lossy().into_owned(),
        "--run-id".into(),
        run.into(),
        "--node-id".into(),
        node.into(),
        "--attempt".into(),
        attempt.to_string(),
        "--session-id".into(),
        session.into(),
        "--inbox-accept".into(),
    ]
    .iter()
    .map(|s| crate::run::spawn::shell_literal(s))
    .collect::<Vec<_>>()
    .join(" ");
    let hook = json!({"type": "command", "command": command, "timeout": 5});
    let mut hooks = serde_json::Map::new();
    hooks.insert(
        "Notification".into(),
        json!([{
            "matcher": "permission_prompt", "hooks": [hook.clone()]
        }]),
    );
    for event in RECOVERY {
        hooks.insert((*event).into(), json!([{"hooks": [hook.clone()]}]));
    }
    // SessionStart records the inbox socket before any other hook can run.
    hooks.insert("SessionStart".into(), json!([{"hooks": [hook.clone()]}]));
    json!({
        "hooks": hooks,
        // A print-mode session binds an inbox, but a default inbound rule holds
        // messages from an undeclared sender. Accept is scoped to Taskfleet's
        // invocation-local settings. Denying SendMessage/ListAgents keeps this
        // worker from messaging other sessions; Claude uses the same tool for
        // subagents/teammates, so that loss is deliberate and documented.
        "crossSessionInbound": "accept",
        "permissions": {"deny": ["SendMessage", "ListAgents"]}
    })
}

#[derive(Debug, PartialEq, Eq)]
enum Signal {
    Permission,
    SessionStart,
    Progress { turn_boundary: bool },
    Steering { message_id: String, prompt: String },
    Ignore,
}

fn parse(bytes: &[u8], session: &str) -> Result<Signal, CliError> {
    if bytes.len() as u64 > MAX_BYTES {
        // Oversized data is unavailable evidence, not a harness error or a
        // permission decision. Never splash tool-response contents into stderr.
        return Ok(Signal::Ignore);
    }
    let v: Value = serde_json::from_slice(bytes)
        .map_err(|e| CliError::user("claude_hook_invalid", format!("invalid hook JSON: {e}")))?;
    if v.get("session_id").and_then(Value::as_str) != Some(session) || v.get("agent_id").is_some() {
        return Ok(Signal::Ignore);
    }
    let event = v
        .get("hook_event_name")
        .and_then(Value::as_str)
        .ok_or_else(|| CliError::user("claude_hook_invalid", "hook_event_name must be a string"))?;
    Ok(if event == "Notification" {
        match v.get("notification_type").and_then(Value::as_str) {
            Some("permission_prompt") => Signal::Permission,
            _ => Signal::Ignore,
        }
    } else if event == "SessionStart" {
        Signal::SessionStart
    } else if RECOVERY.contains(&event) {
        if event == "UserPromptSubmit" {
            let prompt = v.get("prompt").and_then(Value::as_str).unwrap_or("");
            if let Some(message_id) = crate::run::message::steering_message_id(prompt) {
                return Ok(Signal::Steering {
                    message_id: message_id.to_string(),
                    prompt: prompt.to_string(),
                });
            }
        }
        Signal::Progress {
            turn_boundary: matches!(event, "UserPromptSubmit" | "Stop"),
        }
    } else {
        Signal::Ignore
    })
}

pub fn dispatch(args: HookArgs) -> Result<(), CliError> {
    let mut bytes = Vec::new();
    std::io::stdin()
        .take(MAX_BYTES + 1)
        .read_to_end(&mut bytes)
        .map_err(|e| CliError::system("io_error", format!("read Claude hook: {e}")))?;
    let signal = parse(&bytes, &args.session_id)?;
    let transcript = transcript_path(&bytes, &args.session_id);
    let socket = std::env::var("CLAUDE_CODE_MESSAGING_SOCKET").ok();
    ingest(&args, signal, socket.as_deref(), transcript.as_deref())
}

/// Claude Code reports its native session transcript path on hook payloads.
/// Keep only a bounded absolute `.jsonl` path for this exact session; the
/// supervisor reads a bounded tail of it.
fn transcript_path(bytes: &[u8], session: &str) -> Option<String> {
    if bytes.len() as u64 > MAX_BYTES {
        return None;
    }
    let v: Value = serde_json::from_slice(bytes).ok()?;
    if v.get("session_id").and_then(Value::as_str) != Some(session) || v.get("agent_id").is_some() {
        return None;
    }
    let path = v.get("transcript_path").and_then(Value::as_str)?;
    (path.starts_with('/')
        && Path::new(path)
            .extension()
            .is_some_and(|extension| extension.eq_ignore_ascii_case("jsonl"))
        && path.len() <= 4096
        && !path.chars().any(char::is_control))
    .then(|| path.to_string())
}

fn ingest(
    args: &HookArgs,
    mut signal: Signal,
    socket: Option<&str>,
    transcript: Option<&str>,
) -> Result<(), CliError> {
    let run = taskfleet_core::RunId::parse_str(&args.run_id)
        .map_err(|e| CliError::user("invalid_run_id", e.to_string()))?;
    let node_id = NodeId::parse_str(&args.node_id)
        .map_err(|e| CliError::user("invalid_node_id", e.to_string()))?;
    if signal == Signal::Ignore {
        return Ok(());
    }
    let paths = RunPaths::new(
        taskfleet_core::run_dir(&args.state_root, &run),
        run.as_str(),
    )
    .map_err(from_core)?;
    // A progress hook can precede publication. No guessed binding or sidecar is
    // created; a later actual notification will report against the live node.
    if !paths.root.is_dir() {
        return Ok(());
    }
    let guard = RunLock::acquire_existing(&paths.lock()).map_err(from_core)?;
    let lock = guard.witness();
    taskfleet_core::replay_unapplied_unlocked(&lock, &paths).map_err(from_core)?;
    let Some(manifest) = read_manifest_opt(&paths).map_err(from_core)? else {
        return Ok(());
    };
    let Some(node) = read_node_opt(&paths, &node_id).map_err(from_core)? else {
        return Ok(());
    };
    if manifest.status.is_terminal()
        || node.status.is_terminal()
        || node.worker_exit.is_some()
        || node.retry_attempts != args.attempt
        || manifest
            .agent_selection
            .as_ref()
            .is_none_or(|s| s.selected.harness != "claude")
    {
        return Ok(());
    }
    if args.inbox_accept {
        if let Some(socket) = socket {
            record_inbox(&lock, &paths, &node, args, socket)?;
        }
    }
    if let Some(path) = transcript {
        record_transcript(&lock, &paths, &node, args, path)?;
    }
    if matches!(&signal, Signal::SessionStart) {
        return Ok(());
    }
    if let Signal::Steering { message_id, prompt } = &signal {
        if try_receipt(&lock, &paths, &node_id, args, message_id, prompt)? {
            return Ok(());
        }
        // An unrecorded or mismatched marker is not authorized steering: it
        // remains an ordinary prompt turn boundary, as before.
        signal = Signal::Progress {
            turn_boundary: true,
        };
    }
    if let Some(open) = node.awaiting_input.as_ref() {
        // Never clear a manual request, including one appended to ours. Duplicate
        // notifications also leave the durable first-open timestamp untouched.
        let solely_ours = open.discussion_items.len() == 1
            && open.discussion_items[0]
                .get("source")
                .and_then(Value::as_str)
                == Some(SOURCE)
            && open.discussion_items[0]
                .get("session_id")
                .and_then(Value::as_str)
                == Some(&args.session_id);
        let permission = open
            .discussion_items
            .first()
            .and_then(|item| item.get("notification_type"))
            .and_then(Value::as_str)
            == Some("permission_prompt");
        // Other tools may finish while a parallel tool is still in a modal.
        // Tool progress can clear legacy idle input, but permission needs a turn boundary.
        let resolves = matches!(
            &signal,
            Signal::Progress {
                turn_boundary: true
            }
        ) || (!permission && matches!(&signal, Signal::Progress { .. }));
        if resolves && solely_ours {
            append_and_apply_unlocked(
                &lock,
                &paths,
                "node.input_resolved",
                Some(&node_id),
                None,
                json!({"event_seq": open.event_seq, "source": SOURCE}),
            )
            .map_err(from_core)?;
        }
        return Ok(());
    }
    let (topic, notification) = match signal {
        Signal::Permission => (
            "Claude reported a permission prompt; inspect the worker before deciding",
            "permission_prompt",
        ),
        Signal::SessionStart
        | Signal::Steering { .. }
        | Signal::Progress { .. }
        | Signal::Ignore => return Ok(()),
    };
    append_and_apply_unlocked(
        &lock,
        &paths,
        "node.awaiting_input",
        Some(&node_id),
        None,
        json!({"discussion_items": [{"topic": topic, "options": ["Inspect worker"],
            "recommended_default": "Inspect worker", "source": SOURCE,
            "notification_type": notification, "session_id": args.session_id,
            "attempt": args.attempt}]}),
    )
    .map_err(from_core)?;
    Ok(())
}

/// Record the native transcript path reported to this hook for the current
/// attempt and assigned session. Older hooks or foreign sessions are ignored.
fn record_transcript(
    lock: &taskfleet_core::LockedRun<'_>,
    paths: &RunPaths,
    node: &taskfleet_core::Node,
    args: &HookArgs,
    path: &str,
) -> Result<(), CliError> {
    if node.claude_session_id.as_deref() != Some(args.session_id.as_str()) {
        return Ok(());
    }
    if node.claude_transcript.as_ref().is_some_and(|recorded| {
        recorded.attempt == args.attempt
            && recorded.session_id == args.session_id
            && recorded.path == path
    }) {
        return Ok(());
    }
    append_and_apply_unlocked(
        lock,
        paths,
        "worker.claude_transcript",
        Some(&taskfleet_core::NodeId::parse_str(&args.node_id).expect("validated node id")),
        None,
        json!({"attempt": args.attempt, "session_id": args.session_id, "path": path}),
    )
    .map_err(from_core)?;
    Ok(())
}

/// Record the inbox path Claude Code exported to this hook. The path is only
/// metadata for Taskfleet's own `run message`; the hook never prints auth data.
fn record_inbox(
    lock: &taskfleet_core::LockedRun<'_>,
    paths: &RunPaths,
    node: &taskfleet_core::Node,
    args: &HookArgs,
    socket: &str,
) -> Result<(), CliError> {
    if node.claude_session_id.as_deref() != Some(args.session_id.as_str())
        || !crate::run::message::usable_claude_socket(std::path::Path::new(socket))
    {
        return Ok(());
    }
    if node.claude_inbox.as_ref().is_some_and(|inbox| {
        inbox.attempt == args.attempt
            && inbox.session_id == args.session_id
            && inbox.socket == socket
    }) {
        return Ok(());
    }
    append_and_apply_unlocked(
        lock,
        paths,
        "worker.claude_inbox",
        Some(&taskfleet_core::NodeId::parse_str(&args.node_id).expect("validated node id")),
        None,
        json!({"attempt": args.attempt, "session_id": args.session_id, "socket": socket}),
    )
    .map_err(from_core)?;
    Ok(())
}

/// A `UserPromptSubmit` prompt is the parent's only when it exactly matches the
/// text Taskfleet recorded for that message ID and attempt. The marker in the
/// prompt alone is never authority. Returns whether a steering delivery was
/// authorized and therefore must not be treated as a turn boundary.
fn try_receipt(
    lock: &taskfleet_core::LockedRun<'_>,
    paths: &RunPaths,
    node_id: &taskfleet_core::NodeId,
    args: &HookArgs,
    message_id: &str,
    prompt: &str,
) -> Result<bool, CliError> {
    let events = taskfleet_core::read_all_events(&paths.events()).map_err(from_core)?;
    let Some(intent) = events.iter().find(|ev| {
        ev.kind == "worker.message.attempted"
            && ev.node_id.as_ref() == Some(node_id)
            && ev.data["adapter"] == crate::run::message::CLAUDE_INBOX_ADAPTER
            && ev.data["message_id"].as_str() == Some(message_id)
            && ev.data["attempt"].as_u64() == Some(u64::from(args.attempt))
    }) else {
        return Ok(false);
    };
    let tag = match crate::run::message::claude_body_tag(paths, message_id, prompt, false) {
        Ok(tag) => tag,
        Err(_) => return Ok(false),
    };
    if intent.data["body_tag"].as_str() != Some(tag.as_str()) {
        return Ok(false);
    }
    if events.iter().any(|ev| {
        ev.kind == "worker.message.receipt"
            && ev.node_id.as_ref() == Some(node_id)
            && ev.data["message_id"].as_str() == Some(message_id)
    }) {
        return Ok(true);
    }
    append_and_apply_unlocked(
        lock,
        paths,
        "worker.message.receipt",
        Some(node_id),
        Some(message_id),
        json!({
            "message_id": message_id,
            "attempt_seq": intent.seq,
            "attempt": args.attempt,
            "received_by_model": true,
            "source": RECEIPT_SOURCE,
        }),
    )
    .map_err(from_core)?;
    Ok(true)
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn parser_uses_protocol_not_message_or_pane_text() {
        assert_eq!(parse(br#"{"session_id":"s","hook_event_name":"Notification","notification_type":"permission_prompt"}"#, "s").unwrap(), Signal::Permission);
        assert_eq!(parse(br#"{"session_id":"s","hook_event_name":"Notification","notification_type":"idle_prompt","message":"anything"}"#, "s").unwrap(), Signal::Ignore);
        assert_eq!(
            parse(br#"{"session_id":"s","hook_event_name":"PreToolUse"}"#, "s").unwrap(),
            Signal::Progress {
                turn_boundary: false
            }
        );
        for v in [
            json!({"session_id":"wrong"}),
            json!({"session_id":"s", "agent_id":"sub"}),
            json!({"session_id":"s","hook_event_name":"Notification","notification_type":"other","message":"Do you want to proceed?"}),
        ] {
            assert_eq!(
                parse(&serde_json::to_vec(&v).unwrap(), "s").unwrap(),
                Signal::Ignore
            );
        }
        assert!(parse(b"not json", "s").is_err());
        assert_eq!(
            parse(&vec![b' '; MAX_BYTES as usize + 1], "s").unwrap(),
            Signal::Ignore
        );
        let large = json!({"session_id":"s", "hook_event_name":"PostToolUse", "tool_response":"x".repeat(70 * 1024)});
        assert_eq!(
            parse(&serde_json::to_vec(&large).unwrap(), "s").unwrap(),
            Signal::Progress {
                turn_boundary: false
            }
        );
        assert!(parse(br#"{"session_id":"s","hook_event_name":1}"#, "s").is_err());
    }
}
