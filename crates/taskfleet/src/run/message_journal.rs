//! Per-run message audit tags and the resident resume replay authority.
//! The event log remains the authority: an older projection writer cannot
//! erase an accepted one-round choice or a delivered steering message.

use std::fs::{File, OpenOptions};
use std::io::{self, Read, Write};
use std::os::unix::fs::{MetadataExt as _, OpenOptionsExt as _, PermissionsExt as _};

use hmac::{Hmac, Mac};
use serde_json::json;
use sha2::Sha256;
use taskfleet_core::{read_all_events, Event, NodeId, RunLock, RunPaths};

use crate::error::CliError;
use crate::run::from_core;
use crate::run::resume::{ResumeReceipt, RoundModel};

pub(crate) fn read(paths: &RunPaths) -> Result<Vec<Event>, CliError> {
    RunLock::with_shared_lock(&paths.lock(), || read_all_events(&paths.events())).map_err(from_core)
}

/// The durable attempted event consumes a key before launch. A missing result
/// cannot distinguish a crash before launch from one after Pi received input.
/// Replay never launches in either case. Refusals happen before this boundary.
pub(crate) fn replay(
    paths: &RunPaths,
    events: &[Event],
    node_id: &NodeId,
    key: &str,
    choice: Option<RoundModel<'_>>,
    text: &str,
) -> Result<Option<ResumeReceipt>, CliError> {
    let Some(intent) = events
        .iter()
        .find(|ev| is_intent(ev, node_id) && ev.idempotency_key.as_deref() == Some(key))
    else {
        return Ok(None);
    };
    if intent.data["round_model"].as_str() != choice.map(|m| m.pair)
        || intent.data["body_tag"].as_str() != Some(body_tag(paths, key, text, false)?.as_str())
    {
        return Err(CliError::user(
            "idempotency_key_conflict",
            "this key already accepted a different resident message or --round-model choice (no message sent)",
        ));
    }
    let id = intent.data["message_id"].as_str().ok_or_else(|| {
        CliError::system(
            "invalid_message_receipt",
            "resident attempt has no message ID",
        )
    })?;
    if let Some(resumed) = events.iter().find(|ev| {
        ev.kind == "node.resumed"
            && ev.node_id.as_ref() == Some(node_id)
            && ev.data["message_id"].as_str() == Some(id)
    }) {
        let receipt = serde_json::from_value(resumed.data.clone())
            .map_err(|e| CliError::system("invalid_message_receipt", e.to_string()))?;
        return Ok(Some((id.to_owned(), intent.seq, receipt)));
    }
    Err(unconfirmed(intent, failed(events, intent)))
}

pub(crate) fn is_intent(ev: &Event, node_id: &NodeId) -> bool {
    ev.kind == "worker.message.attempted"
        && ev.node_id.as_ref() == Some(node_id)
        && ev.data["adapter"] == "resident-resume-v2"
}

fn failed(events: &[Event], intent: &Event) -> bool {
    events.iter().any(|ev| {
        ev.kind == "worker.message.result"
            && ev.node_id == intent.node_id
            && ev.data["attempt_seq"].as_u64() == Some(intent.seq)
            && ev.data["delivery"] == "failed"
    })
}

fn unconfirmed(intent: &Event, failed: bool) -> CliError {
    let (code, delivery) = if failed {
        ("resident_resume_failed", "failed")
    } else {
        ("resident_resume_unknown", "unknown")
    };
    CliError::user(
        code,
        "a resident message was accepted but has no recorded resume; inspect run show and launch evidence (no message sent on this call)",
    )
    .with_details(json!({"message_id": intent.data["message_id"], "attempt_seq": intent.seq, "delivery": delivery}))
}

/// Once Pi could have observed a temporary model, the transcript is not a
/// reliable default again. Starting on the usual model doesn't prove Pi
/// wrote it back: that round may have exited without a reply.
/// An unresolved dispatch can also still own the transcript, regardless of
/// which request key the next caller uses.
pub(crate) fn use_recorded_selection(events: &[Event], node_id: &NodeId) -> Result<bool, CliError> {
    let mut override_seen = false;
    let mut passed_resume = false;
    for ev in events
        .iter()
        .rev()
        .filter(|ev| ev.node_id.as_ref() == Some(node_id))
    {
        if ev.kind == "node.resumed" {
            passed_resume = true;
            override_seen |= ev.data["round_model"].is_string();
        } else if is_intent(ev, node_id) {
            if !passed_resume && !failed(events, ev) {
                return Err(unconfirmed(ev, false));
            }
            override_seen |= ev.data["round_model"].is_string();
        }
    }
    Ok(override_seen)
}

/// This per-run secret makes an audit tag useful for equality checks without
/// allowing offline guesses of short message bodies from the event log alone.
/// The caller may create it only while holding the run lock or the resident
/// operation lock. The file keeps its historical resident name so existing
/// resident runs keep the same secret.
pub(crate) fn body_tag(
    paths: &RunPaths,
    key: &str,
    text: &str,
    create: bool,
) -> Result<String, CliError> {
    let path = paths.root.join(".resident-message-key");
    let error = |e: io::Error| CliError::system("resident_message_key_unavailable", e.to_string());
    let mut secret = [0; 32];
    let mut file = match OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(&path)
    {
        Ok(file) => file,
        Err(e) if create && e.kind() == io::ErrorKind::NotFound => {
            File::open("/dev/urandom")
                .and_then(|mut source| source.read_exact(&mut secret))
                .map_err(error)?;
            let mut tmp = tempfile::NamedTempFile::new_in(&paths.root).map_err(error)?;
            tmp.as_file()
                .set_permissions(std::fs::Permissions::from_mode(0o600))
                .map_err(error)?;
            tmp.write_all(&secret).map_err(error)?;
            tmp.as_file().sync_all().map_err(error)?;
            let file = tmp.persist_noclobber(path).map_err(|e| error(e.error))?;
            File::open(&paths.root)
                .and_then(|dir| dir.sync_all())
                .map_err(error)?;
            file
        }
        Err(e) => return Err(error(e)),
    };
    let meta = file.metadata().map_err(error)?;
    if !meta.is_file()
        || meta.uid() != unsafe { libc::geteuid() }
        || meta.mode() & 0o777 != 0o600
        || meta.len() != 32
    {
        return Err(CliError::system(
            "resident_message_key_unavailable",
            "invalid private run message key",
        ));
    }
    use std::io::Seek as _;
    file.rewind().map_err(error)?;
    file.read_exact(&mut secret).map_err(error)?;
    let mut mac = Hmac::<Sha256>::new_from_slice(&secret).expect("fixed-length HMAC key");
    mac.update(key.as_bytes());
    mac.update(&[0]); // valid request keys cannot contain NUL
    mac.update(text.as_bytes());
    Ok(format!("{:x}", mac.finalize().into_bytes()))
}
