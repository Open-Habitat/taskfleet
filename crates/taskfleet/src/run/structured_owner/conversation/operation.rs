//! Reconcile from the applied metadata journal, never from a resubmitted body
//! or the latest turn outcome. A complete journal cut is required to prove absence.

use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use taskfleet_core::conversation::{Change, Phase, Target as Revision, Transition, TurnOutcome};
use taskfleet_core::structured::{
    delivery::{Phase as DeliveryPhase, Target},
    AttemptEpoch,
};
use taskfleet_core::{Event, LockedRun, PriorEvent, RunPaths};
use uuid::Uuid;

use super::{
    check_pi_binding, compare, emit, live_invocation, parse_target, prior_control,
    require_private_stdout, CONTRACT_VERSION,
};
use crate::error::CliError;
use crate::output::OutputSpec;
use crate::run::structured_owner::{
    admission, error, exact, from_core, locked_inner, outbox, pi, supervisor_spawn, State,
};
use crate::run::ConversationOperation as Verb;

#[cfg(all(test, target_arch = "x86_64"))]
mod tests;

const REPLACEMENT: &str = "supervisor.reattach-requested";
const REPLACED: &str = "supervisor.reattached";

#[derive(Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
struct Replacement {
    target: Revision,
    invocation: Uuid,
}

pub(in crate::run::structured_owner) fn prior_replacement(
    paths: &RunPaths,
    w: &LockedRun<'_>,
    key: &str,
) -> Result<Option<PriorEvent>, CliError> {
    taskfleet_core::find_prior_with_key(w, paths, REPLACEMENT, key).map_err(from_core)
}

fn qualify_target(s: &State, target: &Revision) -> Result<(), CliError> {
    let a = s.attempt()?;
    if s.chat().is_none() || !pi::conversation(&a.candidate) {
        return Err(CliError::user(
            "conversation_contract_unqualified",
            "this operation requires a qualified manual Pi conversation",
        ));
    }
    if target.epoch.run_id != a.epoch.run_id
        || target.epoch.node_id != a.epoch.node_id
        || target.epoch.state_home_digest != a.epoch.state_home_digest
        || target.epoch.generation.is_nil()
        || target.revision == 0
    {
        return Err(CliError::user(
            "invalid_conversation_target",
            "original target must identify this run and state home",
        ));
    }
    Ok(())
}

fn replacement_invocation(
    paths: &RunPaths,
    s: &State,
    expected: &AttemptEpoch,
) -> Result<(Uuid, &'static str), CliError> {
    let a = s.attempt()?;
    let chat = s.chat().ok_or_else(recovery_unavailable)?;
    if &a.epoch != expected || !pi::conversation(&a.candidate) || !s.journal_complete {
        return Err(recovery_unavailable());
    }
    let claim = a
        .claim
        .as_ref()
        .filter(|_| a.unit.is_some())
        .ok_or_else(recovery_unavailable)?;
    if matches!(chat.phase, Phase::Parking) {
        // The owner can park while no supervisor is around. This branch
        // only lets a new supervisor finish proving containment; the old
        // recorded unit cannot launch again and there is no Resume intent.
        return Ok((claim.invocation_id, "parking_supervisor_verified"));
    }
    if !matches!(
        chat.phase,
        Phase::Idle | Phase::Busy { .. } | Phase::Stopping { .. }
    ) || s.lost
        || s.ledger.has_uncertain(&a.epoch)
    {
        return Err(recovery_unavailable());
    }
    check_pi_binding(paths, s)?;
    if !live_invocation(s) {
        return Err(recovery_unavailable());
    }
    Ok((claim.invocation_id, "same_invocation_verified"))
}

fn recovery_unavailable() -> CliError {
    CliError::user("conversation_recovery_unavailable", "supervisor replacement requires the verified live invocation or its recorded parking transition; it cannot start or resume Pi")
}

pub(crate) fn replace_supervisor(
    run: &str,
    target: &str,
    key: &str,
    spec: &OutputSpec,
    warnings: &[String],
) -> Result<(), CliError> {
    require_private_stdout(spec)?;
    let paths = exact(run)?;
    let expected = parse_target(target)?;
    let admission = admission::admit(outbox::root(&paths))?;
    let (seq, replay) = locked_inner(&paths, true, |paths, w, s| {
        qualify_target(&s, &expected)?;
        let key = outbox::client_key(paths, &expected.epoch, key)?;
        if let Some(prior) = prior_replacement(paths, w, &key)? {
            let request: Replacement = serde_json::from_value(prior.data).map_err(error)?;
            if request.target != expected || prior.seq > s.manifest.applied_seq {
                return Err(outbox::key_conflict());
            }
            return Ok((prior.seq, true));
        }
        if s.ledger.lookup(&key).is_some() || prior_control(paths, w, &key)?.is_some() {
            return Err(outbox::key_conflict());
        }
        compare(&s, &expected)?;
        let (invocation, _) = replacement_invocation(paths, &s, &expected.epoch)?;
        if supervisor_spawn::read_live_recorded_pid(paths).is_some() {
            return Err(CliError::user(
                "supervisor_already_running",
                "this run already has a live supervisor",
            ));
        }
        let seq = taskfleet_core::append_and_apply_unlocked(
            w,
            paths,
            REPLACEMENT,
            None,
            Some(&key),
            json!(Replacement {
                target: expected.clone(),
                invocation
            }),
        )
        .map_err(from_core)?;
        Ok((seq, false))
    })?;
    drop(admission);
    if !replay {
        // No manager call under the run lock: the boot receipt is written by
        // the new supervisor under that same lock before it starts observing.
        let _ = supervisor_spawn::spawn_conversation_replacement(&paths, seq);
    }
    lookup(
        run,
        Verb::ReplaceSupervisor,
        target,
        Some(key),
        None,
        spec,
        warnings,
    )
}

pub(crate) fn boot_replacement(paths: &RunPaths, seq: u64, pid: u32) -> Result<(), CliError> {
    locked_inner(paths, true, |paths, w, s| {
        let events = taskfleet_core::read_all_events(&paths.events()).map_err(from_core)?;
        if !complete_cut(paths, &events, s.manifest.applied_seq)
            || events
                .iter()
                .any(|e| e.kind == REPLACED && e.data["recovery_seq"] == seq)
        {
            return Err(recovery_unavailable());
        }
        let request: Replacement = events
            .iter()
            .find(|e| e.seq == seq && e.kind == REPLACEMENT && e.idempotency_key.is_some())
            .ok_or_else(recovery_unavailable)
            .and_then(|e| serde_json::from_value(e.data.clone()).map_err(error))?;
        // Turn and dialog revisions can advance while supervision is absent.
        // Boot gets only the originally authorized epoch/invocation, never a
        // different native owner or a parked/resuming epoch.
        let (invocation, settlement) = replacement_invocation(paths, &s, &request.target.epoch)?;
        if invocation != request.invocation {
            return Err(recovery_unavailable());
        }
        taskfleet_core::append_and_apply_unlocked(
            w,
            paths,
            REPLACED,
            None,
            None,
            json!({"pid":pid,"recovery_seq":seq,"settlement":settlement}),
        )
        .map_err(from_core)?;
        Ok(())
    })
}

pub(in crate::run::structured_owner) fn complete_cut(
    paths: &RunPaths,
    events: &[Event],
    watermark: u64,
) -> bool {
    events.len() as u64 == watermark
        && watermark != 0
        && events
            .iter()
            .enumerate()
            .all(|(i, e)| e.seq == i as u64 + 1 && e.run_id == paths.run_id)
}

pub(crate) fn lookup(
    run: &str,
    verb: Verb,
    target: &str,
    key: Option<&str>,
    dialog: Option<Uuid>,
    spec: &OutputSpec,
    warnings: &[String],
) -> Result<(), CliError> {
    require_private_stdout(spec)?;
    let paths = exact(run)?;
    let original = parse_target(target)?;
    if matches!(verb, Verb::Resume) != key.is_none()
        || matches!(verb, Verb::Reply) != dialog.is_some()
    {
        return Err(CliError::user(
            "invalid_conversation_operation",
            "supply the original key except for resume, and the original dialog ID only for reply",
        ));
    }
    let view = super::super::parent::inspect(&paths, |s| {
        lookup_locked(&paths, &s, verb, &original, key, dialog)
    })?;
    emit(&view, spec, warnings)
}

fn lookup_locked(
    paths: &RunPaths,
    s: &State,
    verb: Verb,
    original: &Revision,
    key: Option<&str>,
    dialog: Option<Uuid>,
) -> Result<Value, CliError> {
    qualify_target(s, original)?;
    let key = key
        .map(|k| outbox::client_key(paths, &original.epoch, k))
        .transpose()?;
    let events = taskfleet_core::read_all_events(&paths.events()).map_err(from_core)?;
    let complete = complete_cut(paths, &events, s.manifest.applied_seq);
    let view = |admission: &str,
                settlement: Option<&str>,
                id: Option<Uuid>,
                seq: Option<u64>,
                generation: Option<Uuid>,
                reason: Option<&str>| {
        json!({"conversation_contract_version":CONTRACT_VERSION,"run_id":paths.run_id,
            "admission":admission,"settlement":settlement,"request_id":id,"receipt_seq":seq,
            "resume_generation":generation,"reason":reason})
    };
    if !complete {
        return Ok(view(
            "uncertain",
            None,
            None,
            None,
            None,
            Some("journal_not_projected"),
        ));
    }
    let input = key.as_deref().and_then(|k| s.ledger.lookup(k));
    let keyed = key.as_deref().and_then(|k| {
        events.iter().find(|e| {
            (e.kind == taskfleet_core::conversation::EVENT || e.kind == REPLACEMENT)
                && e.idempotency_key.as_deref() == Some(k)
        })
    });
    if input.is_some() && keyed.is_some() {
        return Err(outbox::key_conflict());
    }
    let history = Timeline::read(&events)?;
    if let Some(r) = input {
        let target = match (verb, dialog) {
            (Verb::Send, None) => Target::ConversationPrompt {
                revision: original.revision,
            },
            (Verb::Reply, Some(dialog)) => Target::ConversationReply {
                dialog,
                revision: original.revision,
            },
            _ => return Err(outbox::key_conflict()),
        };
        if r.epoch != original.epoch || target != r.target {
            return Err(outbox::key_conflict());
        }
        let (admission, mut settlement) = match r.phase {
            DeliveryPhase::Sending if r.epoch != s.attempt()?.epoch || !live_invocation(s) => {
                ("uncertain", None)
            }
            DeliveryPhase::Unsent | DeliveryPhase::Sending => ("pending", None),
            DeliveryPhase::Accepted => ("accepted", Some("acknowledged")),
            DeliveryPhase::Rejected => ("refused", Some("rejected")),
            DeliveryPhase::Uncertain => ("uncertain", None),
            DeliveryPhase::SentUnconfirmed => ("accepted", Some("sent_without_ack")),
            DeliveryPhase::Withdrawn => ("retired", Some("withdrawn_before_dispatch")),
        };
        if matches!(verb, Verb::Send) {
            if let Some(outcome) = history.turn(r.id) {
                settlement = Some(outcome);
            }
        }
        return Ok(view(admission, settlement, Some(r.id), None, None, None));
    }
    if let Some(ev) = keyed {
        if ev.kind == REPLACEMENT {
            let request: Replacement = serde_json::from_value(ev.data.clone()).map_err(error)?;
            if !matches!(verb, Verb::ReplaceSupervisor) || request.target != *original {
                return Err(outbox::key_conflict());
            }
            let settlement = events
                .iter()
                .find(|e| e.seq > ev.seq && e.kind == REPLACED && e.data["recovery_seq"] == ev.seq)
                .and_then(|e| match e.data["settlement"].as_str() {
                    value @ Some("same_invocation_verified" | "parking_supervisor_verified") => {
                        value
                    }
                    _ => None,
                });
            return Ok(view(
                "accepted",
                settlement,
                None,
                Some(ev.seq),
                None,
                settlement
                    .is_none()
                    .then_some("supervisor_boot_unconfirmed"),
            ));
        }
        let change = history
            .changes
            .iter()
            .find(|(seq, _)| *seq == ev.seq)
            .map(|(_, t)| t)
            .ok_or_else(|| error("missing keyed conversation transition"))?;
        if change.target != *original {
            return Err(outbox::key_conflict());
        }
        let settled = match (verb, &change.change) {
            (Verb::Stop, Change::StopRequested) => history.stop(ev.seq, &original.epoch),
            (Verb::End, Change::EndRequested) => history
                .changes
                .iter()
                .any(|(seq, t)| {
                    *seq > ev.seq && t.target.epoch == original.epoch && t.change == Change::End
                })
                .then_some("ended"),
            _ => return Err(outbox::key_conflict()),
        };
        return Ok(view("accepted", settled, None, Some(ev.seq), None, None));
    }
    if matches!(verb, Verb::Resume) {
        if let Some((seq, generation)) =
            history.changes.iter().find_map(|(seq, t)| match t.change {
                Change::Resume { generation } if t.target == *original => Some((*seq, generation)),
                _ => None,
            })
        {
            let ready = history.changes.iter().any(|(_, t)| {
                t.target.epoch.generation == generation && matches!(t.change, Change::Ready { .. })
            });
            return Ok(view(
                "accepted",
                ready.then_some("bound_session_verified"),
                None,
                Some(seq),
                Some(generation),
                None,
            ));
        }
    }
    Ok(view("not_admitted", None, None, None, None, None))
}

struct Timeline {
    changes: Vec<(u64, Transition)>,
}

impl Timeline {
    fn read(events: &[Event]) -> Result<Self, CliError> {
        let changes = events
            .iter()
            .filter(|e| e.kind == taskfleet_core::conversation::EVENT)
            .map(|e| {
                serde_json::from_value(e.data.clone())
                    .map(|change| (e.seq, change))
                    .map_err(error)
            })
            .collect::<Result<_, _>>()?;
        Ok(Self { changes })
    }

    fn turn(&self, id: Uuid) -> Option<&'static str> {
        let (seq, epoch) = self.changes.iter().find_map(|(seq, t)| match t.change {
            Change::Begin { instruction } if instruction == id => Some((*seq, &t.target.epoch)),
            _ => None,
        })?;
        self.outcome_after(seq, epoch)
    }

    fn stop(&self, seq: u64, epoch: &AttemptEpoch) -> Option<&'static str> {
        self.outcome_after(seq, epoch)
    }

    fn outcome_after(&self, seq: u64, epoch: &AttemptEpoch) -> Option<&'static str> {
        for (_, t) in self.changes.iter().filter(|(s, _)| *s > seq) {
            if t.target.epoch != *epoch {
                break;
            }
            match t.change {
                Change::Finished { outcome } => {
                    return Some(match outcome {
                        TurnOutcome::Completed => "completed",
                        TurnOutcome::Failed => "failed",
                        TurnOutcome::Rejected => "rejected",
                        TurnOutcome::Interrupted => "interrupted",
                    })
                }
                Change::Settled => return Some("settled"),
                // No later native turn can settle the old instruction.
                Change::Begin { .. }
                | Change::EndRequested
                | Change::End
                | Change::ParkRequested
                | Change::Resume { .. } => break,
                _ => (),
            }
        }
        None
    }
}
