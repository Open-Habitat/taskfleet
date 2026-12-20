//! Journal-only delivery authority. A request can be claimed once, never
//! returned to the queue. Persisted keys span attempts; send authority does not.

use std::collections::BTreeMap;
use std::time::Duration;

use jiff::Timestamp;
use serde::{Deserialize, Serialize};
use uuid::Uuid;

use super::AttemptEpoch;

#[cfg(test)]
#[path = "delivery_tests.rs"]
mod tests;

/// Journal event kind for the delivery fold.
pub const EVENT: &str = "attempt.delivery";
/// Distinct from v1 so older schema-5 binaries cannot launch or reattach it.
/// The older reducer rejects this event rather than dropping a safety field.
pub const FIXTURE: &str = "owner-fixture-v2";
/// Pi 1.10 RPC protocol fixture; not a production compatibility admission.
pub const PI_RPC: &str = "pi-rpc-v1";
/// Codex app-server 0.156.1 fixture; not a production compatibility admission.
pub const CODEX_RPC: &str = "codex-app-server-v1";
/// Pinned Antigravity Agent Client Protocol conversation adapter.
pub const AGY_ACP: &str = "agy-acp-v1";
/// Claude Agent SDK permission helper fixture; not a production admission.
pub const CLAUDE_SDK: &str = "claude-agent-sdk-v1";

/// Adapters that use the one-use delivery journal instead of the legacy fixture input.
pub fn uses_outbox(revision: &str) -> bool {
    matches!(
        revision,
        FIXTURE | PI_RPC | CODEX_RPC | CLAUDE_SDK | AGY_ACP
    )
}
/// Per-request private body limit; separate count limits bound total intake.
pub const MAX_BODY: usize = 32 * 1024;
/// When unresolved bodies become eligible for erasure (not resubmission).
pub const RETAIN: Duration = Duration::from_hours(7 * 24);
const MAX_INPUTS: usize = 16;
const MAX_DIALOGS: usize = 8;

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
/// Logical destination of the payload, bound into its digest.
pub enum Target {
    /// First instruction of the attempt.
    Initial,
    /// An ordinary message.
    Message,
    /// Follow-up after current work, not a steer.
    FollowUp,
    /// A new person-driven instruction at the observed idle revision.
    ConversationPrompt {
        /// Exact conversation revision observed by the caller.
        revision: u64,
    },
    /// A decision on the exact observed conversation dialog.
    ConversationReply {
        /// Taskfleet's opaque dialog identity.
        dialog: Uuid,
        /// Exact action revision observed by the caller.
        revision: u64,
    },
    /// A control reply to a particular dialog.
    Reply {
        /// Taskfleet's opaque dialog identity.
        dialog: Uuid,
    },
}

impl Target {
    /// The private dialog addressed by either kind of reply.
    #[must_use]
    pub const fn dialog(self) -> Option<Uuid> {
        match self {
            Self::Reply { dialog } | Self::ConversationReply { dialog, .. } => Some(dialog),
            _ => None,
        }
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
/// Expected answer type; prompt text and choice labels are private bodies.
pub enum Answer {
    /// JSON boolean.
    Confirm,
    /// JSON string.
    Text,
    /// JSON object mapping question IDs to answer strings; the private
    /// method-specific detail binds keys and choices.
    Questions,
    /// Zero-based index of an offered choice.
    Select {
        /// Number of offered choices.
        choices: u16,
    },
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
/// Delivery receipt, not a worker outcome or evidence of execution.
pub enum Phase {
    /// Queued with no possible submission yet.
    Unsent,
    /// A one-use write claim was recorded.
    Sending,
    /// A correlated positive native receipt was recorded.
    Accepted,
    /// The peer definitively refused the request.
    Rejected,
    /// The full reply was written to a protocol with no reply receipt.
    SentUnconfirmed,
    /// May have been submitted; never reclaim.
    Uncertain,
    /// Cancelled before dispatch.
    Withdrawn,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
/// Journal metadata committed after a private body is durable.
pub struct Request {
    /// Stable Taskfleet request ID.
    pub id: Uuid,
    /// Keyed scope and caller key fingerprint.
    pub key: String,
    /// Keyed kind, destination and body fingerprint.
    pub digest: String,
    /// Private body size.
    pub bytes: usize,
    /// Logical payload destination.
    pub target: Target,
}

/// Metadata-only receipt; fingerprints are deliberately not serialized.
#[derive(Clone, Debug, Serialize)]
pub struct Receipt {
    /// Attempt this request was routed to.
    pub epoch: AttemptEpoch,
    /// Original key fingerprint for lookup.
    #[serde(skip)]
    pub key: String,
    /// Original body fingerprint for validation.
    #[serde(skip)]
    pub digest: String,
    /// Stable Taskfleet request ID.
    pub id: Uuid,
    /// Original private body size.
    pub bytes: usize,
    /// Logical destination.
    pub target: Target,
    /// Evidence of what happened to the delivery.
    pub phase: Phase,
    /// Native correlation identity, fixed at claim.
    pub native: Option<Uuid>,
    /// Queue intent's journal time.
    pub queued_at: Timestamp,
    /// Whether metadata still retains the private body (not a file probe).
    pub body_available: bool,
}

impl Receipt {
    /// Whether the body has reached its retention deadline.
    pub fn expired(&self, now: Timestamp) -> bool {
        self.queued_at
            .checked_add(RETAIN)
            .is_ok_and(|deadline| now >= deadline)
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
/// Correlation and schema for one native decision, without its detail.
pub struct Dialog {
    /// Taskfleet's opaque dialog ID.
    pub id: Uuid,
    /// Native correlation ID.
    pub native: Uuid,
    /// Accepted answer type.
    pub answer: Answer,
    /// Deadline fixed when observed.
    pub deadline: Timestamp,
}

#[derive(Debug)]
/// Folded dialog state; the first queued reply owns its close.
pub struct PendingDialog {
    /// Attempt that asked.
    pub epoch: AttemptEpoch,
    /// Native correlation and schema.
    pub dialog: Dialog,
    /// Stable request ID of the winning reply, if any.
    pub reply: Option<Uuid>,
    /// Whether the deadline closure was recorded.
    pub expired: bool,
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
/// Delivery event envelope: binds the operation to an exact attempt and owner.
pub struct Entry {
    /// Attempt namespace.
    pub epoch: AttemptEpoch,
    /// Invocation for operations on a claimed attempt.
    pub invocation_id: Option<Uuid>,
    /// Sanitized journal fact.
    pub fact: Fact,
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(tag = "delivery", rename_all = "snake_case", deny_unknown_fields)]
/// Metadata transitions. No text from either byte stream belongs here.
pub enum Fact {
    /// Private body and queue intent committed.
    Queue {
        /// Request identity and fingerprints.
        request: Request,
    },
    /// One-use claim before the first byte.
    Claim {
        /// Taskfleet request ID.
        id: Uuid,
        /// Native correlation ID.
        native: Uuid,
    },
    /// Correlated positive receipt or definitive refusal.
    Ack {
        /// Taskfleet request ID.
        id: Uuid,
        /// Matching native correlation ID.
        native: Uuid,
        /// Native decision, not a successful outcome.
        accepted: bool,
    },
    /// Confirm only a complete write of a native reply that has no acknowledgement.
    SentUnconfirmed {
        /// Taskfleet request ID.
        id: Uuid,
    },
    /// The write may have happened but receipt is unknown.
    Uncertain {
        /// Taskfleet request ID.
        id: Uuid,
    },
    /// Explicit cancellation of an unsent request.
    Withdraw {
        /// Taskfleet request ID.
        id: Uuid,
    },
    /// Body retention elapsed without erasing identity or permitting replay.
    ExpireBody {
        /// Taskfleet request ID.
        id: Uuid,
    },
    /// A native dialog was observed.
    Dialog {
        /// Typed, redacted dialog metadata.
        dialog: Dialog,
    },
    /// A conversation stop withdrew the dialog without granting permission.
    DismissDialog {
        /// Taskfleet dialog ID.
        id: Uuid,
    },
    /// Deadline passed; the attempt cannot assume consent.
    ExpireDialog {
        /// Taskfleet dialog ID.
        id: Uuid,
    },
}

#[derive(Default)]
/// In-memory fold of delivery metadata, rebuilt from the journal under lock.
pub struct Ledger {
    /// Receipts indexed by Taskfleet request ID.
    pub receipts: BTreeMap<Uuid, Receipt>,
    /// Decisions indexed by Taskfleet dialog ID.
    pub dialogs: BTreeMap<Uuid, PendingDialog>,
    keys: BTreeMap<String, Uuid>,
    order: Vec<Uuid>,
}

impl Ledger {
    /// Lookup uses a keyed fingerprint scoped across launch generations.
    pub fn lookup(&self, key: &str) -> Option<&Receipt> {
        self.keys.get(key).and_then(|id| self.receipts.get(id))
    }

    /// Unsent bodies in journal order, addressed to the given attempt.
    pub fn queued<'a>(&'a self, epoch: &'a AttemptEpoch) -> impl Iterator<Item = &'a Receipt> + 'a {
        self.order
            .iter()
            .map(|id| &self.receipts[id])
            .filter(move |r| r.epoch == *epoch && r.phase == Phase::Unsent && r.body_available)
    }

    /// Whether the dialog still needs a native decision or deadline closure.
    pub fn active_dialog(&self, d: &PendingDialog) -> bool {
        !d.expired
            && d.reply.is_none_or(|id| {
                !matches!(
                    self.receipts[&id].phase,
                    Phase::Accepted | Phase::Rejected | Phase::SentUnconfirmed
                )
            })
    }

    /// Includes uncertainty left by a prior generation of the same node.
    pub fn has_uncertain(&self, epoch: &AttemptEpoch) -> bool {
        self.receipts.values().any(|r| {
            r.epoch.run_id == epoch.run_id
                && r.epoch.node_id == epoch.node_id
                && (r.phase == Phase::Uncertain || (r.epoch != *epoch && r.phase == Phase::Sending))
        })
    }

    fn initial(&self, epoch: &AttemptEpoch) -> Option<&Receipt> {
        self.receipts
            .values()
            .find(|r| r.epoch == *epoch && r.target == Target::Initial)
    }

    /// Whether initial input has crossed the possible-submission boundary.
    pub fn began(&self, epoch: &AttemptEpoch) -> bool {
        self.initial(epoch).is_some_and(|r| r.native.is_some())
            || self.receipts.values().any(|r| {
                r.epoch == *epoch
                    && r.native.is_some()
                    && matches!(r.target, Target::ConversationPrompt { .. })
            })
    }

    /// Validate destination, capacity and dialog deadline at queue time.
    pub fn can_queue(
        &self,
        epoch: &AttemptEpoch,
        target: Target,
        bytes: usize,
        now: Timestamp,
    ) -> bool {
        if !(1..=MAX_BODY).contains(&bytes) {
            return false;
        }
        match target {
            Target::Initial => self.initial(epoch).is_none(),
            Target::Message | Target::FollowUp => {
                self.queued(epoch)
                    .filter(|r| matches!(r.target, Target::Message | Target::FollowUp))
                    .count()
                    < MAX_INPUTS
            }
            Target::ConversationPrompt { .. } => !self
                .queued(epoch)
                .any(|r| matches!(r.target, Target::ConversationPrompt { .. })),
            Target::Reply { dialog } | Target::ConversationReply { dialog, .. } => {
                self.dialogs.get(&dialog).is_some_and(|d| {
                    d.epoch == *epoch && !d.expired && d.reply.is_none() && now < d.dialog.deadline
                })
            }
        }
    }

    /// Check causal constraints before claiming the one-use send.
    pub fn can_claim(&self, r: &Receipt, now: Timestamp) -> bool {
        if r.phase != Phase::Unsent
            || !r.body_available
            || r.expired(now)
            || self.has_uncertain(&r.epoch)
        {
            return false;
        }
        match r.target {
            Target::Reply { dialog } | Target::ConversationReply { dialog, .. } => self
                .dialogs
                .get(&dialog)
                .is_some_and(|d| d.reply == Some(r.id) && !d.expired && now < d.dialog.deadline),
            Target::Initial
            | Target::Message
            | Target::FollowUp
            | Target::ConversationPrompt { .. } => {
                (matches!(
                    r.target,
                    Target::Initial | Target::ConversationPrompt { .. }
                ) || self
                    .initial(&r.epoch)
                    .is_some_and(|initial| initial.phase == Phase::Accepted))
                    && !self
                        .dialogs
                        .values()
                        .any(|d| d.epoch == r.epoch && self.active_dialog(d))
                    && !self
                        .receipts
                        .values()
                        .any(|other| other.epoch == r.epoch && other.phase == Phase::Sending)
            }
        }
    }

    fn receipt(&mut self, epoch: &AttemptEpoch, id: Uuid) -> Result<&mut Receipt, &'static str> {
        self.receipts
            .get_mut(&id)
            .filter(|r| &r.epoch == epoch)
            .ok_or("unknown or stale request")
    }

    /// Local causal validation also used when replaying the strict prefix.
    /// The reducer separately checks the live run, claim and cancel fence.
    pub fn apply(&mut self, entry: Entry, now: Timestamp) -> Result<(), &'static str> {
        let Entry { epoch, fact, .. } = entry;
        match fact {
            Fact::Queue { request: r } => {
                let hash = |s: &str| {
                    s.len() == 64
                        && s.bytes()
                            .all(|b| b.is_ascii_hexdigit() && !b.is_ascii_uppercase())
                };
                if r.id.is_nil()
                    || self.receipts.contains_key(&r.id)
                    || self.keys.contains_key(&r.key)
                    || !hash(&r.key)
                    || !hash(&r.digest)
                    || !self.can_queue(&epoch, r.target, r.bytes, now)
                {
                    return Err("invalid, duplicate or blocked request");
                }
                if let Some(dialog) = r.target.dialog() {
                    self.dialogs.get_mut(&dialog).unwrap().reply = Some(r.id);
                }
                self.order.push(r.id);
                self.keys.insert(r.key.clone(), r.id);
                self.receipts.insert(
                    r.id,
                    Receipt {
                        epoch,
                        key: r.key,
                        digest: r.digest,
                        id: r.id,
                        bytes: r.bytes,
                        target: r.target,
                        phase: Phase::Unsent,
                        native: None,
                        queued_at: now,
                        body_available: true,
                    },
                );
            }
            Fact::Claim { id, native } => {
                let r = self
                    .receipts
                    .get(&id)
                    .filter(|r| r.epoch == epoch)
                    .ok_or("unknown or stale request")?;
                if native.is_nil()
                    || !self.can_claim(r, now)
                    || self
                        .receipts
                        .values()
                        .any(|r| r.epoch == epoch && r.native == Some(native))
                {
                    return Err("blocked or repeated dispatch claim");
                }
                let r = self.receipt(&epoch, id)?;
                r.native = Some(native);
                r.phase = Phase::Sending;
            }
            Fact::Ack {
                id,
                native,
                accepted,
            } => {
                let r = self.receipt(&epoch, id)?;
                if !matches!(r.phase, Phase::Sending | Phase::Uncertain) || r.native != Some(native)
                {
                    return Err("uncorrelated or repeated acknowledgement");
                }
                r.phase = if accepted {
                    Phase::Accepted
                } else {
                    Phase::Rejected
                };
                r.body_available = false;
            }
            Fact::SentUnconfirmed { id } => {
                let r = self.receipt(&epoch, id)?;
                if r.phase != Phase::Sending || r.target.dialog().is_none() {
                    return Err("unconfirmed reply has no in-flight write");
                }
                r.phase = Phase::SentUnconfirmed;
                // No later native receipt can resolve this write-only
                // protocol operation. Keep its identity, not the answer.
                r.body_available = false;
            }
            Fact::Uncertain { id } => {
                let r = self.receipt(&epoch, id)?;
                if r.phase != Phase::Sending {
                    return Err("request has no unresolved claim");
                }
                r.phase = Phase::Uncertain;
            }
            Fact::Withdraw { id } => {
                let r = self.receipt(&epoch, id)?;
                if r.phase != Phase::Unsent {
                    return Err("cannot withdraw a claimed request");
                }
                r.phase = Phase::Withdrawn;
                r.body_available = false;
                if let Target::ConversationReply { dialog, .. } = r.target {
                    // No bytes were claimed. Policy may have withdrawn a
                    // pending grant; the same native dialog may still be denied.
                    let pending = self.dialogs.get_mut(&dialog).ok_or("unknown dialog")?;
                    if pending.reply != Some(id) {
                        return Err("reply does not own dialog closure");
                    }
                    pending.reply = None;
                }
            }
            Fact::ExpireBody { id } => {
                let r = self.receipt(&epoch, id)?;
                if !r.body_available || !r.expired(now) || r.phase == Phase::Sending {
                    return Err("request body is not eligible for expiry");
                }
                r.body_available = false;
            }
            Fact::Dialog { dialog } => {
                if dialog.id.is_nil()
                    || dialog.native.is_nil()
                    || self.dialogs.contains_key(&dialog.id)
                    || self
                        .dialogs
                        .values()
                        .any(|d| d.epoch == epoch && d.dialog.native == dialog.native)
                    || !self.began(&epoch)
                    || dialog.deadline <= now
                    || matches!(dialog.answer, Answer::Select { choices: 0 | 257.. })
                    || self
                        .dialogs
                        .values()
                        .filter(|d| d.epoch == epoch && self.active_dialog(d))
                        .count()
                        >= MAX_DIALOGS
                {
                    return Err("invalid or overflowing dialog");
                }
                self.dialogs.insert(
                    dialog.id,
                    PendingDialog {
                        epoch,
                        dialog,
                        reply: None,
                        expired: false,
                    },
                );
            }
            Fact::DismissDialog { id } => {
                let d = self
                    .dialogs
                    .get_mut(&id)
                    .filter(|d| d.epoch == epoch && !d.expired)
                    .ok_or("unknown or stale dialog")?;
                d.expired = true;
            }
            Fact::ExpireDialog { id } => {
                let d = self
                    .dialogs
                    .get(&id)
                    .filter(|d| d.epoch == epoch)
                    .ok_or("unknown or stale dialog")?;
                if !self.active_dialog(d) || now < d.dialog.deadline {
                    return Err("dialog is not eligible for expiry");
                }
                self.dialogs.get_mut(&id).unwrap().expired = true;
            }
        }
        Ok(())
    }
}
