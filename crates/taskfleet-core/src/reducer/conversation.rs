//! Pure fold; filesystem admission runs only before a new append, not replay.

use super::{corrupt, require_envelope_node_id, ProjectionOp};
use crate::conversation::{self, Change, Phase, Transition};
use crate::structured::{AttemptChange, AttemptTransition};
use crate::{read_manifest, read_node, Event, Kind, Node, Result, RunPaths, Status};

pub(super) fn guard(paths: &RunPaths, ev: &Event) -> Result<()> {
    if !matches!(
        ev.kind.as_str(),
        "node.created"
            | conversation::EVENT
            | crate::structured::ATTEMPT_TRANSITION
            | crate::structured::ATTEMPT_CONTROL
            | crate::structured::delivery::EVENT
            | "node.structured_auth_required"
            | "worker.exited"
            | "supervisor.started"
            | "supervisor.exited"
            | "supervisor.reattach-requested"
            | "supervisor.reattached"
    ) {
        return Err(corrupt(
            &paths.events(),
            ev,
            "event has no authority on a borrowed workspace conversation",
        ));
    }
    Ok(())
}

pub(super) fn creation(
    paths: &RunPaths,
    ev: &Event,
) -> Result<Option<Box<conversation::Conversation>>> {
    let d = &ev.data;
    if d.get("kind").and_then(serde_json::Value::as_str) != Some("conversation") {
        if d.get("borrowed_workspace").is_some() {
            return Err(corrupt(
                &paths.events(),
                ev,
                "borrowed workspace requires conversation purpose",
            ));
        }
        return Ok(None);
    }
    let fail = |reason| corrupt(&paths.events(), ev, reason);
    if ev.node_id.is_some()
        || d.get("lifecycle").and_then(serde_json::Value::as_str) != Some("interactive")
        || d.get("transport").and_then(serde_json::Value::as_str) != Some("structured")
        || d.get("no_parent").and_then(serde_json::Value::as_bool) != Some(true)
        || d.as_object().is_none_or(|obj| {
            obj.keys().any(|key| {
                !matches!(
                    key.as_str(),
                    "kind"
                        | "title"
                        | "lifecycle"
                        | "transport"
                        | "no_parent"
                        | "borrowed_workspace"
                        | "agent_selection"
                        | "harness"
                )
            })
        })
    {
        return Err(fail(
            "conversation cannot carry worker, parent, Git or terminal placement data",
        ));
    }
    let workspace: conversation::BorrowedWorkspace =
        super::optional_value(&paths.events(), ev, d, "borrowed_workspace")?
            .filter(conversation::BorrowedWorkspace::valid)
            .ok_or_else(|| fail("conversation requires a borrowed workspace identity"))?;
    Ok(Some(Box::new(conversation::Conversation {
        workspace,
        binding: None,
        phase: Phase::Starting,
        revision: ev.seq,
        last_outcome: None,
    })))
}

pub(super) fn check_attempt(
    paths: &RunPaths,
    ev: &Event,
    state: &conversation::Conversation,
    node: &Node,
    transition: &AttemptTransition,
) -> Result<()> {
    let valid = match &transition.change {
        AttemptChange::Prepared { candidate } => match (&state.phase, &state.binding) {
            (Phase::Starting, None) => node.structured_attempt.is_none(),
            (Phase::Resuming { generation }, Some(binding)) => {
                *generation == transition.epoch.generation
                    && binding.harness == candidate.harness
                    && node.structured_attempt.as_deref().is_some_and(|prior| {
                        use crate::structured::{
                            PI_CONVERSATION_CHECKOUT_TRUST, PI_CONVERSATION_EXPECTED_TRUST,
                        };
                        let reviewed = |trust| {
                            matches!(
                                trust,
                                PI_CONVERSATION_EXPECTED_TRUST | PI_CONVERSATION_CHECKOUT_TRUST
                            )
                        };
                        // A new epoch cannot silently discard or replace the
                        // reviewed tuple or its checkout-aware dispatch fence.
                        (!reviewed(prior.candidate.trust_policy.as_str())
                            && !reviewed(candidate.trust_policy.as_str()))
                            || prior.candidate == *candidate
                    })
            }
            _ => false,
        },
        AttemptChange::SessionBound { session, .. } => state
            .binding
            .as_ref()
            .is_none_or(|bound| bound.session == *session),
        _ => true,
    };
    if !valid {
        return Err(corrupt(
            &paths.events(),
            ev,
            "attempt does not match conversation reservation or native session",
        ));
    }
    Ok(())
}

pub(super) fn reduce(paths: &RunPaths, ev: &Event) -> Result<Vec<ProjectionOp>> {
    let path = paths.events();
    let fail = |reason| corrupt(&path, ev, reason);
    let mut m = read_manifest(paths)?;
    let state = m
        .conversation
        .as_mut()
        .filter(|_| m.kind == Kind::Conversation && !m.status.is_terminal())
        .ok_or_else(|| fail("not a live conversation"))?;
    let id = require_envelope_node_id(&path, ev)?;
    let node = read_node(paths, &id)?;
    let a = node
        .structured_attempt
        .as_deref()
        .ok_or_else(|| fail("no conversation epoch"))?;
    let Transition { target, change } = serde_json::from_value(ev.data.clone())
        .map_err(|_| fail("invalid conversation transition"))?;
    if target.epoch != a.epoch || id != a.epoch.node_id {
        return Err(fail("stale conversation epoch"));
    }
    if state.revision == ev.seq {
        // Manifest projection made it to disk, but the watermark did not.
        return Ok(vec![]);
    }
    if target.revision != state.revision {
        return Err(fail("stale conversation revision"));
    }
    let live = !a.contained && node.worker_exit.is_none() && a.session.is_some();
    state.phase = match (change, &state.phase) {
        (Change::Bind { binding }, Phase::Starting)
            if live
                && state.binding.is_none()
                && binding.valid()
                && binding.harness == a.candidate.harness
                && Some(&binding.session) == a.session.as_ref() =>
        {
            state.binding = Some(binding);
            Phase::Idle
        }
        (Change::Ready { binding }, Phase::Resuming { generation })
            if live
                && *generation == a.epoch.generation
                && state.binding.as_ref() == Some(&binding)
                && Some(&binding.session) == a.session.as_ref() =>
        {
            Phase::Idle
        }
        (Change::Begin { instruction }, Phase::Idle) if live && !instruction.is_nil() => {
            Phase::Busy {
                instruction,
                turn: None,
                dialog: None,
            }
        }
        (
            Change::Turn { turn },
            Phase::Busy {
                instruction,
                dialog: None,
                ..
            },
        ) if live && conversation::label(&turn, 1024) => Phase::Busy {
            instruction: *instruction,
            turn: Some(turn),
            dialog: None,
        },
        (
            Change::Dialog { dialog },
            Phase::Busy {
                instruction,
                turn,
                dialog: current,
            },
        ) if live
            && turn.is_some()
            && conversation::label(&dialog.request, 1024)
            && dialog.expires_at > ev.ts
            && current.as_ref().is_none_or(|old| old == &dialog) =>
        {
            Phase::Busy {
                instruction: *instruction,
                turn: turn.clone(),
                dialog: Some(dialog),
            }
        }
        (
            Change::CloseDialog { request },
            Phase::Busy {
                instruction,
                turn,
                dialog: Some(current),
            },
        ) if live && request == current.request && ev.ts < current.expires_at => Phase::Busy {
            instruction: *instruction,
            turn: turn.clone(),
            dialog: None,
        },
        (
            Change::ExpireDialog,
            Phase::Busy {
                instruction,
                turn,
                dialog: Some(current),
            },
        ) if ev.ts >= current.expires_at => Phase::Busy {
            instruction: *instruction,
            turn: turn.clone(),
            dialog: None,
        },
        (
            Change::Finished { outcome },
            Phase::Busy { dialog: None, .. } | Phase::Stopping { .. },
        ) if live => {
            state.last_outcome = Some(outcome);
            Phase::Idle
        }
        (Change::Settled, Phase::Busy { dialog: None, .. } | Phase::Stopping { .. }) if live => {
            Phase::Idle
        }
        (Change::StopRequested, Phase::Busy { instruction, .. }) if live => Phase::Stopping {
            instruction: *instruction,
        },
        (Change::EndRequested, phase) if !matches!(phase, Phase::Ending | Phase::Ended) => {
            Phase::Ending
        }
        (Change::End, Phase::Ending) if a.contained => Phase::Ended,
        (Change::ParkRequested, Phase::Idle)
            if live && a.candidate.capabilities.iter().any(|c| c == "resume") =>
        {
            Phase::Parking
        }
        (Change::Park, Phase::Parking) if a.contained => Phase::Parked,
        (Change::Resume { generation }, Phase::Parked)
            if a.contained
                && state.binding.is_some()
                && !generation.is_nil()
                && generation != a.epoch.generation
                && a.epoch.attempt.checked_add(1).is_some() =>
        {
            Phase::Resuming { generation }
        }
        _ => return Err(fail("conversation transition lacks prerequisite evidence")),
    };
    state.revision = ev.seq;
    m.status = if state.phase == Phase::Ended {
        Status::Cancelled
    } else {
        Status::Running
    };
    m.updated_at = ev.ts;
    let mut ops = Vec::new();
    if m.status == Status::Cancelled || node.status == Status::Pending && state.binding.is_some() {
        let mut node = node;
        node.status = m.status;
        ops.push(ProjectionOp::Node(node));
    }
    ops.push(ProjectionOp::Manifest(m));
    Ok(ops)
}
