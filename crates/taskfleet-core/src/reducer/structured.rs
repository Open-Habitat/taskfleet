//! Step-one state machine. Only internal launch/exit facts are admitted on this
//! transport until the owner and epoch-bound command entry points are wired.

use super::{corrupt, optional_value, require_envelope_node_id, ProjectionOp};
use crate::structured::delivery;
use crate::structured::{
    AttemptCandidate, AttemptChange, AttemptEpoch, AttemptTransition, OwnerObservation,
    ProcessBirth, StructuredAttempt, StructuredExit, WorkerTransport, ATTEMPT_TRANSITION,
};
use crate::{read_manifest_opt, read_node_opt, Event, Node, Result, RunPaths};

pub(super) fn guard_transport(paths: &RunPaths, ev: &Event) -> Result<()> {
    // Bootstrap and node creation validate their own transport fields. The
    // two attempt producers below validate the exact epoch before folding.
    if matches!(
        ev.kind.as_str(),
        "run.created"
            | "node.created"
            | ATTEMPT_TRANSITION
            | "worker.exited"
            | "supervisor.started"
            | "supervisor.exited"
            | "supervisor.reattach-requested"
            | "supervisor.reattached"
    ) {
        return Ok(());
    }
    if let Some(m) = read_manifest_opt(paths)? {
        if m.kind == crate::Kind::Conversation {
            return super::conversation::guard(paths, ev);
        }
        if m.transport == WorkerTransport::Structured
            && !matches!(
                ev.kind.as_str(),
                crate::structured::ATTEMPT_CONTROL | delivery::EVENT
            )
        {
            // Public event injection remains forbidden on this transport. These
            // facts come from the dedicated commands and the run supervisor.
            let known = read_node_opt(
                paths,
                &crate::NodeId::parse_str("n-0001").expect("default node"),
            )?
            .and_then(|n| n.structured_attempt)
            .is_some_and(|a| {
                a.candidate.adapter_revision == delivery::PI_RPC
                    && a.candidate.trust_policy == crate::structured::PI_WORKER_TRUST
            });
            if !known
                || !matches!(
                    ev.kind.as_str(),
                    "run.status"
                        | "node.status"
                        | "node.report"
                        | "run.notified"
                        | "run.round_notified"
                        | "node.round_reported"
                        | "node.resumed"
                        | "node.structured_retry"
                        | "node.structured_auth_required"
                        | "node.structured_cancel_note"
                        | "node.round_landed"
                        | "node.resident_dormant"
                        | "node.resident_attention"
                        | "node.asked"
                        | "node.answered"
                        | "node.ask_escalated"
                        | "node.ask_timed_out"
                        | "merge.started"
                        | "merge.aborted"
                        | "merge.native_prepared"
                        | "cleanup.structured_finished"
                        | "cleanup.branch_preserved"
                        | "node.death_observed"
                )
            {
                return Err(corrupt(
                    &paths.events(),
                    ev,
                    "event has no authority on this structured transport",
                ));
            }
        }
    }
    Ok(())
}

fn digest(text: &str) -> bool {
    text.len() == 64
        && text
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

fn label(text: &str) -> bool {
    !text.trim().is_empty() && !text.chars().any(char::is_control)
}

fn candidate_valid(candidate: &AttemptCandidate) -> bool {
    std::path::Path::new(&candidate.executable).is_absolute()
        && digest(&candidate.executable_digest)
        && [
            &candidate.executable,
            &candidate.harness,
            &candidate.version,
            &candidate.adapter_revision,
            &candidate.model,
            &candidate.trust_policy,
        ]
        .into_iter()
        .chain(&candidate.settings_sources)
        .chain(&candidate.capabilities)
        .all(|text| label(text))
}

fn birth_valid(birth: &ProcessBirth) -> bool {
    birth.pid > 0 && i32::try_from(birth.pid).is_ok() && birth.start_ticks > 0
}

fn epoch_matches(a: &StructuredAttempt, epoch: &AttemptEpoch) -> bool {
    a.epoch == *epoch
}

fn observe(a: &mut StructuredAttempt, observation: &OwnerObservation) -> bool {
    if a.contained
        || a.claim.as_ref().map(|claim| claim.invocation_id) != Some(observation.invocation_id)
        || a.owner_seq.checked_add(1) != Some(observation.seq)
    {
        return false;
    }
    a.owner_seq = observation.seq;
    true
}

fn prepare(node: &mut Node, epoch: AttemptEpoch, candidate: AttemptCandidate, seq: u64) -> bool {
    let next = match node.structured_attempt.as_deref() {
        None => Some(0),
        Some(prior)
            if prior.contained
                && prior.epoch.state_home_digest == epoch.state_home_digest
                && prior.epoch.generation != epoch.generation =>
        {
            prior.epoch.attempt.checked_add(1)
        }
        Some(_) => None,
    };
    if next != Some(epoch.attempt) || !candidate_valid(&candidate) {
        return false;
    }
    node.retry_attempts = epoch.attempt;
    node.worker_exit = None;
    node.structured_attempt = Some(Box::new(StructuredAttempt {
        epoch,
        candidate,
        unit: None,
        claim: None,
        child: None,
        session: None,
        owner_seq: 0,
        contained: false,
        last_event_seq: seq,
    }));
    true
}

fn advance(a: &mut StructuredAttempt, change: AttemptChange, exited: bool) -> bool {
    if a.contained {
        return false;
    }
    match change {
        AttemptChange::LaunchRequested { unit } if a.unit.is_none() && label(&unit) => {
            a.unit = Some(unit);
        }
        AttemptChange::Claimed { unit, claim }
            if a.unit.as_ref() == Some(&unit)
                && a.claim.is_none()
                && !claim.invocation_id.is_nil()
                && !claim.boot_id.is_nil()
                && birth_valid(&claim.owner) =>
        {
            a.claim = Some(claim);
        }
        AttemptChange::ChildRegistered { observation, child }
            if a.child.is_none()
                && birth_valid(&child)
                && a.claim
                    .as_ref()
                    .is_some_and(|claim| claim.owner.pid != child.pid)
                && observe(a, &observation) =>
        {
            a.child = Some(child);
        }
        AttemptChange::SessionBound {
            observation,
            session,
        } if a.child.is_some()
            && !exited
            && a.session.is_none()
            && label(&session.session_id)
            && label(&session.resume_handle)
            && observe(a, &observation) =>
        {
            a.session = Some(session);
        }
        AttemptChange::Observed {
            observation,
            activity,
        } if a.session.is_some()
            && !exited
            && activity_allowed(&a.candidate.adapter_revision, activity)
            && observe(a, &observation) => {}
        AttemptChange::Contained { invocation_id }
            if invocation_id == a.claim.as_ref().map(|claim| claim.invocation_id) =>
        {
            a.contained = true;
        }
        _ => return false,
    }
    true
}

fn activity_allowed(revision: &str, activity: crate::structured::FixtureActivity) -> bool {
    use crate::structured::FixtureActivity::{
        CodexErrorCleared, CodexModelError, CodexRateLimit, CodexThreadUsage, PiErrorCleared,
        PiModelError, PiRateLimit, PiUsage, ToolFinished, ToolStarted,
    };
    match activity {
        ToolStarted | ToolFinished => true,
        PiRateLimit | PiModelError | PiErrorCleared | PiUsage { .. } => {
            revision == delivery::PI_RPC
        }
        CodexRateLimit | CodexModelError | CodexErrorCleared | CodexThreadUsage { .. } => {
            revision == delivery::CODEX_RPC
        }
    }
}

// These facts remain in the journal. Keeping them out of schema-5 projections
// also prevents a dormant schema-5 binary from erasing a release fence.
pub(super) fn reduce_control(paths: &RunPaths, ev: &Event) -> Result<Vec<ProjectionOp>> {
    use crate::structured::{AttemptControl, AttemptControlFact};
    let path = paths.events();
    let fail = |reason| corrupt(&path, ev, reason);
    let id = require_envelope_node_id(&path, ev)?;
    if !read_manifest_opt(paths)?
        .is_some_and(|m| m.transport == WorkerTransport::Structured && !m.status.is_terminal())
    {
        return Err(fail("no live structured run"));
    }
    let control: AttemptControl =
        serde_json::from_value(ev.data.clone()).map_err(|_| fail("invalid attempt control"))?;
    let node = read_node_opt(paths, &id)?.ok_or_else(|| fail("no structured node"))?;
    let a = node
        .structured_attempt
        .as_deref()
        .filter(|a| a.epoch == control.epoch && !a.contained)
        .ok_or_else(|| fail("stale attempt control"))?;
    if control.invocation_id != a.claim.as_ref().map(|c| c.invocation_id) {
        return Err(fail("attempt control has the wrong invocation"));
    }
    let mut scoped = false;
    let mut authorized = false;
    let mut sending = false;
    let mut cancelled = false;
    let mut lost = false;
    let mut disconnected = false;
    // During replay the event being validated (and possibly later rows) is
    // already on disk. Only its strict prefix may decide this transition.
    for prior in crate::read_all_events(&paths.checked_events()?)? {
        if prior.seq >= ev.seq || prior.kind != crate::structured::ATTEMPT_CONTROL {
            continue;
        }
        let prior: AttemptControl = serde_json::from_value(prior.data)
            .map_err(|_| fail("invalid prior attempt control"))?;
        if prior.epoch != control.epoch {
            continue;
        }
        match prior.fact {
            AttemptControlFact::Scope { .. } => scoped = true,
            AttemptControlFact::Authorize => authorized = true,
            AttemptControlFact::Sending => sending = true,
            AttemptControlFact::Cancelled => cancelled = true,
            AttemptControlFact::TransportLost => lost = true,
            AttemptControlFact::ReconnectUnverified => disconnected = true,
            AttemptControlFact::Reconnected => disconnected = false,
        }
    }
    let may_send = scoped
        && a.session.is_some()
        && node.worker_exit.is_none()
        && !cancelled
        && !lost
        && !sending;
    match control.fact {
        AttemptControlFact::Scope { cgroup }
            if !scoped
                && a.claim.is_some()
                && a.child.is_none()
                && cgroup.starts_with('/')
                && label(&cgroup) => {}
        AttemptControlFact::Authorize if may_send && !authorized => {}
        AttemptControlFact::Sending
            if may_send && authorized && !delivery::uses_outbox(&a.candidate.adapter_revision) => {}
        AttemptControlFact::Cancelled if !cancelled => {}
        AttemptControlFact::TransportLost if !lost && a.child.is_some() => {}
        AttemptControlFact::ReconnectUnverified if !disconnected => {}
        AttemptControlFact::Reconnected if disconnected => {}
        _ => {
            return Err(fail(
                "attempt control lacks prerequisite evidence or repeats a committed fact",
            ))
        }
    }
    Ok(vec![])
}

pub(super) fn reduce_delivery(paths: &RunPaths, ev: &Event) -> Result<Vec<ProjectionOp>> {
    use crate::structured::{AttemptControl, AttemptControlFact};
    use delivery::{Fact, Target};
    let path = paths.events();
    let fail = |reason| corrupt(&path, ev, reason);
    let id = require_envelope_node_id(&path, ev)?;
    let manifest = read_manifest_opt(paths)?
        .filter(|m| m.transport == WorkerTransport::Structured)
        .ok_or_else(|| fail("no structured run"))?;
    let entry: delivery::Entry =
        serde_json::from_value(ev.data.clone()).map_err(|_| fail("invalid delivery metadata"))?;
    let node = read_node_opt(paths, &id)?.ok_or_else(|| fail("no structured node"))?;
    let a = node
        .structured_attempt
        .as_deref()
        .ok_or_else(|| fail("no structured attempt"))?;
    let mut ledger = delivery::Ledger::default();
    let mut authorized = false;
    let mut fenced = false;
    for prior in crate::read_all_events(&paths.checked_events()?)? {
        if prior.seq >= ev.seq || prior.node_id.as_ref() != Some(&id) {
            continue;
        }
        match prior.kind.as_str() {
            delivery::EVENT => ledger
                .apply(
                    serde_json::from_value(prior.data)
                        .map_err(|_| fail("invalid prior delivery"))?,
                    prior.ts,
                )
                .map_err(fail)?,
            crate::structured::ATTEMPT_CONTROL => {
                let c: AttemptControl = serde_json::from_value(prior.data)
                    .map_err(|_| fail("invalid prior control"))?;
                if c.epoch != a.epoch {
                    continue;
                }
                match c.fact {
                    AttemptControlFact::Authorize => authorized = true,
                    AttemptControlFact::Cancelled | AttemptControlFact::TransportLost => {
                        fenced = true;
                    }
                    _ => (),
                }
            }
            _ => (),
        }
    }
    // Historical body expiry has no send authority, even after advancement.
    if !matches!(entry.fact, Fact::ExpireBody { .. }) {
        if a.epoch != entry.epoch
            || !delivery::uses_outbox(&a.candidate.adapter_revision)
            || entry.invocation_id != a.claim.as_ref().map(|c| c.invocation_id)
        {
            return Err(fail("stale delivery epoch or invocation"));
        }
        let round_closed = node
            .resident
            .as_deref()
            .and_then(crate::ResidentState::open_round)
            .is_some_and(|round| round.attempt == a.epoch.attempt);
        let live = !a.contained
            && !round_closed
            && node.worker_exit.is_none()
            && !fenced
            && !manifest.status.is_terminal()
            && !node.status.is_terminal();
        let ready = live && authorized && a.session.is_some() && a.claim.is_some();
        use crate::conversation::Phase as Chat;
        let chat = manifest.conversation.as_deref();
        let matches_chat_target = |target| match (chat, target) {
            (Some(c), Target::ConversationPrompt { revision }) => {
                c.revision == revision && c.phase == Chat::Idle
            }
            (Some(c), Target::ConversationReply { dialog, revision }) => {
                c.revision == revision
                    && matches!(&c.phase, Chat::Busy { dialog: Some(d), .. } if d.request == dialog.to_string())
            }
            (None, Target::ConversationPrompt { .. } | Target::ConversationReply { .. })
            | (Some(_), _) => false,
            (None, _) => true,
        };
        match &entry.fact {
            Fact::Queue { request }
                if chat.is_none() && request.target == Target::Initial && live && a.unit.is_none() => {}
            Fact::Queue { request }
                if request.target != Target::Initial
                    && ready
                    && matches_chat_target(request.target)
                    && !ledger.has_uncertain(&a.epoch) => {}
            Fact::Claim { id, .. } if ready
                && ledger.receipts.get(id).is_some_and(|r| matches_chat_target(r.target)) => {}
            Fact::Dialog { dialog } if ready && chat.is_none_or(|c| {
                matches!(&c.phase, Chat::Busy { dialog: Some(d), .. } if d.request == dialog.id.to_string())
            }) => {}
            Fact::DismissDialog { .. } if ready && chat.is_some_and(|c| matches!(c.phase, Chat::Stopping { .. })) => {}
            Fact::Ack { .. } | Fact::ExpireDialog { .. } if ready => {}
            Fact::SentUnconfirmed { .. }
                if ready
                    && matches!(
                        a.candidate.adapter_revision.as_str(),
                        delivery::PI_RPC | delivery::CODEX_RPC | delivery::CLAUDE_SDK
                    ) => {}
            Fact::Uncertain { .. } if !live || chat.is_some_and(|c| c.phase == Chat::Ending) => {}
            Fact::Withdraw { .. } => {}
            _ => return Err(fail("delivery is outside its authorization fence")),
        }
    }
    ledger.apply(entry, ev.ts).map_err(fail)?;
    Ok(vec![])
}

pub(super) fn reduce_transition(paths: &RunPaths, ev: &Event) -> Result<Vec<ProjectionOp>> {
    let path = paths.events();
    let fail = |reason| corrupt(&path, ev, reason);
    let node_id = require_envelope_node_id(&path, ev)?;
    let manifest = read_manifest_opt(paths)?
        .filter(|m| m.transport == WorkerTransport::Structured && !m.status.is_terminal())
        .ok_or_else(|| fail("no live structured run"))?;
    let transition: AttemptTransition = serde_json::from_value(ev.data.clone())
        .map_err(|error| corrupt(&path, ev, &format!("invalid attempt transition: {error}")))?;
    let mut node = read_node_opt(paths, &node_id)?
        .filter(|n| {
            !n.status.is_terminal()
                || (matches!(transition.change, AttemptChange::Contained { .. })
                    && n.structured_attempt.as_deref().is_some_and(|a| {
                        a.candidate.trust_policy == crate::structured::PI_WORKER_TRUST
                    }))
        })
        .ok_or_else(|| fail("no live structured node"))?;
    let epoch = &transition.epoch;
    if epoch.run_id != manifest.run_id
        || epoch.node_id != node_id
        || !digest(&epoch.state_home_digest)
        || epoch.generation.is_nil()
    {
        return Err(fail("invalid attempt epoch"));
    }
    if node
        .structured_attempt
        .as_ref()
        .is_some_and(|a| a.last_event_seq == ev.seq)
    {
        // Node projection made it to disk, but the manifest watermark didn't.
        return Ok(vec![]);
    }
    if let Some(state) = manifest.conversation.as_deref() {
        super::conversation::check_attempt(paths, ev, state, &node, &transition)?;
    }
    let AttemptTransition { epoch, change } = transition;
    let valid = match change {
        AttemptChange::Prepared { candidate } => prepare(&mut node, epoch, candidate, ev.seq),
        change => {
            let a = node
                .structured_attempt
                .as_deref_mut()
                .filter(|a| epoch_matches(a, &epoch))
                .ok_or_else(|| fail("stale attempt epoch"))?;
            if !advance(a, change, node.worker_exit.is_some()) {
                return Err(fail("conflicting or out-of-order attempt transition"));
            }
            a.last_event_seq = ev.seq;
            true
        }
    };
    if !valid {
        return Err(fail(
            "invalid candidate, conflicting generation or exhausted attempt counter",
        ));
    }
    node.updated_at = ev.ts;
    Ok(vec![ProjectionOp::Node(node)])
}

/// Fence `worker.exited` before the legacy first-write-wins guard. Returns
/// false only when replaying the exact event whose projection already landed.
pub(super) fn apply_exit_epoch(
    paths: &RunPaths,
    ev: &Event,
    node: &mut Node,
    attempt: u32,
) -> Result<bool> {
    let path = paths.events();
    let structured =
        read_manifest_opt(paths)?.is_some_and(|m| m.transport == WorkerTransport::Structured);
    if !structured {
        if ev.data.get("structured_exit").is_some() {
            return Err(corrupt(&path, ev, "structured exit on a terminal run"));
        }
        return Ok(true);
    }
    let fail = |reason| corrupt(&path, ev, reason);
    if ev.data.get("attempt").and_then(serde_json::Value::as_u64) != Some(u64::from(attempt)) {
        return Err(fail("structured exit requires an explicit attempt counter"));
    }
    let exit: StructuredExit = optional_value(&path, ev, &ev.data, "structured_exit")?
        .ok_or_else(|| fail("structured exit requires epoch and owner observation"))?;
    let a = node
        .structured_attempt
        .as_deref_mut()
        .filter(|a| {
            epoch_matches(a, &exit.epoch)
                && a.epoch.attempt == attempt
                && node.retry_attempts == attempt
        })
        .ok_or_else(|| fail("stale exit epoch"))?;
    if a.last_event_seq == ev.seq {
        return Ok(false);
    }
    if a.child.is_none() || node.worker_exit.is_some() || !observe(a, &exit.observation) {
        return Err(fail("conflicting or out-of-order structured exit"));
    }
    a.last_event_seq = ev.seq;
    Ok(true)
}
