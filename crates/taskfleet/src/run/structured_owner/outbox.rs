//! Private bodies are not authority. Publish a body before committing intent;
//! journal the one-use claim before passing any bytes to the pipe. Recovery
//! folds metadata only and never hands a Sending/Uncertain body to a writer.

use std::collections::BTreeSet;
use std::ffi::CString;
use std::fs::{File, Permissions};
use std::io::{self, Read, Write};
use std::os::fd::AsRawFd;
use std::os::unix::fs::PermissionsExt;
use std::path::Path;

use hmac::{Hmac, Mac};
use jiff::Timestamp;
use serde::Serialize;
use sha2::Sha256;
use taskfleet_core::structured::delivery::{
    self, Answer, Dialog, Entry, Fact, Phase, Receipt, Request, Target,
};
use taskfleet_core::structured::AttemptEpoch;
use taskfleet_core::{LockedRun, RunPaths};
use uuid::Uuid;

use super::{append, direct, ensure_private_file, error, uid, writer_fence, Dispatch, State};
use crate::error::CliError;

const KEY: &str = "delivery.key";
const BODIES: &str = "structured-bodies";
const MAX_KEY: usize = 256;
const REPLY_LENGTH_BITS: usize = u16::BITS as usize;
pub(super) const MAX_REPLY: usize = delivery::MAX_BODY - REPLY_LENGTH_BITS;

fn unlink(dir: &File, name: &str) -> Result<(), CliError> {
    let name = CString::new(name).map_err(error)?;
    if unsafe { libc::unlinkat(dir.as_raw_fd(), name.as_ptr(), 0) } != 0 {
        let e = io::Error::last_os_error();
        if e.kind() != io::ErrorKind::NotFound {
            return Err(error(e));
        }
    }
    Ok(())
}

fn write_private(dir: &File, name: &str, bytes: &[u8], fault_body: bool) -> Result<(), CliError> {
    let mut f = writer_fence::open_at(
        dir,
        name,
        libc::O_WRONLY | libc::O_CREAT | libc::O_EXCL,
        0o600,
    )?;
    f.set_permissions(Permissions::from_mode(0o600))
        .map_err(error)?;
    ensure_private_file(&f)?;
    f.write_all(bytes).map_err(error)?;
    if fault_body {
        direct::crash_at("delivery-body-written");
    }
    f.sync_all().map_err(error)?;
    if fault_body {
        direct::crash_at("delivery-file-synced");
    }
    dir.sync_all().map_err(error)?;
    if fault_body {
        direct::crash_at("delivery-directory-synced");
    }
    Ok(())
}

fn read_private(dir: &File, name: &str, max: usize) -> Result<Vec<u8>, CliError> {
    let f = writer_fence::open_at(dir, name, libc::O_RDONLY | libc::O_NONBLOCK, 0)?;
    ensure_private_file(&f)?;
    let mut bytes = vec![];
    f.take((max + 1) as u64)
        .read_to_end(&mut bytes)
        .map_err(error)?;
    if bytes.is_empty() || bytes.len() > max {
        return Err(error("invalid private body size"));
    }
    Ok(bytes)
}

fn random_key() -> Result<[u8; 32], CliError> {
    let mut secret = [0; 32];
    File::open("/dev/urandom")
        .and_then(|mut f| f.read_exact(&mut secret))
        .map_err(error)?;
    Ok(secret)
}

pub(super) fn create_secret(root: &Path) -> Result<Vec<u8>, CliError> {
    create_shared_secret(&root.join(".structured-fixtures"))
}

pub(super) fn create_shared_secret(path: &Path) -> Result<Vec<u8>, CliError> {
    let dir = writer_fence::open_directory(path, 2, false).map_err(error)?;
    match std::fs::symlink_metadata(path.join(KEY)) {
        Ok(_) => (),
        Err(e) if e.kind() == io::ErrorKind::NotFound => {
            let tmp = format!(".key-{}", Uuid::new_v4());
            write_private(&dir, &tmp, &random_key()?, false)?;
            let src = CString::new(tmp.as_str()).unwrap();
            let dst = CString::new(KEY).unwrap();
            let rc = unsafe {
                libc::renameat2(
                    dir.as_raw_fd(),
                    src.as_ptr(),
                    dir.as_raw_fd(),
                    dst.as_ptr(),
                    libc::RENAME_NOREPLACE,
                )
            };
            if rc != 0 {
                let e = io::Error::last_os_error();
                unlink(&dir, &tmp)?;
                if e.kind() != io::ErrorKind::AlreadyExists {
                    return Err(error(e));
                }
            }
        }
        Err(e) => return Err(error(e)),
    }
    // Also cover a losing creator or crash between rename and directory fsync.
    dir.sync_all().map_err(error)?;
    read_key(&dir)
}

fn read_key(dir: &File) -> Result<Vec<u8>, CliError> {
    let key = read_private(dir, KEY, 32)?;
    if key.len() != 32 {
        return Err(error("invalid delivery secret"));
    }
    Ok(key)
}

pub(super) fn mac(secret: &[u8], data: &impl Serialize) -> Result<String, CliError> {
    let mut h = Hmac::<Sha256>::new_from_slice(secret).map_err(error)?;
    h.update(&serde_json::to_vec(data).map_err(|_| error("cannot encode digest input"))?);
    Ok(format!("{:x}", h.finalize().into_bytes()))
}

fn dir(paths: &RunPaths, staging: bool, create: bool) -> Result<File, CliError> {
    writer_fence::open_directory(
        &paths.root.join(BODIES),
        if staging { 5 } else { 4 },
        create,
    )
    .map_err(error)
}

fn body_name(id: Uuid) -> String {
    format!("r-{id}")
}
fn dialog_name(id: Uuid) -> String {
    format!("d-{id}")
}

pub(super) fn root(paths: &RunPaths) -> &Path {
    paths
        .root
        .parent()
        .and_then(Path::parent)
        .expect("published fixture path")
}

pub(super) fn record(
    paths: &RunPaths,
    w: &LockedRun<'_>,
    epoch: &AttemptEpoch,
    invocation_id: Option<Uuid>,
    fact: Fact,
) -> Result<(), CliError> {
    append(
        paths,
        w,
        delivery::EVENT,
        serde_json::to_value(Entry {
            epoch: epoch.clone(),
            invocation_id,
            fact,
        })
        .map_err(error)?,
    )
}

fn request(
    secret: &[u8],
    epoch: &AttemptEpoch,
    caller: (&str, &str),
    target: Target,
    body: &[u8],
) -> Result<Request, CliError> {
    if caller.1.trim().is_empty()
        || caller.1.len() > MAX_KEY
        || caller.1.chars().any(char::is_control)
        || body.is_empty()
        || body.len() > delivery::MAX_BODY
    {
        return Err(error("invalid delivery key or body size"));
    }
    Ok(Request {
        id: Uuid::new_v4(),
        key: key_tag(secret, epoch, caller)?,
        digest: body_digest(secret, target, body)?,
        target,
        bytes: body.len(),
    })
}

fn key_tag(secret: &[u8], epoch: &AttemptEpoch, caller: (&str, &str)) -> Result<String, CliError> {
    mac(secret, &("key-v1", &epoch.run_id, &epoch.node_id, caller))
}

fn body_digest(secret: &[u8], target: Target, body: &[u8]) -> Result<String, CliError> {
    mac(secret, &("body-v1", target, body))
}

pub(super) fn initialize_empty(paths: &RunPaths) -> Result<(), CliError> {
    let fd = dir(paths, true, true)?;
    write_private(&fd, KEY, &random_key()?, false)
}

pub(super) fn stage(
    paths: &RunPaths,
    w: &LockedRun<'_>,
    epoch: &AttemptEpoch,
    staging: bool,
    bytes: &[u8],
) -> Result<(), CliError> {
    let fd = dir(paths, staging, true)?;
    let secret = random_key()?;
    write_private(&fd, KEY, &secret, false)?;
    let r = request(
        &secret,
        epoch,
        ("launch", &epoch.generation.to_string()),
        Target::Initial,
        bytes,
    )?;
    // The path is not a publication mechanism: a partially written UUID
    // file cannot dispatch until its separate journal intent exists.
    write_private(&fd, &body_name(r.id), bytes, true)?;
    record(paths, w, epoch, None, Fact::Queue { request: r })?;
    direct::crash_at("delivery-intent");
    Ok(())
}

/// Resolve a message operation before deciding whether it belongs to a live
/// turn or to the next resident round. The key cannot cross that boundary twice.
pub(super) fn replay_message(
    paths: &RunPaths,
    state: &State,
    key: &str,
    follow_up: bool,
    bytes: &[u8],
) -> Result<Option<Receipt>, CliError> {
    let secret = read_key(&dir(paths, false, false)?)?;
    let a = state.attempt()?;
    let r = request(&secret, &a.epoch, ("client", key), Target::Message, bytes)?;
    let Some(prior) = state.ledger.lookup(&r.key) else {
        return Ok(None);
    };
    let compatible = if follow_up {
        prior.target == Target::FollowUp
    } else {
        matches!(prior.target, Target::Initial | Target::Message)
    };
    if !compatible || body_digest(&secret, prior.target, bytes)? != prior.digest {
        return Err(CliError::user(
            "delivery_key_conflict",
            "delivery key already binds different input",
        ));
    }
    sync_journal(paths)?;
    Ok(Some(prior.clone()))
}

pub(super) fn build_next(
    paths: &RunPaths,
    epoch: &AttemptEpoch,
    caller: (&str, &str),
    body: &[u8],
) -> Result<Request, CliError> {
    let fd = dir(paths, false, false)?;
    let r = request(&read_key(&fd)?, epoch, caller, Target::Initial, body)?;
    write_private(&fd, &body_name(r.id), body, true)?;
    Ok(r)
}

pub(super) fn queue(
    paths: &RunPaths,
    w: &LockedRun<'_>,
    state: &State,
    key: &str,
    target: Target,
    bytes: &[u8],
) -> Result<Uuid, CliError> {
    queue_checked(paths, w, state, key, target, bytes, None)
}

fn validate_key(key: &str) -> Result<(), CliError> {
    if key.trim().is_empty() || key.len() > MAX_KEY || key.chars().any(char::is_control) {
        return Err(CliError::user(
            "invalid_delivery_key",
            "key must be nonblank, at most 256 bytes, without control characters",
        ));
    }
    Ok(())
}

pub(super) fn client_key(
    paths: &RunPaths,
    epoch: &AttemptEpoch,
    key: &str,
) -> Result<String, CliError> {
    validate_key(key)?;
    let secret = read_key(&dir(paths, false, false)?)?;
    key_tag(&secret, epoch, ("client", key))
}

pub(super) fn key_conflict() -> CliError {
    CliError::user(
        "delivery_key_conflict",
        "key already identifies a different operation on this run",
    )
}

pub(super) fn queue_checked(
    paths: &RunPaths,
    w: &LockedRun<'_>,
    state: &State,
    key: &str,
    target: Target,
    bytes: &[u8],
    expected: Option<&taskfleet_core::conversation::Target>,
) -> Result<Uuid, CliError> {
    let a = state.attempt()?;
    validate_key(key)?;
    let fd = dir(paths, false, false)?;
    let secret = read_key(&fd)?;
    let padded = target
        .dialog()
        .is_some()
        .then(|| pad_reply(bytes))
        .transpose()?;
    let stored = padded.as_deref().unwrap_or(bytes);
    let r = request(&secret, &a.epoch, ("client", key), target, stored)?;
    if state.chat().is_some()
        && (super::conversation::prior_control(paths, w, &r.key)?.is_some()
            || super::conversation::operation::prior_replacement(paths, w, &r.key)?.is_some())
    {
        return Err(key_conflict());
    }
    // Logical retry lookup precedes routing and the live/expiry gate. Old
    // unpadded replies still match exactly; neither representation can resend.
    if let Some(prior) = state.ledger.lookup(&r.key) {
        if expected.is_some_and(|t| t.epoch != prior.epoch)
            || (prior.digest != r.digest
                && !(padded.is_some() && prior.digest == body_digest(&secret, target, bytes)?))
        {
            return Err(CliError::user(
                "delivery_key_conflict",
                "delivery key already binds different input",
            ));
        }
        sync_journal(paths)?;
        return Ok(prior.id);
    }
    if let Some(expected) = expected {
        super::conversation::compare(state, expected)?;
    }
    super::conversation::queue_gate(paths, state, target, bytes)?;
    if matches!(target, Target::ConversationPrompt { .. })
        && super::pi::conversation(&a.candidate)
        && (super::conversation::outstanding(state, Phase::Unsent)
            || super::conversation::outstanding(state, Phase::Sending))
    {
        return Err(CliError::user(
            "delivery_queue_full",
            "the observed conversation still has an unsettled delivery",
        ));
    }
    if !state.can_deliver() {
        return Err(CliError::user(
            "delivery_unavailable",
            "attempt is not ready or delivery is fenced",
        ));
    }
    if !state
        .ledger
        .can_queue(&a.epoch, target, bytes.len(), Timestamp::now())
    {
        let reason = if target.dialog().is_some() {
            "dialog_closed"
        } else {
            "delivery_queue_full"
        };
        return Err(CliError::user(
            reason,
            "delivery queue is full or the requested dialog is no longer open",
        ));
    }
    match target {
        Target::FollowUp
            if !matches!(
                a.candidate.adapter_revision.as_str(),
                delivery::PI_RPC | delivery::CODEX_RPC
            ) =>
        {
            return Err(CliError::user(
                "delivery_unsupported",
                "adapter does not support follow-up input",
            ));
        }
        Target::Message | Target::FollowUp | Target::ConversationPrompt { .. } => {
            std::str::from_utf8(bytes).map_err(|_| error("message must be UTF-8"))?;
        }
        Target::Reply { dialog } | Target::ConversationReply { dialog, .. } => {
            if a.candidate.adapter_revision == delivery::CLAUDE_SDK {
                super::claude::validate_reply(&dialog_detail(paths, dialog)?, bytes)?;
            } else if a.candidate.adapter_revision == delivery::CODEX_RPC {
                super::codex::validate_reply(&dialog_detail(paths, dialog)?, bytes)?;
            } else if a.candidate.adapter_revision == delivery::AGY_ACP {
                super::acp::validate_reply(&dialog_detail(paths, dialog)?, bytes)?;
            } else {
                validate_answer(state.ledger.dialogs[&dialog].dialog.answer, bytes)?;
            }
        }
        Target::Initial => return Err(error("initial input requires private staging")),
    }
    let id = r.id;
    write_private(&fd, &body_name(id), stored, true)?;
    state.delivery(paths, w, Fact::Queue { request: r })?;
    direct::crash_at("delivery-intent");
    Ok(id)
}

// Even a raw length would disclose a boolean or constrain a selection index.
// Keep the signed, stored bytes valid JSON for existing owners. Preserve exact
// input identity (including trailing whitespace) by encoding the original
// length in the last 16 whitespace bytes, inside the private body only.
fn pad_reply(bytes: &[u8]) -> Result<Vec<u8>, CliError> {
    if bytes.is_empty() || bytes.len() > MAX_REPLY {
        return Err(CliError::user(
            "invalid_dialog_answer",
            format!("reply must contain one JSON value, at most {MAX_REPLY} bytes"),
        ));
    }
    let mut padded = Vec::with_capacity(delivery::MAX_BODY);
    padded.extend_from_slice(bytes);
    padded.resize(MAX_REPLY, b' ');
    for i in 0..REPLY_LENGTH_BITS {
        padded.push(if bytes.len() & (1 << i) == 0 {
            b' '
        } else {
            b'\t'
        });
    }
    Ok(padded)
}

fn validate_answer(expected: Answer, bytes: &[u8]) -> Result<(), CliError> {
    let answer: serde_json::Value = serde_json::from_slice(bytes)
        .map_err(|_| CliError::user("invalid_dialog_answer", "answer must be one JSON value"))?;
    let valid = match expected {
        Answer::Confirm => answer.is_boolean(),
        Answer::Text => answer.is_string(),
        Answer::Questions => false, // Requires method-specific private detail.
        Answer::Select { choices } => answer.as_u64().is_some_and(|i| i < u64::from(choices)),
    };
    if !valid {
        return Err(CliError::user(
            "invalid_dialog_answer",
            "answer does not match the dialog type",
        ));
    }
    Ok(())
}

pub(super) fn payload(paths: &RunPaths, r: &Receipt) -> Result<Vec<u8>, CliError> {
    let fd = dir(paths, false, false)?;
    let bytes = read_private(&fd, &body_name(r.id), r.bytes)?;
    let secret = read_key(&fd)?;
    if bytes.len() != r.bytes || body_digest(&secret, r.target, &bytes)? != r.digest {
        return Err(error("private body differs from its durable intent"));
    }
    Ok(bytes)
}

// Keep room for Claude's 24 KiB exact action and the private turn wrapper.
// A clipped tool payload is not safe to approve.
const CLAUDE_DIALOG_LIMIT: usize = 32 * 1024;

pub(super) fn dialog_detail(paths: &RunPaths, id: Uuid) -> Result<Vec<u8>, CliError> {
    read_private(
        &dir(paths, false, false)?,
        &dialog_name(id),
        CLAUDE_DIALOG_LIMIT + 1,
    )
}

pub(super) fn pending_dialog(
    paths: &RunPaths,
    w: &LockedRun<'_>,
    s: &State,
    dialog: Dialog,
    detail: &[u8],
) -> Result<(), CliError> {
    let limit = match s.attempt()?.candidate.adapter_revision.as_str() {
        delivery::CLAUDE_SDK => CLAUDE_DIALOG_LIMIT,
        delivery::AGY_ACP => super::acp::MAX_DETAIL,
        _ => 4096,
    };
    if detail.len() > limit {
        return Err(error("dialog detail exceeds its bound"));
    }
    // Include a newline so even a notice with empty detail is a private file.
    let mut bytes = detail.to_vec();
    bytes.push(b'\n');
    write_private(
        &dir(paths, false, false)?,
        &dialog_name(dialog.id),
        &bytes,
        false,
    )?;
    s.delivery(paths, w, Fact::Dialog { dialog })
}

/// File removal follows the durable metadata state, never the other way round.
/// Orphan bodies (including a failed queue transaction) have no authority.
fn scrub(paths: &RunPaths, s: &State, closed_here: &BTreeSet<Uuid>) -> Result<(), CliError> {
    let fd = dir(paths, false, false)?;
    let is_needed = |name: &str| {
        if let Some(id) = name
            .strip_prefix("r-")
            .and_then(|v| Uuid::parse_str(v).ok())
        {
            return Some(
                !closed_here.contains(&id)
                    && s.ledger.receipts.get(&id).is_some_and(|r| r.body_available),
            );
        }
        if let Some(id) = name
            .strip_prefix("d-")
            .and_then(|v| Uuid::parse_str(v).ok())
        {
            return Some(s.ledger.dialogs.get(&id).is_some_and(|d| {
                !s.fenced()
                    && s.attempt().is_ok_and(|a| a.epoch == d.epoch)
                    && s.ledger.active_dialog(d)
            }));
        }
        None
    };
    let mut deletion = vec![];
    for entry in std::fs::read_dir(format!("/proc/self/fd/{}", fd.as_raw_fd())).map_err(error)? {
        let entry = entry.map_err(error)?;
        let name = entry.file_name();
        if let Some(name) = name.to_str().filter(|n| is_needed(n) == Some(false)) {
            deletion.push(name.to_owned());
        }
    }
    if !deletion.is_empty() {
        // Catch an ambiguous earlier journal fsync before erasing a body.
        sync_journal(paths)?;
        for name in deletion {
            unlink(&fd, &name)?;
        }
        fd.sync_all().map_err(error)?;
    }
    Ok(())
}

pub(super) fn sync_journal(paths: &RunPaths) -> Result<(), CliError> {
    use std::os::unix::fs::MetadataExt;
    let run = writer_fence::open_directory(&paths.root, 3, false).map_err(error)?;
    let journal =
        writer_fence::open_at(&run, "events.jsonl", libc::O_RDONLY | libc::O_NONBLOCK, 0)?;
    let m = journal.metadata().map_err(error)?;
    if !m.is_file() || m.uid() != uid() || m.nlink() != 1 {
        return Err(error("unsafe journal"));
    }
    journal.sync_all().map_err(error)
}

pub(super) fn maintain(paths: &RunPaths, w: &LockedRun<'_>, s: &State) -> Result<(), CliError> {
    if !s.v2() {
        return Ok(());
    }
    let a = s.attempt()?;
    let now = Timestamp::now();
    let mut closed_here = BTreeSet::new();
    for r in s.ledger.receipts.values() {
        let fenced = r.epoch == a.epoch && s.fenced();
        if fenced
            && r.phase == Phase::Unsent
            && !(r.target == Target::Initial && super::worker::retryable(paths, s))
        {
            s.delivery(paths, w, Fact::Withdraw { id: r.id })?;
            closed_here.insert(r.id);
            continue;
        }
        if fenced && r.phase == Phase::Sending {
            s.delivery(paths, w, Fact::Uncertain { id: r.id })?;
        }
        if r.body_available && r.expired(now) && (r.phase != Phase::Sending || fenced) {
            record(paths, w, &r.epoch, None, Fact::ExpireBody { id: r.id })?;
            closed_here.insert(r.id);
        }
    }
    // The supervisor may exit immediately after this pass. Scrub erasures
    // committed here as well as those already visible in the input snapshot.
    scrub(paths, s, &closed_here)
}

impl State {
    pub(super) fn v2(&self) -> bool {
        self.attempt()
            .is_ok_and(|a| delivery::uses_outbox(&a.candidate.adapter_revision))
    }

    pub(super) fn fenced(&self) -> bool {
        self.cancelled
            || self.chat_closing()
            || self.lost
            || self.attempt().is_ok_and(|a| a.contained)
            || crate::run::controls::stopped(self.status, &self.node)
    }

    pub(super) fn can_deliver(&self) -> bool {
        self.v2()
            && !self.fenced()
            && self.dispatch == Dispatch::Authorized
            && self.attempt().is_ok_and(|a| {
                a.session.is_some() && a.claim.is_some() && !self.ledger.has_uncertain(&a.epoch)
            })
    }

    pub(super) fn delivery(
        &self,
        paths: &RunPaths,
        w: &LockedRun<'_>,
        fact: Fact,
    ) -> Result<(), CliError> {
        let a = self.attempt()?;
        record(
            paths,
            w,
            &a.epoch,
            a.claim.as_ref().map(|c| c.invocation_id),
            fact,
        )
    }
}
