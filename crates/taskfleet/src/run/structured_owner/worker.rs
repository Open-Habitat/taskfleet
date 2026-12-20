//! Production Pi preparation. The normal create command owns reservation,
//! publication and parent bookkeeping; no service starts in staging.

use std::{path::Path, time::Duration};

use serde_json::json;
use taskfleet_core::structured::{
    delivery, AttemptCandidate, AttemptChange, AttemptEpoch, StructuredAttempt,
};
use taskfleet_core::{LockedRun, Manifest, Node, NodeId, RunLock, RunPaths};
use uuid::Uuid;

use crate::{error::CliError, run::from_core};

use super::{
    admission, append, direct, error, home_digest, locked, locked_inner, manager, node_id, outbox,
    pi, published_root, read_state, transition, writer_fence, Dispatch, Fact, State, Target,
};

pub(crate) fn preflight_worker(root: &Path) -> Result<(), CliError> {
    writer_fence::preflight(root)?;
    manager::preflight()
}

pub(crate) fn prepare_worker(
    paths: &RunPaths,
    repo: &Path,
    source: Option<&str>,
    branch: &str,
    candidate: AttemptCandidate,
    no_hooks: bool,
    prompt: &[u8],
) -> Result<(), CliError> {
    let root = outbox::root(paths)
        .parent()
        .ok_or_else(|| error("no staging state root"))?;
    let plan = direct::prepare_structured(repo, source, branch, &paths.root, no_hooks)?;
    let epoch = AttemptEpoch {
        state_home_digest: home_digest(root),
        run_id: paths.run_id.clone(),
        node_id: node_id(),
        attempt: 0,
        generation: Uuid::new_v4(),
    };
    let guard = RunLock::acquire_existing(&paths.lock()).map_err(from_core)?;
    let w = &guard.witness();
    let kind = taskfleet_core::read_manifest(paths)
        .map_err(from_core)?
        .kind;
    append(
        paths,
        w,
        "node.created",
        json!({
            "kind": super::super::kind_kebab(kind), "branch": plan.branch,
            "source_branch":plan.source,"worktree_path":plan.checkout,"base_sha":plan.base,
        }),
    )?;
    transition(paths, w, &epoch, AttemptChange::Prepared { candidate })?;
    outbox::stage(paths, w, &epoch, true, prompt)?;
    Ok(())
}

pub(crate) fn emit_create(
    paths: &RunPaths,
    replay: bool,
    supervisor: Option<u32>,
    spec: &crate::output::OutputSpec,
    warnings: &[String],
) -> Result<(), CliError> {
    use crate::output::{self, OutputFormat};
    let mut payload = {
        let _guard = RunLock::acquire_shared(&paths.lock()).map_err(from_core)?;
        let manifest = taskfleet_core::read_manifest(paths).map_err(from_core)?;
        let state = read_state(paths, outbox::root(paths), true)?;
        let initial = state
            .ledger
            .receipts
            .values()
            .filter(|r| r.target == Target::Initial)
            .min_by_key(|r| (r.epoch.attempt, r.queued_at));
        json!({"run_id":paths.run_id,"node_id":state.node.node_id,"dir":paths.root,
            "kind":super::super::kind_kebab(manifest.kind),"lifecycle":"autonomous","transport":"structured",
            "selection":manifest.agent_selection,"branch":state.node.branch,"worktree_path":state.node.worktree_path,
            "supervisor":supervisor,"parent_run_id":manifest.parent_run_id,"parent_node_id":manifest.parent_node_id,
            "idempotent_replay":replay,"status":state.status,"request_id":initial.map(|r| r.id),"delivery":initial.map(|r| r.phase),
        })
    };
    if spec.format == OutputFormat::Text {
        println!(
            "run-id: {}\ntransport: structured (no terminal attachment)",
            paths.run_id
        );
        if supervisor.is_none() && !replay {
            println!(
                "supervisor not confirmed: taskfleet run reattach {}",
                paths.run_id
            );
        }
        output::emit_text_warnings(warnings);
        return Ok(());
    }
    payload["attach"] = json!(super::super::attach::read(paths)?);
    output::emit_envelope(&payload, spec, warnings)
}

fn admitted<'a>(s: &'a State, node: &NodeId) -> Result<&'a StructuredAttempt, CliError> {
    let a = s.attempt()?;
    if node != &a.epoch.node_id || !pi::released(&a.candidate) {
        return Err(CliError::user(
            "structured_transport_inactive",
            "operation requires an admitted Pi worker",
        ));
    }
    Ok(a)
}

/// Must be checked under the same run lock as a report, or under the
/// operation lock that serializes merge with cancel, interrupt and resume.
fn authorize(
    paths: &RunPaths,
    s: &State,
    node: &NodeId,
    allow_contained: bool,
) -> Result<(), CliError> {
    let a = admitted(s, node)?;
    let worker = std::env::var("TASKFLEET_STRUCTURED_WORKER");
    if !s.cancelled && !s.status.is_terminal() && !s.node.status.is_terminal() {
        let token = format!("{}:{}", paths.run_id, a.epoch.generation);
        if worker.as_deref() == Ok(token.as_str())
            && !s.fenced()
            && a.session.is_some()
            && s.dispatch == Dispatch::Authorized
        {
            return Ok(());
        }
        if allow_contained && a.contained {
            let operator = match worker {
                Err(std::env::VarError::NotPresent) => true,
                Ok(ref token) => token.split_once(':').is_some_and(|(id, generation)| {
                    id != paths.run_id.as_str()
                        && super::super::parse_run_id(id).is_ok()
                        && Uuid::parse_str(generation).is_ok()
                }),
                Err(std::env::VarError::NotUnicode(_)) => false,
            };
            if operator {
                return Ok(());
            }
        }
    }
    Err(CliError::user(
        "structured_authority_unverified",
        "requires the active Pi worker or an operator after verified containment",
    ))
}

/// Reject dormant and fixture records before taking a production operation lease.
pub(crate) fn require_worker(
    paths: &RunPaths,
    manifest: &Manifest,
    node: &NodeId,
) -> Result<(), CliError> {
    if manifest.kind != taskfleet_core::Kind::Conversation
        && taskfleet_core::read_node_opt(paths, node)
            .map_err(from_core)?
            .and_then(|n| n.structured_attempt)
            .is_some_and(|a| pi::released(&a.candidate))
    {
        return Ok(());
    }
    super::super::require_terminal_transport(manifest)
}

pub(crate) fn worker_active(paths: &RunPaths, node: &NodeId) -> Result<(), CliError> {
    require_worker(
        paths,
        &taskfleet_core::read_manifest(paths).map_err(from_core)?,
        node,
    )?;
    authorize(
        paths,
        &read_state(paths, published_root(paths)?, false)?,
        node,
        false,
    )
}

pub(crate) fn worker_authority(
    paths: &RunPaths,
    node: &NodeId,
    allow_contained: bool,
) -> Result<(), CliError> {
    locked(paths, |paths, _, s| {
        authorize(paths, &s, node, allow_contained)
    })
}

/// Caller holds the operation and run locks; do not end a round whose
/// initial input has not been accepted by Pi.
pub(crate) fn worker_interruptible(paths: &RunPaths, node: &NodeId) -> Result<(), CliError> {
    let state = read_state(paths, published_root(paths)?, false)?;
    let attempt = admitted(&state, node)?;
    let accepted = state.ledger.receipts.values().any(|r| {
        r.epoch == attempt.epoch
            && r.target == Target::Initial
            && r.phase == delivery::Phase::Accepted
    });
    if attempt.session.is_none() || !accepted || state.fenced() {
        return Err(CliError::user(
            "worker_not_started",
            "wait for Pi to accept this round's input before interrupting",
        ));
    }
    Ok(())
}

pub(crate) fn verify_worker_checkout(paths: &RunPaths, checkout: &str) -> Result<(), CliError> {
    direct::verify_structured(&paths.root, paths.run_id.as_str(), 0, checkout, false)
}

/// A stopped or never-launched attempt can be cancelled synchronously. A
/// live one is fenced first; only the supervisor may publish the terminal
/// status after verifying the exact invocation and descendants are gone.
pub(crate) fn worker_cancel(
    paths: &RunPaths,
    node: &NodeId,
    reason: Option<&str>,
) -> Result<bool, CliError> {
    locked_inner(paths, true, |paths, w, s| {
        let a = admitted(&s, node)?;
        if s.status == taskfleet_core::Status::Cancelled {
            return Ok(true);
        }
        if s.status.is_terminal() || s.node.status.is_terminal() || s.node.pending_merge.is_some() {
            return Err(CliError::user(
                "structured_cancel_unavailable",
                "settlement is already terminal or a merge is pending; inspect the run",
            ));
        }
        if a.contained || a.unit.is_none() {
            if !a.contained {
                transition(
                    paths,
                    w,
                    &a.epoch,
                    AttemptChange::Contained {
                        invocation_id: None,
                    },
                )?;
            }
            let _ =
                taskfleet_core::cancel_run_unlocked(w, paths, s.cancel_note.as_deref().or(reason))
                    .map_err(from_core)?;
            // Withdrawal remains legal after settlement; read the current
            // status so a retryable initial body cannot outlive cancellation.
            let contained = read_state(paths, published_root(paths)?, true)?;
            outbox::maintain(paths, w, &contained)?;
            return Ok(true);
        }
        if !s.cancelled {
            if reason.is_some() || s.cancel_note.is_some() {
                append(
                    paths,
                    w,
                    "node.structured_cancel_note",
                    json!({"generation":a.epoch.generation,"note":reason}),
                )?;
            }
            s.control(paths, w, Fact::Cancelled)?;
        }
        Ok(false)
    })
}

pub(super) fn retryable(paths: &RunPaths, s: &State) -> bool {
    s.attempt()
        .is_ok_and(|a| pi::released(&a.candidate) && a.epoch.attempt == 0)
        && !s.cancelled
        && !s.auth_required
        && !s.finishing()
        && !s.status.is_terminal()
        && taskfleet_core::read_manifest(paths).is_ok_and(|m| m.resident.is_none())
}

/// The round or retry event is the published intent. If the caller dies before the
/// generation or its outbox row lands, finish those writes without rebasing
/// again, minting a new ID, or recopying the private input.
fn finish_resume(paths: &RunPaths, w: &LockedRun<'_>, s: &State) -> Result<(), CliError> {
    let prior = s.attempt()?;
    if s.status.is_terminal() || s.node.status.is_terminal() || !pi::released(&prior.candidate) {
        return Ok(());
    }
    let event = taskfleet_core::read_all_events(&paths.events())
        .map_err(from_core)?
        .into_iter()
        .rev()
        .find(|e| {
            matches!(e.kind.as_str(), "node.resumed" | "node.structured_retry")
                && e.node_id.as_ref() == Some(&node_id())
        });
    let Some(event) = event else {
        return Ok(());
    };
    let (epoch, request): (AttemptEpoch, delivery::Request) =
        serde_json::from_value(event.data["structured_resume"].clone()).map_err(error)?;
    if epoch.attempt < prior.epoch.attempt {
        return Ok(());
    }
    let retry = event.kind == "node.structured_retry";
    if !(epoch.attempt == s.node.retry_attempts
        || (retry && s.node.retry_attempts.checked_add(1) == Some(epoch.attempt)))
        || epoch.run_id != paths.run_id
        || epoch.node_id != node_id()
        || request.target != Target::Initial
    {
        return Err(error(
            "resident resume intent does not match the recorded round",
        ));
    }
    if epoch != prior.epoch {
        if !prior.contained || prior.epoch.attempt.checked_add(1) != Some(epoch.attempt) {
            return Err(error(
                "resident resume cannot replace an uncontained attempt",
            ));
        }
        if retry {
            let old = s
                .ledger
                .receipts
                .values()
                .find(|r| r.epoch == prior.epoch && r.target == Target::Initial)
                .ok_or_else(|| error("retry is missing its original receipt"))?;
            match old.phase {
                delivery::Phase::Unsent => {
                    s.delivery(paths, w, delivery::Fact::Withdraw { id: old.id })?;
                }
                delivery::Phase::Withdrawn => (),
                _ => return Err(error("retry would duplicate possible prior dispatch")),
            }
        }
        transition(
            paths,
            w,
            &epoch,
            AttemptChange::Prepared {
                candidate: prior.candidate.clone(),
            },
        )?;
    }
    if !s.ledger.receipts.contains_key(&request.id) {
        outbox::record(paths, w, &epoch, None, delivery::Fact::Queue { request })?;
    }
    Ok(())
}

pub(super) fn resume_round(
    paths: &RunPaths,
    node: &NodeId,
    key: &str,
    text: &str,
    wait_exit: Duration,
) -> Result<Uuid, CliError> {
    use super::super::{resident, resume};
    use crate::git::repo::Git;
    resident::await_worker_exit(paths, node, wait_exit)?;
    let _admission = admission::admit(outbox::root(paths))?;
    let _operation = resident::ResidentLock::acquire(paths, Duration::from_secs(30))?;
    if let Some(prior) = locked(paths, |paths, w, s| {
        finish_resume(paths, w, &s)?;
        let current = read_state(paths, published_root(paths)?, false)?;
        outbox::replay_message(paths, &current, key, false, text.as_bytes())
    })? {
        return Ok(prior.id);
    }
    let (m, n) = resident::await_worker_exit(paths, node, Duration::ZERO)?;
    locked(paths, |_, _, s| {
        if s.ledger.has_uncertain(&s.attempt()?.epoch) {
            return Err(CliError::user("structured_delivery_uncertain", "a prior round has uncertain delivery; inspect the receipt before starting further work"));
        }
        Ok(())
    })?;
    let a = n
        .structured_attempt
        .as_deref()
        .filter(|a| pi::released(&a.candidate) && a.contained)
        .ok_or_else(|| error("no contained Pi attempt to resume"))?;
    let attempt = a
        .epoch
        .attempt
        .checked_add(1)
        .ok_or_else(|| error("attempt limit reached"))?;
    let checkout = n
        .worktree_path
        .as_deref()
        .ok_or_else(|| error("no resident checkout"))?;
    let source = m
        .source_branch
        .as_deref()
        .ok_or_else(|| error("no source branch"))?;
    let repo = m
        .source_repo
        .as_deref()
        .ok_or_else(|| error("no source repository"))?;
    let branch = n
        .branch
        .as_deref()
        .ok_or_else(|| error("no resident branch"))?;
    pi::verify_release(&a.candidate)?;
    let session = pi::verify_session(paths, checkout)?;
    if a.session.as_ref() != Some(&session) {
        return Err(error("no previously bound Pi session to resume"));
    }
    manager::preflight()?;
    let worktree = Path::new(checkout);
    if !worktree.try_exists().map_err(error)? {
        let g = Git::with_bin(crate::supervise::cleanup::git_bin());
        if n.resident
            .as_deref()
            .is_none_or(|s| s.dormant_since.is_none())
            || g.ref_oid(repo, branch).is_none()
            || !g
                .worktree_registrations(repo)
                .is_some_and(|rows| rows.iter().all(|r| r.path != checkout))
        {
            return Err(error(
                "missing resident checkout is not a recorded idle expiry",
            ));
        }
        resident::git(
            Path::new(repo),
            &[
                "-c",
                "core.hooksPath=/dev/null",
                "worktree",
                "add",
                "--",
                checkout,
                branch,
            ],
        )
        .map_err(error)?;
    }
    direct::verify_structured(&paths.root, paths.run_id.as_str(), 0, checkout, false)?;
    let rebase = resume::rebase_onto_source(worktree, branch, source)?;
    let base = match &rebase {
        resume::RebaseOutcome::Rebased { source_oid }
        | resume::RebaseOutcome::UpToDate { source_oid } => Some(source_oid),
        resume::RebaseOutcome::Conflicts { .. } => {
            return Err(CliError::user(
                "resident_rebase_conflict",
                "resolve the preserved rebase before resuming the structured resident",
            ))
        }
        resume::RebaseOutcome::Skipped { .. } => None,
    };
    locked(paths, |paths, w, s| {
        if s.attempt()?.epoch != a.epoch
            || s.cancelled
            || s.node.pending_merge.is_some()
            || !s.finishing()
        {
            return Err(error("resident changed while preparing next round"));
        }
        let epoch = AttemptEpoch {
            attempt,
            generation: Uuid::new_v4(),
            ..a.epoch.clone()
        };
        let request = outbox::build_next(paths, &epoch, ("client", key), text.as_bytes())?;
        append(
            paths,
            w,
            "node.resumed",
            json!({"attempt":attempt,"message_id":request.id,
            "rebase":rebase,"base_sha":base,"structured_resume":[epoch,request]}),
        )?;
        let post = read_state(paths, published_root(paths)?, false)?;
        finish_resume(paths, w, &post)?;
        outbox::sync_journal(paths)?;
        Ok(request.id)
    })
}

/// The policy loop consumes facts, not an RPC turn result. In particular it
/// cannot roll up a report or permit Git cleanup before containment.
pub(super) fn settle(paths: &RunPaths) -> Result<bool, CliError> {
    use crate::supervise::{cleanup, notify, outcome::TerminalOutcome};
    use taskfleet_core::{ReportOrigin, Status};
    let Some(_operation) = super::super::resident::ResidentLock::try_acquire(paths)? else {
        return Ok(false);
    };
    let git = cleanup::git_bin();
    super::super::merge_recovery::recover_run(paths, &git);
    locked_inner(paths, true, |paths, w, s| finish_resume(paths, w, &s))?;
    let terminal = locked_inner(paths, true, |paths, w, s| {
        let a = s.attempt()?;
        if !a.contained || s.node.pending_merge.is_some() {
            return Ok(None);
        }
        if retryable(paths, &s)
            && (s.lost
                || s.node
                    .worker_exit
                    .is_some_and(taskfleet_core::WorkerExit::is_failure))
        {
            if let Some(initial) = s.ledger.receipts.values().find(|r| {
                r.epoch == a.epoch
                    && r.target == Target::Initial
                    && r.phase == delivery::Phase::Unsent
                    && r.body_available
            }) {
                let prompt = outbox::payload(paths, initial)?;
                let epoch = AttemptEpoch {
                    attempt: 1,
                    generation: Uuid::new_v4(),
                    ..a.epoch.clone()
                };
                let request = outbox::build_next(
                    paths,
                    &epoch,
                    ("launch", &epoch.generation.to_string()),
                    &prompt,
                )?;
                append(
                    paths,
                    w,
                    "node.structured_retry",
                    json!({"structured_resume":[epoch,request]}),
                )?;
                let s = read_state(paths, published_root(paths)?, false)?;
                finish_resume(paths, w, &s)?;
                return Ok(None);
            }
        }
        if s.cancelled && !s.status.is_terminal() {
            let _ = taskfleet_core::cancel_run_unlocked(w, paths, s.cancel_note.as_deref())
                .map_err(from_core)?;
        } else if !s.node.status.is_terminal() {
            if s.finishing() {
                return Ok(None);
            }
            let reason = match s.node.worker_exit {
                _ if s.auth_required => "sign-in-required",
                Some(exit) if exit.is_failure() => "worker-exited",
                Some(_) => return Ok(None), // clean exit without a report needs attention
                None if s.node.first_death_at.is_none() => {
                    append(paths, w, "node.death_observed", json!({}))?;
                    return Ok(None);
                }
                None if s.node.first_death_at.is_some_and(|at| {
                    let grace = jiff::SignedDuration::try_from(crate::supervise::death_grace())
                        .unwrap_or(jiff::SignedDuration::MAX);
                    at.checked_add(grace).unwrap_or(jiff::Timestamp::MAX) > jiff::Timestamp::now()
                }) =>
                {
                    return Ok(None)
                }
                None => "agent-died",
            };
            let mut report = json!({"success": false, "reason":reason});
            if s.auth_required {
                report["summary"] = json!("The configured Pi model is unavailable. Check the native model configuration and sign in through the product's Settings before creating a new run.");
            }
            ReportOrigin::Supervisor.stamp(&mut report);
            append(paths, w, "node.report", report)?;
        }
        let mut m = taskfleet_core::read_manifest(paths).map_err(from_core)?;
        let n = taskfleet_core::read_node(paths, &node_id()).map_err(from_core)?;
        if !m.status.is_terminal() && n.status.is_terminal() {
            taskfleet_core::append_and_apply_unlocked(
                w,
                paths,
                "run.status",
                None,
                None,
                json!({"status": super::super::status_kebab(n.status)}),
            )
            .map_err(from_core)?;
            m.status = n.status;
        }
        Ok(m.status.is_terminal().then_some((m, n)))
    })?;
    let Some((m, n)) = terminal else {
        return Ok(false);
    };
    if !notify::maybe_fire(
        paths,
        paths.run_id.as_str(),
        m.notify_cmd.as_deref(),
        m.status,
        super::super::kind_kebab(m.kind),
        &m.title,
    ) {
        return Ok(false);
    }
    let prior = taskfleet_core::read_all_events(&paths.events()).map_err(from_core)?;
    if prior
        .iter()
        .any(|e| e.kind == "cleanup.structured_finished")
    {
        return Ok(true);
    }
    let merged =
        m.status == Status::Done && TerminalOutcome::classify(&n) == Some(TerminalOutcome::Merged);
    let result = if merged {
        cleanup_merged(paths, &m, &n, &git)
    } else {
        Err("report or cancellation did not authorize a merge")
    };
    if let Err(reason) = result {
        taskfleet_core::append_and_apply_event(
            paths,
            "cleanup.branch_preserved",
            Some(&node_id()),
            Some("structured-preserved"),
            json!({"reason":reason}),
        )
        .map_err(from_core)?;
    }
    taskfleet_core::append_and_apply_event(
        paths,
        "cleanup.structured_finished",
        Some(&node_id()),
        Some("structured-cleanup"),
        json!({"preserved":result.is_err()}),
    )
    .map_err(from_core)?;
    Ok(true)
}

fn cleanup_merged(paths: &RunPaths, m: &Manifest, n: &Node, git: &str) -> Result<(), &'static str> {
    use crate::git::repo::Git;
    use taskfleet_core::ReportOrigin;
    let repo = m.source_repo.as_deref().ok_or("no source repository")?;
    let source = m.source_branch.as_deref().ok_or("no source branch")?;
    let branch = n.branch.as_deref().ok_or("no worker branch")?;
    let checkout = n.worktree_path.as_deref().ok_or("no worker checkout")?;
    let Some(ReportOrigin::RunMerge {
        integrated_oid: Some(oid),
        ..
    }) = n.last_report.as_ref().and_then(ReportOrigin::from_report)
    else {
        return Err("no integrated OID in the merge report");
    };
    let branch_ref = format!("refs/heads/{branch}");
    let source_ref = format!("refs/heads/{source}");
    let g = Git::with_bin(git).local_only();
    if source == branch || !g.is_ancestor(repo, &oid, &source_ref) {
        return Err("the recorded merge OID is not integrated into the source branch");
    }
    let exists = Path::new(checkout)
        .try_exists()
        .map_err(|_| "checkout presence unknown")?;
    let branch_available = g.ref_oid(repo, branch).as_deref() == Some(&oid);
    if !branch_available && (exists || g.branch_exists(repo, branch) != Some(false)) {
        return Err("branch no longer matches the OID recorded by the merge");
    }
    pi::verify_session(paths, checkout).map_err(|_| "native session unavailable")?;
    if exists {
        direct::verify_structured(&paths.root, paths.run_id.as_str(), 0, checkout, false)
            .map_err(|_| "prepared checkout registration no longer matches")?;
        crate::supervise::cleanup::remove_landed_resident_worktree(paths, n, "", git)?;
    }
    if !g.worktree_registrations(repo).is_some_and(|rows| {
        rows.iter()
            .all(|r| r.path != checkout && r.branch.as_deref() != Some(branch))
    }) {
        return Err("worker branch or path still has a registered checkout");
    }
    if branch_available && g.branch_delete_oid(repo, &branch_ref, &oid).is_some() {
        return Err("worker ref changed before cleanup");
    }
    Ok(())
}
