//! Metadata-only structured read model. Fold only the committed journal prefix
//! under the same lock as the manifest and node, never reading private bodies
//! on a show/list/wait path. These views confer no writer or teardown authority.

use jiff::Timestamp;
use serde::Serialize;
use taskfleet_core::structured::{
    delivery::{self, Answer, Ledger, PendingDialog, Phase},
    AttemptControl, AttemptControlFact, ATTEMPT_CONTROL,
};
use taskfleet_core::{Manifest, Node, ResidentState, RunPaths, Status};
use uuid::Uuid;

#[derive(Clone, Debug, Serialize)]
pub(super) struct DialogView {
    pub id: Uuid,
    pub node_id: String,
    pub attempt: u32,
    pub generation: Uuid,
    pub answer: Answer,
    pub deadline: Timestamp,
}

impl From<&PendingDialog> for DialogView {
    fn from(d: &PendingDialog) -> Self {
        Self {
            id: d.dialog.id,
            node_id: d.epoch.node_id.to_string(),
            attempt: d.epoch.attempt,
            generation: d.epoch.generation,
            answer: d.dialog.answer,
            deadline: d.dialog.deadline,
        }
    }
}

#[derive(Clone, Debug, Serialize)]
pub(super) struct ControlView {
    transport: &'static str,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub pending_dialog: Option<DialogView>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    other_pending_dialogs: Vec<DialogView>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    unresolved_delivery: Vec<Uuid>,
    pub transport_lost: bool,
    pub reconnect_unverified: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    capabilities: Option<serde_json::Value>,
}

impl ControlView {
    pub(super) fn wake_error(&self) -> Option<&'static str> {
        if self.transport_lost {
            Some("transport_lost")
        } else if self.reconnect_unverified {
            Some("reconnect_unverified")
        } else {
            None
        }
    }

    pub(super) fn close_dialogs(&mut self) {
        self.pending_dialog = None;
        self.other_pending_dialogs.clear();
        self.reconnect_unverified = false;
    }

    pub(super) fn print(&self, run: &str) {
        for d in self
            .pending_dialog
            .iter()
            .chain(&self.other_pending_dialogs)
        {
            println!(
                "  native dialog {}: taskfleet run dialog {run} {}",
                d.id, d.id
            );
        }
        for id in &self.unresolved_delivery {
            println!("  unresolved delivery: taskfleet run receipt {run} {id}");
        }
        if self.transport_lost {
            println!("  structured transport lost; inspect delivery receipts before taking recovery action");
        } else if self.reconnect_unverified {
            println!("  structured reconnect unverified: taskfleet run reattach {run}");
        }
    }
}

pub(super) fn stopped(status: Status, node: &Node) -> bool {
    status.is_terminal()
        || node.status.is_terminal()
        || node.worker_exit.is_some()
        || node
            .resident
            .as_deref()
            .and_then(ResidentState::open_round)
            .is_some_and(|round| round.attempt == node.retry_attempts)
}

pub(super) fn view(
    paths: &RunPaths,
    m: &Manifest,
    node: Option<&Node>,
    now: Timestamp,
) -> taskfleet_core::Result<Option<ControlView>> {
    if m.transport.is_terminal() {
        return Ok(None);
    }
    let mut view = ControlView {
        transport: "structured",
        pending_dialog: None,
        other_pending_dialogs: vec![],
        unresolved_delivery: vec![],
        transport_lost: false,
        reconnect_unverified: false,
        capabilities: None,
    };
    let Some((n, a)) = node.and_then(|n| Some((n, n.structured_attempt.as_deref()?))) else {
        return Ok(Some(view));
    };
    #[cfg(target_os = "linux")]
    {
        view.capabilities = super::structured_owner::conversation::effective(m, paths, a)?;
    }
    let mut ledger = Ledger::default();
    let mut cancelled = false;
    let invocation = a.claim.as_ref().map(|c| c.invocation_id);
    for ev in taskfleet_core::read_all_events(&paths.events())? {
        if ev.seq > m.applied_seq || ev.node_id.as_ref() != Some(&n.node_id) {
            continue;
        }
        match ev.kind.as_str() {
            delivery::EVENT => {
                let entry: delivery::Entry = serde_json::from_value(ev.data)?;
                ledger.apply(entry, ev.ts).map_err(|reason| {
                    taskfleet_core::Error::CorruptEventLog {
                        path: paths.events(),
                        reason: reason.into(),
                    }
                })?;
            }
            ATTEMPT_CONTROL => {
                let c: AttemptControl = serde_json::from_value(ev.data)?;
                if c.epoch != a.epoch
                    || (c.invocation_id != invocation && c.invocation_id.is_some())
                {
                    continue;
                }
                match c.fact {
                    AttemptControlFact::Cancelled => cancelled = true,
                    AttemptControlFact::TransportLost => view.transport_lost = true,
                    AttemptControlFact::ReconnectUnverified => view.reconnect_unverified = true,
                    AttemptControlFact::Reconnected => view.reconnect_unverified = false,
                    _ => (),
                }
            }
            _ => (),
        }
    }
    use taskfleet_core::conversation::Phase as Chat;
    if m.conversation.as_ref().is_some_and(|c| {
        (a.contained || n.worker_exit.is_some())
            && !matches!(
                c.phase,
                Chat::Parking | Chat::Parked | Chat::Resuming { .. } | Chat::Ending | Chat::Ended
            )
    }) {
        view.transport_lost = true;
    }
    let closed = stopped(m.status, n) || a.contained || cancelled || view.transport_lost;
    if closed {
        view.reconnect_unverified = false;
    } else {
        let mut dialogs: Vec<_> = ledger
            .dialogs
            .values()
            .filter(|d| {
                d.epoch == a.epoch && !d.expired && d.reply.is_none() && now < d.dialog.deadline
                    && m.conversation.as_ref().is_none_or(|c| matches!(&c.phase, Chat::Busy { dialog: Some(current), .. } if current.request == d.dialog.id.to_string()))
            })
            .map(DialogView::from)
            .collect();
        dialogs.sort_by_key(|d| (d.deadline, d.id));
        let mut dialogs = dialogs.into_iter();
        view.pending_dialog = dialogs.next();
        view.other_pending_dialogs = dialogs.collect();
    }
    view.unresolved_delivery = ledger
        .receipts
        .values()
        .filter(|r| {
            r.phase == Phase::Uncertain
                || (r.phase == Phase::Sending && (closed || r.epoch != a.epoch))
        })
        .map(|r| r.id)
        .collect();
    Ok(Some(view))
}
