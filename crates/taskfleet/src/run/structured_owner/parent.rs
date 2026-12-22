//! Parent-facing controls. The journal is the queue: success means durable
//! intent, not that the owner has read it or even written to the harness.

use std::io::{self, IsTerminal, Read};
use std::path::Path;

use serde::Serialize;
use taskfleet_core::structured::delivery::{self, Phase, Receipt, Target};
use uuid::Uuid;

use super::{
    check_transport, error, locked_inner, node_id, outbox, published_root, read_state, RunLock,
    RunPaths,
};
use crate::error::CliError;
use crate::output::{self, OutputFormat, OutputSpec};
use crate::run::{controls::DialogView, from_core};

#[derive(Serialize)]
struct ReceiptView<'a> {
    run_id: &'a str,
    node: &'a str,
    attempt: u32,
    generation: Uuid,
    request_id: Uuid,
    message_id: Uuid,
    target: Target,
    delivery: Phase,
    queued_at: jiff::Timestamp,
    body_available: bool,
    read_or_acted: &'static str,
}

fn emit(r: &Receipt, spec: &OutputSpec, warnings: &[String]) -> Result<(), CliError> {
    let receipt = ReceiptView {
        run_id: r.epoch.run_id.as_str(),
        node: r.epoch.node_id.as_str(),
        attempt: r.epoch.attempt,
        generation: r.epoch.generation,
        request_id: r.id,
        message_id: r.id,
        target: r.target,
        delivery: r.phase,
        queued_at: r.queued_at,
        body_available: r.body_available,
        read_or_acted: "unconfirmed",
    };
    if spec.format == OutputFormat::Text {
        let phase = serde_json::to_value(r.phase).map_err(error)?;
        println!(
            "request {}: {} (read/acted unconfirmed)",
            r.id,
            phase.as_str().unwrap_or("unknown")
        );
        output::emit_text_warnings(warnings);
        Ok(())
    } else {
        output::emit_envelope(&receipt, spec, warnings)
    }
}

fn resolve(run: &str) -> Result<RunPaths, CliError> {
    crate::run::resident::resolve_run_ref(&crate::home::root_dir()?, run)
}

pub(super) fn inspect<T>(
    paths: &RunPaths,
    f: impl FnOnce(super::State) -> Result<T, CliError>,
) -> Result<T, CliError> {
    RunLock::with_shared_lock(&paths.lock(), || {
        Ok((|| {
            check_transport(paths)?;
            f(read_state(paths, published_root(paths)?, true)?)
        })())
    })
    .map_err(from_core)?
}

fn get_receipt(paths: &RunPaths, id: Uuid) -> Result<Receipt, CliError> {
    inspect(paths, |state| {
        let receipt = state.ledger.receipts.get(&id).cloned().ok_or_else(|| {
            CliError::user(
                "receipt_not_found",
                format!("no structured request {id} in this run"),
            )
        })?;
        outbox::sync_journal(paths)?;
        Ok(receipt)
    })
}

pub(crate) fn receipt(
    run: &str,
    id: Uuid,
    spec: &OutputSpec,
    warnings: &[String],
) -> Result<(), CliError> {
    emit(&get_receipt(&resolve(run)?, id)?, spec, warnings)
}

#[allow(clippy::too_many_arguments)] // shared receipt output and optional conversation fence
pub(super) fn submit(
    paths: &RunPaths,
    key: &str,
    target: Target,
    body: &[u8],
    expected: Option<&taskfleet_core::conversation::Target>,
    spec: &OutputSpec,
    warnings: &[String],
) -> Result<(), CliError> {
    let id = locked_inner(paths, true, |paths, w, state| {
        if !state.v2() {
            return Err(CliError::user(
                "structured_controls_unsupported",
                "attempt has no structured outbox",
            ));
        }
        outbox::queue_checked(paths, w, &state, key, target, body, expected)
    })?;
    let receipt = get_receipt(paths, id).map_err(|_| {
        CliError::system(
            "receipt_unavailable",
            format!(
                "request {id} was recorded; inspect it with `taskfleet run receipt {} {id}`",
                paths.run_id
            ),
        )
    })?;
    emit(&receipt, spec, warnings)
}

#[allow(clippy::too_many_arguments)] // shared CLI output plus resident exit bound
pub(crate) fn message(
    paths: &RunPaths,
    node: &taskfleet_core::NodeId,
    key: Option<&str>,
    follow_up: bool,
    text: &str,
    wait_exit: std::time::Duration,
    spec: &OutputSpec,
    warnings: &[String],
) -> Result<(), CliError> {
    if node != &node_id() {
        return Err(CliError::user(
            "node_not_found",
            format!("no structured node {node} in this run"),
        ));
    }
    let key = key.ok_or_else(|| CliError::user("delivery_key_required", "structured messages require --idempotency-key; reuse it only to look up this logical message"))?;
    let (prior, resume) = locked_inner(paths, true, |paths, _, s| {
        if !super::pi::released(&s.attempt()?.candidate) {
            return Ok((None, false));
        }
        Ok((
            outbox::replay_message(paths, &s, key, follow_up, text.as_bytes())?,
            s.finishing() && !s.node.status.is_terminal(),
        ))
    })?;
    if let Some(prior) = prior {
        return emit(&prior, spec, warnings);
    }
    if resume {
        if follow_up {
            return Err(CliError::user(
                "resident_round_waiting",
                "start the next round without --follow-up",
            ));
        }
        let id = super::worker::resume_round(paths, node, key, text, wait_exit)?;
        return emit(&get_receipt(paths, id)?, spec, warnings);
    }
    let target = if follow_up {
        Target::FollowUp
    } else {
        Target::Message
    };
    submit(paths, key, target, text.as_bytes(), None, spec, warnings)
}

pub(crate) fn dialog(
    run: &str,
    id: Uuid,
    spec: &OutputSpec,
    warnings: &[String],
) -> Result<(), CliError> {
    if spec.file.is_some() {
        return Err(CliError::user(
            "private_dialog_stdout_only",
            "read private dialog details on stdout; the generic --output file sink is not private",
        ));
    }
    #[derive(Serialize)]
    struct PrivateDialog {
        #[serde(flatten)]
        metadata: DialogView,
        detail: serde_json::Value,
        #[serde(skip_serializing_if = "Option::is_none")]
        target: Option<taskfleet_core::conversation::Target>,
        #[serde(skip_serializing_if = "Option::is_none")]
        grant_allowed: Option<bool>,
    }
    let paths = resolve(run)?;
    let result = inspect(&paths, |s| {
        let a = s.attempt()?;
        if s.chat().is_some() && super::pi::conversation(&a.candidate) {
            super::conversation::check_private_dialog(&paths, &s)?;
        }
        let d = s
            .ledger
            .dialogs
            .get(&id)
            .filter(|d| {
                !s.fenced()
                    && s.chat().is_none_or(|c| matches!(&c.phase, taskfleet_core::conversation::Phase::Busy { dialog: Some(d), .. } if d.request == id.to_string()))
                    && d.epoch == a.epoch
                    && !d.expired
                    && d.reply.is_none()
                    && jiff::Timestamp::now() < d.dialog.deadline
            })
            .ok_or_else(|| {
                CliError::user("dialog_closed", "dialog is not open in the current attempt")
            })?;
        let bytes = outbox::dialog_detail(&paths, id)?;
        let detail = if a.candidate.adapter_revision == delivery::PI_RPC {
            // Return only the fields needed to decide, not the native frame or ID.
            let native: serde_json::Value = serde_json::from_slice(&bytes)
                .map_err(|_| error("invalid private dialog detail"))?;
            if !native.is_object() {
                return Err(CliError::user(
                    "dialog_detail_invalid",
                    "native dialog detail is not an object",
                ));
            }
            let mut fields = serde_json::Map::new();
            for k in ["title", "message", "placeholder", "prefill"] {
                if let Some(v) = native[k].as_str() {
                    fields.insert(k.to_owned(), v.into());
                }
            }
            if let Some(options) = native["options"]
                .as_array()
                .filter(|a| a.iter().all(serde_json::Value::is_string))
            {
                fields.insert("options".into(), serde_json::Value::Array(options.clone()));
            }
            serde_json::Value::Object(fields)
        } else if a.candidate.adapter_revision == delivery::CODEX_RPC {
            super::codex::dialog_view(&bytes)?
        } else if a.candidate.adapter_revision == delivery::CLAUDE_SDK {
            super::claude::dialog_view(&bytes)?
        } else if a.candidate.adapter_revision == delivery::AGY_ACP {
            super::acp::dialog_view(&bytes)?
        } else {
            serde_json::Value::String(
                String::from_utf8(bytes).map_err(|_| error("invalid private dialog detail"))?,
            )
        };
        Ok(PrivateDialog {
            metadata: DialogView::from(d),
            detail,
            grant_allowed: s
                .chat()
                .filter(|_| super::pi::conversation(&a.candidate))
                .map(|_| super::conversation::policy(&s.manifest, &a.candidate).is_ok()),
            target: s
                .chat()
                .map(|_| super::conversation::revision(&s))
                .transpose()?,
        })
    })?;
    if spec.format == OutputFormat::Text {
        // JSON-encode even on a terminal so untrusted prompt text cannot emit
        // terminal control sequences.
        println!("{}", serde_json::to_string_pretty(&result).map_err(error)?);
        output::emit_text_warnings(warnings);
        Ok(())
    } else {
        output::emit_envelope(&result, spec, warnings)
    }
}

pub(super) fn read_private_input(path: &Path, max: usize) -> Result<Vec<u8>, CliError> {
    let file = {
        let invalid = || {
            CliError::user("invalid_reply_file", "reply file must be a same-user 0600 regular file inside a same-user 0700 directory, without symlink traversal")
        };
        let absolute = std::path::absolute(path).map_err(|_| invalid())?;
        let parent = absolute.parent().ok_or_else(invalid)?;
        let name = absolute
            .file_name()
            .and_then(|n| n.to_str())
            .filter(|n| !n.contains('\0'))
            .ok_or_else(invalid)?;
        let dir = super::writer_fence::open_directory(parent, 1, false).map_err(|_| invalid())?;
        let f = super::writer_fence::open_at(&dir, name, libc::O_RDONLY | libc::O_NONBLOCK, 0)
            .map_err(|_| invalid())?;
        super::ensure_private_file(&f).map_err(|_| invalid())?;
        f
    };
    bounded_input(file, max)
}

fn private_input(file: Option<&Path>) -> Result<Vec<u8>, CliError> {
    if let Some(path) = file {
        read_private_input(path, outbox::MAX_REPLY)
    } else {
        if io::stdin().is_terminal() {
            return Err(CliError::user("dialog_answer_required", "pipe one JSON value on stdin or use --body-file; interactive input is not supported"));
        }
        bounded_input(io::stdin(), outbox::MAX_REPLY)
    }
}

fn bounded_input(input: impl Read, max: usize) -> Result<Vec<u8>, CliError> {
    let mut bytes = vec![];
    input
        .take((max + 1) as u64)
        .read_to_end(&mut bytes)
        .map_err(|_| CliError::system("reply_read_failed", "could not read private reply input"))?;
    if bytes.is_empty() || bytes.len() > max {
        return Err(CliError::user(
            "invalid_dialog_answer",
            format!("private input must have between 1 and {max} bytes"),
        ));
    }
    Ok(bytes)
}

#[allow(clippy::too_many_arguments)] // common output and optional conversation fence
pub(crate) fn reply(
    run: &str,
    id: Uuid,
    key: &str,
    file: Option<&Path>,
    target: Option<&str>,
    origin: Option<&str>,
    spec: &OutputSpec,
    warnings: &[String],
) -> Result<(), CliError> {
    let paths = resolve(run)?;
    // Refuse the wrong transport before reading potentially sensitive input.
    let m = RunLock::with_shared_lock(&paths.lock(), || Ok(check_transport(&paths)))
        .map_err(from_core)??;
    let expected = if m.conversation.is_some() {
        super::conversation::require_person(origin)?;
        let exact = super::exact(run)?;
        if exact.run_id != paths.run_id {
            return Err(error("wrong conversation path"));
        }
        Some(super::conversation::parse_target(target.ok_or_else(
            || {
                CliError::user(
                    "conversation_target_required",
                    "pass --target from run dialog",
                )
            },
        )?)?)
    } else {
        if target.is_some() || origin.is_some() {
            return Err(CliError::user(
                "invalid_reply_target",
                "--target and --origin are for conversations",
            ));
        }
        None
    };
    let dest = expected.as_ref().map_or(Target::Reply { dialog: id }, |t| {
        Target::ConversationReply {
            dialog: id,
            revision: t.revision,
        }
    });
    let bytes = private_input(file)?;
    submit(&paths, key, dest, &bytes, expected.as_ref(), spec, warnings)
}
