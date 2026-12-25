//! `run merge` — own the full merge lifecycle of one worktree run.
//!
//! Closes the spawn → work → merge → cleanup loop end-to-end inside
//! Taskfleet (issue `bundle-worktree-merge`). Before this verb the
//! merge half lived in an external `/worktree-merge` bash skill, which
//! had no knowledge of the run: it merged, but never submitted a terminal
//! `node.report`, so the supervisor kept polling and (for interactive
//! kinds) never tore the window down. `run merge` does both halves in one
//! call:
//!
//!   1. **Merge mechanics** — resolve exact registered worktrees, serialize in
//!      the shared git directory, then rebase and fast-forward through Git
//!      subprocesses. The fast-forward happens in the worktree that has the
//!      source branch checked out, letting Git preserve unrelated local changes.
//!      With no checkout, it is an atomic compare-and-swap of
//!      `refs/heads/<source>` alone (issue `merge-unchecked-source`). Only the
//!      supervisor tears down worktrees and windows (state-integrity invariant #5).
//!   2. **Terminal report** — on a clean merge, append a `node.report`
//!      with `via: "explicit-merge"`. That flag is the signal the
//!      supervisor's cleanup gate checks to extend teardown to
//!      *interactive* kinds: a user who runs `run merge` is done with the
//!      review window, so it may close (see supervise/cleanup.rs).
//!   3. **Ensure the supervisor tears down.** The supervisor is the SOLE
//!      teardown actor (state-integrity invariant #5); `run merge` never reclaims
//!      resources itself. Once its `via: "explicit-merge"` report is appended, the
//!      taskfleet-core reducer ADOPTS it — even against a node an earlier watchdog
//!      `agent-died` false positive already terminalized (issue
//!      `reducer-adopt-explicit-merge`) — so the cleanup gate sees the merge marker
//!      on every path and warrants teardown. The one path with no LIVE supervisor
//!      is exactly that swallowed case: the watchdog terminal rolled the run up and
//!      its supervisor exited before the merge. [`ensure_report_consumer`]
//!      reattaches one there (reattaching on a terminal-but-teardown-warranted run
//!      when the reducer freshly adopted the report), so the reattached supervisor
//!      runs the same `cleanup_terminal_nodes` and exits. This replaced the inline
//!      worktree/branch reclaim shipped for `merge-skips-teardown` /
//!      `agent-died-merge-no-teardown-interactive`, restoring single-owner teardown.
//!
//! Native merges retain an exact post-rebase tip as optional read evidence:
//! `merge.native_prepared` is fsynced by the before-ref-move callback under the
//! Git merge lock/source fence, then copied into the successful report's typed
//! `origin.integrated_oid`. Prepared evidence alone is not a landing verdict.
//! Recovery binds it to the immutable transaction and verifies Git ancestry;
//! caller-owned settlement keeps its separate intent-bound `merge.rebased` path.
//!
//! On a merge failure (conflicts, dirty tree, lock timeout) the report is
//! NOT submitted — the node stays live so the agent can recover (e.g.
//! `/complex-rebase`) and re-run `run merge`. A live worker's rebase conflict
//! is left in its checkout for it to resolve; `run salvage` has no worker to
//! hand the conflict to, so it aborts the rebase it started instead
//! ([`OnRebaseConflict`]).

use std::borrow::Cow;
use std::collections::HashSet;
use std::io::Read as _;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::{Duration, Instant};

use jiff::Timestamp;
use serde::Serialize;
use serde_json::{json, Value};

use taskfleet_core::report::sanitize_report_advisory;
use taskfleet_core::{
    append_and_apply_event, read_all_events, read_manifest_opt, read_node_opt, AdvisoryWarning,
    MergeTxn, Node, NodeId, RunLock,
};

use crate::run::{merge_recovery, writer_fence};
use crate::supervise::cleanup::git_bin;
use taskfleet_core::schema::{
    AgentOwner, CallerMergeLink, CallerSettlementIntent, SettlementOperation,
};

use crate::error::{CliError, ExitKind};
use crate::git::repo::Git;
use crate::output::{self, OutputFormat, OutputSpec};
use crate::run::dto::SupervisorView;
use crate::run::{from_core, parse_node_id, reattach, require_nonempty, run_paths_from_cli_arg};
use crate::supervise::cleanup;

/// Default reporting node for a single-worker run. Every worktree kind
/// `run merge` targets has exactly one node.
const DEFAULT_NODE_ID: &str = "n-0001";

/// Cap on `--report-file` size, mirroring `node report`'s 1 MiB bound.
const MAX_REPORT_BYTES: u64 = 1024 * 1024;

pub struct Args<'a> {
    pub run_id: String,
    /// Override the merge target branch. Falls back to the manifest's
    /// `source_branch`, then registered main/master checkout discovery.
    pub source: Option<String>,
    /// Reporting node id; defaults to `n-0001`.
    pub node_id: Option<String>,
    /// Optional §7.3 report payload to submit on a clean merge. When set,
    /// `run merge` stamps it with `via: "explicit-merge"` and submits it —
    /// so an autonomous kind can carry its rich `discussion_items` /
    /// `spinoff_proposals` / `wrap_up_recommendations` in the SAME call
    /// that merges. When absent, a minimal `{success, summary, via}` report
    /// is submitted (enough for a simple spinoff).
    pub report_file: Option<PathBuf>,
    pub settlement_key: Option<String>,
    pub actor: Option<String>,
    pub dry_run: bool,
    pub spec: &'a OutputSpec,
    pub warnings: &'a [String],
}

#[derive(Serialize)]
struct MergePayload<'a> {
    run_id: &'a str,
    node_id: &'a str,
    branch: &'a str,
    /// The resolved merge target.
    #[serde(skip_serializing_if = "Option::is_none")]
    source: Option<&'a str>,
    merged: bool,
    /// `node.report` seq, when a terminal report was appended.
    #[serde(skip_serializing_if = "Option::is_none")]
    report_seq: Option<u64>,
    /// Outcome of ensuring a live consumer for the terminal report — the
    /// machine-readable companion to any `warnings` entry, so an agent reads a
    /// `state` instead of regex-parsing prose. Present on a real merge, absent
    /// on `--dry-run`. Additive (no `schema_version` bump).
    #[serde(skip_serializing_if = "Option::is_none")]
    supervisor: Option<ConsumerOutcome>,
    /// Advisory report fields/elements the lenient sanitizer dropped rather than
    /// block the merge (issue `merge-report-schema-lenience`). Omitted when empty
    /// so a clean report's envelope is byte-identical to before.
    #[serde(skip_serializing_if = "<[_]>::is_empty")]
    report_advisory_warnings: &'a [AdvisoryWarning],
    #[serde(skip_serializing_if = "Option::is_none")]
    dry_run: Option<bool>,
}

/// Machine-readable result of [`ensure_report_consumer`]: what state the run's
/// per-run supervisor was left in after the terminal report was appended. The
/// non-silent counterpart to the merge `warnings`.
#[derive(Serialize, Clone)]
#[serde(tag = "state", rename_all = "kebab-case")]
pub(crate) enum ConsumerOutcome {
    /// A live supervisor is already consuming the report on its next tick.
    Alive,
    /// The run was already terminal — a supervisor rolled it up and exited, so
    /// nothing remains to consume.
    Terminal,
    /// The run was never supervised (e.g. a skeleton/test run) — there is no
    /// teardown actor to restart, and spawning one would be wrong.
    NotSupervised,
    /// The dead supervisor was restarted; teardown is (re)running. `pid` is the
    /// new supervisor's pid, or `null` when the spawn was not yet confirmed.
    Reattached { pid: Option<u32> },
    /// No live consumer could be ensured; teardown is deferred until the caller
    /// runs `recovery_command`.
    Deferred { recovery_command: String },
}

/// The owned, emit-independent result of driving the full merge lifecycle for
/// one run. Produced by [`execute`] and rendered by [`run`] (via [`emit`]).
///
/// It exists so a second caller — `run salvage` (issue `run-salvage-command`,
/// design.md §2.2) — can drive the *identical* merge machinery (crash-recovery,
/// CAS-guarded the Rust Git driver, the `via: "explicit-merge"` terminal report,
/// supervisor reattach) and then fold this result into its OWN envelope, instead
/// of re-implementing a raw git self-merge that would bypass the merge-transaction
/// record and the teardown gate. Every field is owned so it outlives the borrowed
/// [`Args`].
pub(crate) struct MergeOutcome {
    pub run_id: String,
    pub node_id: String,
    pub branch: String,
    pub source: Option<String>,
    pub merged: bool,
    pub report_seq: Option<u64>,
    pub supervisor: Option<ConsumerOutcome>,
    pub dry_run: bool,
    /// The caller's base warnings plus any appended by [`ensure_report_consumer`].
    pub warnings: Vec<String>,
    /// Machine-readable record of every advisory report field/element dropped by
    /// the lenient sanitizer (issue `merge-report-schema-lenience`). The structured
    /// companion to the human-readable `dropped …` entries in `warnings`. Empty
    /// when the report validated cleanly.
    pub report_advisory_warnings: Vec<AdvisoryWarning>,
}

pub fn run(args: Args<'_>) -> Result<(), CliError> {
    let root = crate::home::root_dir()?;
    let paths = run_paths_from_cli_arg(&root, &args.run_id)?;
    let owner = RunLock::with_shared_lock(&paths.lock(), || {
        Ok(read_manifest_opt(&paths)?.map(|m| m.agent_owner))
    })
    .map_err(from_core)?;
    if owner == Some(AgentOwner::Caller) {
        return run_caller(args, &paths, false);
    }
    if args.settlement_key.is_some() || args.actor.is_some() {
        return Err(CliError::user(
            "invalid_settlement_key",
            "--settlement-key and --actor are only supported for caller-owned runs",
        ));
    }
    let spec = args.spec;
    let outcome = execute(&args)?;
    let payload = MergePayload {
        run_id: &outcome.run_id,
        node_id: &outcome.node_id,
        branch: &outcome.branch,
        source: outcome.source.as_deref(),
        merged: outcome.merged,
        report_seq: outcome.report_seq,
        supervisor: outcome.supervisor.clone(),
        report_advisory_warnings: &outcome.report_advisory_warnings,
        dry_run: outcome.dry_run.then_some(true),
    };
    emit(&payload, spec, &outcome.warnings)
}

/// Public caller-owned merge uses the sticky intent as the admission fence and
/// only the internal producer (or immutable-OID recovery) as Git authority.
pub(crate) fn run_caller_salvage(
    args: Args<'_>,
    paths: &taskfleet_core::RunPaths,
) -> Result<(), CliError> {
    run_caller(args, paths, true)
}

fn run_caller(
    args: Args<'_>,
    paths: &taskfleet_core::RunPaths,
    salvage: bool,
) -> Result<(), CliError> {
    let run_id = crate::run::parse_run_id(&args.run_id)?;
    if run_id != paths.run_id {
        return Err(CliError::user(
            "invalid_run_id",
            "caller merge requires the full run id",
        ));
    }
    let node_id = crate::run::parse_node_id(args.node_id.as_deref().ok_or_else(|| {
        CliError::user("invalid_node_id", "caller merge requires --node-id n-0001")
    })?)?;
    if node_id.as_str() != DEFAULT_NODE_ID {
        return Err(CliError::user(
            "invalid_node_id",
            "caller merge requires n-0001",
        ));
    }
    let key = args.settlement_key.as_deref().ok_or_else(|| {
        CliError::user(
            "invalid_settlement_key",
            "caller merge requires --settlement-key",
        )
    })?;
    if key.trim().is_empty() || key.len() > 256 {
        return Err(CliError::user(
            "invalid_settlement_key",
            "settlement key must be nonblank and at most 256 bytes",
        ));
    }
    let actor = args.actor.as_deref().unwrap_or("caller-cli");
    let (manifest, node) = RunLock::with_shared_lock(&paths.lock(), || {
        Ok((read_manifest_opt(paths)?, read_node_opt(paths, &node_id)?))
    })
    .map_err(from_core)?;
    let manifest = manifest.ok_or_else(|| CliError::user("run_not_found", "caller run missing"))?;
    let node = node.ok_or_else(|| CliError::user("node_not_found", "caller node missing"))?;
    if manifest.node_count != 1 || node.run_id != run_id || node.node_id != node_id {
        return Err(CliError::user(
            "ambiguous_multi_node",
            "caller settlement requires exactly one verified node",
        ));
    }
    if matches!(
        manifest.status,
        taskfleet_core::Status::Cancelled | taskfleet_core::Status::Done
    ) && manifest.caller_settlement_intent.is_none()
    {
        return Err(CliError::user(
            "run_already_terminal",
            "caller run is already settled",
        ));
    }
    if manifest.status == taskfleet_core::Status::Failed
        && !salvage
        && manifest.caller_settlement_intent.is_none()
    {
        return Err(CliError::user(
            "run_already_terminal",
            "use run salvage for a failed caller run",
        ));
    }
    let source = manifest
        .source_branch
        .as_deref()
        .ok_or_else(|| CliError::user("checkout_mismatch", "caller source branch missing"))?;
    if args.source.as_deref().is_some_and(|s| s != source) {
        return Err(CliError::user(
            "checkout_mismatch",
            "caller merge cannot override the recorded source branch",
        ));
    }
    let branch = node
        .branch
        .as_deref()
        .ok_or_else(|| CliError::user("checkout_mismatch", "caller branch missing"))?;
    let checkout = node
        .worktree_path
        .as_deref()
        .ok_or_else(|| CliError::user("checkout_mismatch", "caller checkout missing"))?;
    if !cleanup::caller_history_retained(&node, checkout) {
        return Err(CliError::user(
            "history_unavailable",
            "caller Pi generation is unbound or native history changed; preserve checkout",
        ));
    }
    // Validate the report before the sticky intent: malformed input must not
    // permanently close launch admission. Dry-run never locks the writer or writes.
    let (_, advisory) = build_report(args.report_file.as_deref(), branch, Some(source))?;
    let warnings: Vec<String> = args
        .warnings
        .iter()
        .cloned()
        .chain(advisory.iter().map(AdvisoryWarning::to_message))
        .collect();
    if args.dry_run {
        if manifest
            .caller_settlement_intent
            .as_ref()
            .is_some_and(|i| i.key != key || i.operation != SettlementOperation::Merge)
        {
            return Err(CliError::user(
                "settlement_conflict",
                "another settlement intent is recorded",
            ));
        }
        let checkout = node
            .worktree_path
            .as_deref()
            .ok_or_else(|| CliError::user("checkout_mismatch", "caller checkout missing"))?;
        validate_dry_run_target(checkout, branch, Some(source))?;
        return output::emit_envelope(
            &json!({"run_id":run_id,"node_id":node_id,
            "branch":branch,"source":source,"dry_run":true,"merged":false,
            "writer_fence":{"state":"not-claimed"}}),
            args.spec,
            &warnings,
        );
    }
    let intent = writer_fence::record_intent(
        paths,
        &node_id,
        key,
        SettlementOperation::Merge,
        actor,
        None,
        salvage,
    )?;
    let on_conflict = if salvage {
        OnRebaseConflict::Abort
    } else {
        OnRebaseConflict::LeaveForWorker
    };
    let recovery_command = format!(
        "taskfleet run merge {} --node-id {} --settlement-key '{}' --actor '{}'",
        run_id,
        node_id,
        key.replace('\'', "'\\''"),
        actor.replace('\'', "'\\''")
    );
    let (fresh, fresh_node) = RunLock::with_shared_lock(&paths.lock(), || {
        Ok((read_manifest_opt(paths)?, read_node_opt(paths, &node_id)?))
    })
    .map_err(from_core)?;
    let fresh = fresh.ok_or_else(|| CliError::user("run_not_found", "caller run missing"))?;
    let fresh_node =
        fresh_node.ok_or_else(|| CliError::user("node_not_found", "caller node missing"))?;
    let report_seq = if merge_recovery::verified_caller_transaction(paths, &node_id, &intent, true)
        .is_some()
    {
        // The original response may have been lost after report/cleanup.
        taskfleet_core::read_all_events(&paths.events())
            .map_err(from_core)?
            .into_iter()
            .rev()
            .find(|e| e.kind == "node.report" && e.node_id.as_ref() == Some(&node_id))
            .map(|e| e.seq)
            .ok_or_else(|| {
                CliError::user("merge_recovery_unverifiable", "caller report event missing")
            })?
    } else if fresh_node.pending_merge.is_some()
        || (fresh_node.status.is_terminal() && fresh_node.status != taskfleet_core::Status::Failed)
        || (fresh.status.is_terminal() && fresh.status != taskfleet_core::Status::Failed)
    {
        let recovery = merge_recovery::recover_node(paths, &node_id, &git_bin());
        let retry_fresh = matches!(recovery, merge_recovery::Recovery::Rejected { .. })
            && RunLock::with_shared_lock(&paths.lock(), || {
                Ok(read_node_opt(paths, &node_id)?
                    .is_some_and(|n| n.pending_merge.is_none() && !n.status.is_terminal()))
            })
            .map_err(from_core)?;
        if retry_fresh {
            execute_caller_merge(
                paths,
                &node_id,
                key,
                args.report_file.as_deref(),
                on_conflict,
            )?;
        } else if merge_recovery::verified_caller_transaction(paths, &node_id, &intent, true)
            .is_none()
        {
            return Err(CliError::user("merge_recovery_unverifiable", "caller transaction not recoverable; work preserved. If a rebase was interrupted, inspect the checkout and run `git rebase --abort` or finish the rebase before retrying with the same key")
                .with_details(json!({"phase":"intent-recorded","intent_seq":intent.seq,"recovery_command":recovery_command})));
        }
        taskfleet_core::read_all_events(&paths.events())
            .map_err(from_core)?
            .into_iter()
            .rev()
            .find(|e| e.kind == "node.report" && e.node_id.as_ref() == Some(&node_id))
            .map(|e| e.seq)
            .ok_or_else(|| {
                CliError::user("merge_recovery_unverifiable", "caller report event missing")
            })?
    } else {
        match execute_caller_merge(
            paths,
            &node_id,
            key,
            args.report_file.as_deref(),
            on_conflict,
        ) {
            Ok(seq) => seq,
            Err(e) => {
                // Keep any detail the merge already attached (e.g. the aborted
                // rebase) beside the settlement phase.
                let mut details = json!({"phase":"intent-recorded","intent_seq":intent.seq,"recovery_command":recovery_command});
                if let (Some(prior), Some(map)) = (
                    e.details.as_deref().and_then(Value::as_object),
                    details.as_object_mut(),
                ) {
                    for (k, v) in prior {
                        map.entry(k.clone()).or_insert_with(|| v.clone());
                    }
                }
                return Err(e.with_details(details));
            }
        }
    };
    let checkout = node
        .worktree_path
        .as_deref()
        .ok_or_else(|| CliError::user("checkout_mismatch", "caller checkout missing"))?;
    // A reply retry must not treat a stale report projection as authority: the
    // original native history and the immutable Git integration still matter.
    let txn = merge_recovery::verified_caller_transaction(paths, &node_id, &intent, true)
        .ok_or_else(|| {
            CliError::user(
                "merge_recovery_unverifiable",
                "caller merge report/transaction changed",
            )
        })?;
    let repo = manifest
        .source_repo
        .as_deref()
        .ok_or_else(|| CliError::user("checkout_mismatch", "caller source repository missing"))?;
    if !cleanup::caller_history_retained(&node, checkout)
        || !merge_recovery::caller_landed(paths, &node_id, &txn, repo, &git_bin())
    {
        return Err(CliError::user(
            "merge_recovery_unverifiable",
            "caller history or immutable landing cannot be verified; work preserved",
        )
        .with_details(
            json!({"phase":"reported","intent_seq":intent.seq,"recovery_command":recovery_command}),
        ));
    }
    let (consumer, mut warnings) = ensure_report_consumer(paths, run_id.as_str(), &warnings);
    let cleanup_receipt = taskfleet_core::read_all_events(&paths.events())
        .map_err(from_core)?
        .iter()
        .any(|e| {
            e.kind == "cleanup.caller_verified"
                && e.run_id == run_id
                && e.node_id.as_ref() == Some(&node_id)
                && e.data["op_id"] == txn.op_id
                && e.data["worker_oid"] == txn.worker_oid
        });
    let cleanup = if cleanup_receipt
        && !Path::new(checkout).exists()
        && merge_recovery::read_oid(&git_bin(), repo, branch).is_none()
        && cleanup::caller_registration_absent(repo, checkout, &git_bin())
    {
        "complete"
    } else {
        "pending"
    };
    let payload = json!({"run_id":run_id,"node_id":node_id,"branch":branch,
        "source":source,"operation":"merge","phase":"reported","intent_seq":intent.seq,
        "merged":true,"report_seq":report_seq,"cleanup":cleanup,
        "recovery_command":format!("taskfleet run reattach {run_id}"),"supervisor":consumer});
    if cleanup == "pending" {
        warnings.push(format!(
            "cleanup pending; taskfleet run reattach {run_id} if supervisor is not alive"
        ));
    }
    output::emit_envelope(&payload, args.spec, &warnings)
}

/// Drive the full merge lifecycle and return the owned [`MergeOutcome`] without
/// emitting anything. `run` (this file) and `salvage::run` are the two callers:
/// each renders the result into its own envelope.
pub(crate) fn execute(args: &Args<'_>) -> Result<MergeOutcome, CliError> {
    execute_with(args, OnRebaseConflict::LeaveForWorker)
}

/// [`execute`] for `run salvage`: a rebase conflict is aborted rather than left
/// in the preserved worktree, because no worker is there to resolve it.
pub(crate) fn execute_salvage(args: &Args<'_>) -> Result<MergeOutcome, CliError> {
    execute_with(args, OnRebaseConflict::Abort)
}

fn execute_with(args: &Args<'_>, on_conflict: OnRebaseConflict) -> Result<MergeOutcome, CliError> {
    let run_id = args.run_id.clone();
    let node_id = parse_node_id(args.node_id.as_deref().unwrap_or(DEFAULT_NODE_ID))?;
    let source = match &args.source {
        Some(s) => Some(require_nonempty(s, "source")?),
        None => None,
    };

    let root = crate::home::root_dir()?;
    let paths = run_paths_from_cli_arg(&root, &run_id)?;
    // `run_id` may have been an unambiguous PREFIX; from here on use the fully
    // resolved id so the terminal-report idempotency key
    // (`explicit-merge:{run_id}:{node_id}`) is stable across a prefix invocation
    // and a later full-id retry — otherwise a crash-retry with the full id would
    // compute a different key and double-append the report.
    let run_id = paths.run_id.as_str().to_string();

    let manifest = read_manifest_opt(&paths)
        .map_err(from_core)?
        .ok_or_else(|| {
            CliError::user("run_not_found", format!("no run with id {run_id}"))
                .with_invalid_value(&run_id)
        })?;

    // A run recorded under a removed kind is read-only (ADR §D7) — refuse before
    // any merge/append so we never rewrite its manifest (and destroy its
    // provenance) or self-merge a legacy human-reviewed `code` run.
    crate::run::reject_legacy_kind(manifest.kind, &run_id)?;
    let structured = cfg!(target_os = "linux") && !manifest.transport.is_terminal();
    #[cfg(target_os = "linux")]
    if structured {
        super::structured_owner::require_worker(&paths, &manifest, &node_id)?;
    }
    let _operation = if structured || (manifest.resident.is_some() && !args.dry_run) {
        Some(crate::run::resident::ResidentLock::acquire(
            &paths,
            Duration::from_secs(150),
        )?)
    } else {
        None
    };
    if !structured {
        crate::run::require_writer_fence(&manifest)?;
    }
    #[cfg(target_os = "linux")]
    if structured {
        crate::run::structured_owner::worker_authority(&paths, &node_id, true)?;
    }

    let node = read_node_opt(&paths, &node_id)
        .map_err(from_core)?
        .ok_or_else(|| {
            CliError::user(
                "node_not_found",
                format!("no node {node_id} in run {run_id}"),
            )
            .with_invalid_value(node_id.as_str())
        })?;

    // The worktree directory is the cwd the merge backend needs: it derives
    // the branch and the source-side worktree from `git` run there. A node
    // with no materialized worktree (a driver node) cannot be merged.
    let worktree_path = node.worktree_path.as_deref().ok_or_else(|| {
        CliError::user(
            "no_worktree",
            format!("node {node_id} has no worktree to merge (driver node?)"),
        )
        .with_invalid_value(node_id.as_str())
    })?;
    #[cfg(target_os = "linux")]
    if structured {
        super::structured_owner::verify_worker_checkout(&paths, worktree_path)?;
        if source
            .as_deref()
            .is_some_and(|s| Some(s) != manifest.source_branch.as_deref())
        {
            return Err(CliError::user(
                "structured_merge_source_mismatch",
                "structured workers merge into their recorded source branch",
            ));
        }
    }
    let branch = branch_for(&node).ok_or_else(|| {
        CliError::user(
            "no_branch",
            format!("node {node_id} has no branch recorded; cannot merge"),
        )
        .with_invalid_value(node_id.as_str())
    })?;

    // Terminal-state / torn-down-worktree guard (issue `merge-terminal-misleading`).
    //
    // A run that is already done merges its worktree away: the supervisor tears
    // the worktree down and exits when the run rolls up terminal (invariant #5).
    // A later `run merge` would then attempt to inspect a checkout that no longer exists, masking the
    // fact that the run is already finished. Refuse up front with a clear code.
    //
    // The discriminator is deliberately worktree EXISTENCE, not "was there an
    // explicit-merge report" — the latter would (a) wrongly refuse the ONE
    // legitimate merge against a terminal run: the watchdog `agent-died`
    // false-positive path (issue `reducer-adopt-explicit-merge`), where the run
    // is terminal (`Failed`) but the still-alive agent's worktree survives (a
    // blocked handoff PRESERVES it) and its `run merge` must proceed and be
    // adopted; and (b) break the documented crash-safe idempotent retry — if a
    // merge appended its report then crashed before `ensure_report_consumer`,
    // the worktree still exists, so this falls through to the idempotent
    // re-merge + reattach path that completes teardown. Worktree existence
    // cleanly separates both survivors (worktree present → fall through) from
    // the genuinely-finished run (worktree gone → refuse), and it also catches
    // a terminal run torn down WITHOUT an explicit merge (a genuine autonomous
    // failure), which the marker check would have missed. Branch on
    // `manifest.status` (invariant #4), never `lifecycle`.
    //
    // A `Cancelled` run is refused regardless of its worktree, and even under
    // `--dry-run` (so a preview never claims a merge is planned for a run that
    // would hard-fail). The load-bearing reason is the reducer's adoption
    // whitelist — a late `explicit-merge` report is adopted only against a
    // `Failed | Done` node (see `reduce_node_report` / `reducer-adopt-explicit-merge`),
    // never `Cancelled` — so merging a cancelled run would land git state the
    // run state can never reflect, then strand teardown. Refuse instead.
    if manifest.status == taskfleet_core::Status::Cancelled {
        return Err(CliError::user(
            "run_already_terminal",
            format!(
                "run {run_id} is cancelled — merging is not permitted; a cancelled run \
                 never adopts a merge, so `run merge` would do nothing."
            ),
        )
        .with_invalid_value(&run_id));
    }

    // `--dry-run` is a read-only preview that never mutates Git, so it is
    // exempt from the remaining worktree-existence checks.
    if !args.dry_run {
        // try_exists returns Ok(false) only for a definitely-absent path; an
        // Err (e.g. a permission error mid-path) is "cannot tell", and
        // `unwrap_or(true)` treats that as present so we fall through to a real
        // merge attempt (which surfaces the true error) rather than a false
        // "already terminal".
        let worktree_gone = !Path::new(worktree_path).try_exists().unwrap_or(true);
        if worktree_gone {
            // The top-of-function manifest read is unlocked and may predate a
            // supervisor rollup that removed this very worktree. Re-read the
            // status fresh under the shared lock so the terminal-vs-live
            // classification (and thus the error) is correct even under that
            // race (invariant #3 for the read).
            let status = RunLock::with_shared_lock(&paths.lock(), || {
                Ok(read_manifest_opt(&paths)?.map(|m| m.status))
            })
            .map_err(from_core)?
            .unwrap_or(manifest.status);

            if status.is_terminal() {
                let verb = if status == taskfleet_core::Status::Done {
                    "already done"
                } else {
                    "failed"
                };
                return Err(CliError::user(
                    "run_already_terminal",
                    format!(
                        "run {run_id} is {verb} and its worktree has been torn down — there is \
                         no worktree left to merge. If teardown looks incomplete (tmux window \
                         still open, branch still present), run `taskfleet run reattach \
                         {run_id}` to finish it."
                    ),
                )
                .with_invalid_value(&run_id));
            }
            // A still-live run whose worktree has vanished is a distinct,
            // actionable state — surface it plainly instead of the misleading
            // Git failure. If the run actually finished but its
            // supervisor has not rolled the manifest up yet, `run reattach`
            // completes the transition.
            return Err(CliError::user(
                "worktree_missing",
                format!(
                    "worktree {worktree_path} does not exist — cannot merge. If the run has \
                     finished, its supervisor may not have rolled up yet; run \
                     `taskfleet run reattach {run_id}`. Otherwise the worktree was \
                     removed out from under a live run."
                ),
            )
            .with_invalid_value(&run_id));
        }
    }

    // The 0.2 cut removed the `code` kind — the only interactive, human-reviewed
    // topology — so every surviving run is autonomous and self-merges. There is
    // no human-review merge gate left to enforce here.

    // Resolve the merge target: explicit `--source` wins, else the
    // manifest's source_branch (the integration branch for an orchestrated
    // child, `main` for a code worktree), else a registered main/master
    // checkout, else an existing local main/master branch.
    let effective_source = source
        .clone()
        .or_else(|| manifest.source_branch.clone())
        .or_else(|| {
            let g = Git::with_bin(git_bin());
            let rows = g.worktree_registrations(worktree_path)?;
            resolve_merge_target(&g, worktree_path, &rows, None, branch)
                .ok()
                .map(|t| t.branch().to_string())
        });

    // Build the terminal report up front — BEFORE the merge — so a malformed
    // `--report-file` is rejected without having already merged. The report
    // is only submitted after a clean merge; here we just validate its shape
    // and stamp the `via: "explicit-merge"` marker.
    let (mut report, advisory_warnings) = build_report(
        args.report_file.as_deref(),
        branch,
        effective_source.as_deref(),
    )?;

    // Fold the dropped-advisory-field warnings (if any) into the caller's base
    // warnings up front, so BOTH the dry-run preview and the real merge surface
    // them. `--dry-run` doubles as a report-file preflight (issue
    // `merge-report-schema-lenience` option 3): an agent can see exactly which
    // advisory entries would be dropped before committing to the merge.
    let base_warnings: Vec<String> = args
        .warnings
        .iter()
        .cloned()
        .chain(advisory_warnings.iter().map(AdvisoryWarning::to_message))
        .collect();

    if args.dry_run {
        // Preview tracked overlap only if no rebase is needed. The real driver
        // checks the post-rebase delta under its merge lock; a dry-run neither
        // takes that lock nor opens a transaction.
        validate_dry_run_target(worktree_path, branch, effective_source.as_deref())?;

        return Ok(MergeOutcome {
            run_id: run_id.clone(),
            node_id: node_id.as_str().to_string(),
            branch: branch.to_string(),
            source: effective_source.clone(),
            merged: false,
            report_seq: None,
            supervisor: None,
            dry_run: true,
            warnings: base_warnings,
            report_advisory_warnings: advisory_warnings,
        });
    }

    let git = git_bin();

    // Recover a prior CRASHED merge transaction for this node before starting a
    // fresh merge (design.md §2.1b / A2, issue `merge-transaction-recovery`). If a
    // previous `run merge` recorded `merge.started`, mutated git, then crashed
    // before appending its terminal report, the worker's work already landed in
    // source — complete that transaction here instead of re-merging (a re-merge of
    // already-merged work would fail Rust Git driver's "refusing to merge into itself" /
    // "0 commits" checks). A rejected/unverifiable prior transaction is cleared and
    // we fall through to a fresh merge. Cheap when nothing is pending.
    match merge_recovery::recover_node(&paths, &node_id, &git) {
        merge_recovery::Recovery::Completed => {
            // The crashed merge is confirmed landed and the node is now terminal.
            // Ensure a teardown actor and report success without re-running the merge.
            let (outcome, warnings) = ensure_report_consumer(&paths, &run_id, &base_warnings);
            return Ok(MergeOutcome {
                run_id: run_id.clone(),
                node_id: node_id.as_str().to_string(),
                branch: branch.to_string(),
                source: effective_source.clone(),
                merged: true,
                report_seq: None,
                supervisor: Some(outcome),
                dry_run: false,
                warnings,
                report_advisory_warnings: advisory_warnings.clone(),
            });
        }
        // A DIFFERENT `run merge` is actively driving a transaction for this node.
        // Starting a fresh merge would `merge.started`-overwrite its `pending_merge`
        // and race it (/llm-review finding) — refuse with a retryable error instead.
        merge_recovery::Recovery::DriverAlive => {
            return Err(CliError::user(
                "merge_in_progress",
                format!(
                    "another `run merge` is already driving a merge for node {node_id}; \
                     retry once it finishes"
                ),
            )
            .with_invalid_value(&run_id));
        }
        // A prior transaction is pending but git could not be consulted to resolve
        // it. Overwriting it with a fresh merge could strand a genuinely-landed
        // merge, so refuse rather than clobber unverifiable recovery state.
        merge_recovery::Recovery::CannotVerify => {
            return Err(CliError::system(
                "merge_recovery_unverifiable",
                format!(
                    "a prior merge transaction for node {node_id} could not be verified via git; \
                     refusing to start a new merge over it — resolve the worktree/source repo and retry"
                ),
            ));
        }
        // Rejected (prior transaction cleared), Superseded, or NothingPending: safe
        // to proceed to a fresh merge.
        // A recovered resident landing (ADR 0003) left the node live: the
        // requested terminal merge still has to run on a fresh transaction.
        merge_recovery::Recovery::LandingCompleted
        | merge_recovery::Recovery::Rejected { .. }
        | merge_recovery::Recovery::Superseded
        | merge_recovery::Recovery::NothingPending => {}
    }

    // Record the merge transaction BEFORE mutating git (design.md §2.1b / A2), so a
    // crash after the git merge but before the terminal report can be recovered
    // deterministically by OID. If either ref cannot be read, refuse before
    // mutation; an unrecorded merge cannot be recovered after a driver crash.
    let merge_start = record_merge_start(
        &paths,
        &node_id,
        worktree_path,
        branch,
        &node,
        effective_source.as_deref(),
        &git,
        None,
        false,
    )?;

    // Run the merge. A non-zero exit (conflict, dirty tree, lock timeout)
    // surfaces as a CliError and the report is NOT submitted — the node
    // stays live for the agent to recover and retry. The source ref mutation is
    // guarded by the recorded `expected_source_oid` (compare-and-swap): the driver
    // refuses if the source branch moved since we recorded the transaction.
    let integrated_oid = std::cell::OnceCell::new();
    if let Err(e) = run_git_merge(
        Path::new(worktree_path),
        branch,
        effective_source.as_deref(),
        merge_start.as_ref().map(|h| h.expected_source_oid.as_str()),
        on_conflict,
        || Ok(()),
        |oid| {
            if let Some(start) = &merge_start {
                // Native evidence only: this does not carry caller intent or
                // confer a second settlement authority. Persist before the FF,
                // while the Git merge lock and source CAS fence still hold.
                append_and_apply_event(
                    &paths,
                    "merge.native_prepared",
                    Some(&node_id),
                    None,
                    json!({"op_id": start.op_id, "worker_oid": start.worker_oid,
                        "expected_source_oid": start.expected_source_oid,
                        "integrated_oid": oid}),
                )
                .map_err(from_core)?;
                let _ = integrated_oid.set(oid.to_string());
                #[cfg(test)]
                if std::env::var("TASKFLEET_TEST_NATIVE_MERGE_CRASH").as_deref() == Ok("prepared") {
                    std::process::exit(76);
                }
            }
            Ok(())
        },
    ) {
        // The merge did not complete (conflict, dirty tree, CAS mismatch, lock
        // timeout). Clear the transaction we opened so a dangling `merge.started`
        // does not later trip recovery — the work was NOT merged, and the node
        // stays live for the agent to resolve and retry.
        if let Some(h) = &merge_start {
            abort_merge_start(&paths, &node_id, &h.op_id, "merge did not complete");
        }
        return Err(e);
    }

    #[cfg(test)]
    if std::env::var("TASKFLEET_TEST_NATIVE_MERGE_CRASH").as_deref() == Ok("ref") {
        std::process::exit(77);
    }

    // Merge succeeded: submit the terminal report (built above, stamped with
    // `via: "explicit-merge"`) so the supervisor's cleanup gate extends
    // teardown to interactive kinds and any rich `discussion_items` /
    // `spinoff_proposals` reach the parent.
    //
    // Idempotent: a retried `run merge` (e.g. the report append failed but
    // the merge already landed) re-uses the same key and returns the prior
    // seq instead of double-appending. The merge itself is also a clean
    // no-op on retry (the branch is already merged, worktree may be gone).
    // Stamp the typed report origin (issue `typed-report-origin`): `run merge` is
    // the sole authority for a `RunMerge` origin, carrying the transaction's
    // immutable OIDs for provenance when a transaction was recorded (absent only on
    // the legacy unguarded path — no concrete source branch / stubbed git). This is
    // parallel to the `via` marker `build_report` already stamped; the origin is the
    // higher-fidelity signal `supervise::outcome::classify` now prefers.
    taskfleet_core::ReportOrigin::RunMerge {
        op_id: merge_start.as_ref().map(|h| h.op_id.clone()),
        worker_oid: merge_start.as_ref().map(|h| h.worker_oid.clone()),
        integrated_oid: integrated_oid.into_inner(),
    }
    .stamp(&mut report);

    let idem_key = format!("explicit-merge:{run_id}:{node_id}");
    let result = append_and_apply_event(
        &paths,
        "node.report",
        Some(&node_id),
        Some(&idem_key),
        report,
    )
    .map_err(from_core)?;

    // The terminal report is only useful if a supervisor consumes it: the
    // supervisor is the canonical teardown actor (close tmux window, remove
    // worktree, delete branch) AND the roller-up of `manifest.status` (state
    // integrity invariant #5). `run merge` no longer tears anything down itself:
    // the taskfleet-core reducer now ADOPTS a late `via: "explicit-merge"` report even
    // against a node an earlier watchdog `agent-died` false positive already
    // terminalized (issue `reducer-adopt-explicit-merge`). So `last_report` carries
    // the merge marker, `any_node_merged_explicitly` sees it, and the supervisor
    // warrants teardown on every path — restoring single-owner teardown and
    // retiring the inline reclaim of `merge-skips-teardown` /
    // `agent-died-merge-no-teardown-interactive`.
    //
    // The one path where no live supervisor exists is exactly that swallowed case:
    // the watchdog terminal already rolled the run up and its supervisor exited, so
    // there is nothing running to consume our now-adopted report. `ensure_report_
    // consumer` reattaches one — including on a terminal-but-teardown-warranted run
    // — so the reattached supervisor runs the same `cleanup_terminal_nodes` and
    // exits. A bare `merged: true` never returns while teardown has no actor.
    //
    // `result` (seq / idempotent_replay / applied) is intentionally NOT used to
    // gate the reattach: the reattach is driven by durable projection state
    // (`manifest.status` + the adopted merge marker), read fresh under the shared
    // lock, so an idempotent `run merge` retry after a crash between append and
    // reattach still reattaches and completes teardown (the reducer's adoption is
    // durable even though this call's `applied` is false). See the 4-model review
    // (`reducer-adopt-explicit-merge`) — gating on `applied` here was a crash-retry
    // leak. (`result.seq` is still surfaced in the envelope below.)
    let (outcome, warnings) = ensure_report_consumer(&paths, &run_id, &base_warnings);

    Ok(MergeOutcome {
        run_id: run_id.clone(),
        node_id: node_id.as_str().to_string(),
        branch: branch.to_string(),
        source: effective_source.clone(),
        merged: true,
        report_seq: Some(result.seq),
        supervisor: Some(outcome),
        dry_run: false,
        warnings,
        report_advisory_warnings: advisory_warnings,
    })
}

/// Internal caller-only authority. Neither an intent alone nor an EX probe is
/// transferable permission: the owned lease remains live until the report lands.
pub(crate) struct CallerMergeAuthority<'a> {
    paths: &'a taskfleet_core::RunPaths,
    intent: CallerSettlementIntent,
    lease: writer_fence::ExclusiveWriter,
}

impl<'a> CallerMergeAuthority<'a> {
    pub(crate) fn acquire(
        paths: &'a taskfleet_core::RunPaths,
        intent: CallerSettlementIntent,
    ) -> Result<Self, CliError> {
        let lease = writer_fence::acquire_exclusive(paths, &intent)?;
        Ok(Self {
            paths,
            intent,
            lease,
        })
    }

    pub(in crate::run) fn acquire_with_lease(
        paths: &'a taskfleet_core::RunPaths,
        intent: CallerSettlementIntent,
        lease: writer_fence::ExclusiveWriter,
    ) -> Self {
        Self {
            paths,
            intent,
            lease,
        }
    }

    pub(crate) fn revalidate(&self) -> Result<(), CliError> {
        self.lease.revalidate(self.paths, &self.intent)
    }

    pub(crate) fn revalidate_unlocked(&self) -> Result<(), CliError> {
        self.lease.revalidate_unlocked(self.paths, &self.intent)
    }

    pub(crate) fn verify(
        &self,
        node: &Node,
        source_repo: &str,
        source: &str,
    ) -> Result<(), CliError> {
        self.lease.revalidate(self.paths, &self.intent)?;
        let denied = || {
            CliError::user(
                "checkout_mismatch",
                "caller merge checkout/source/branch identity changed; work preserved",
            )
        };
        let checkout = node.worktree_path.as_deref().ok_or_else(denied)?;
        let branch = node.branch.as_deref().ok_or_else(denied)?;
        let git = Git::with_bin(git_bin());
        let rows = git.worktree_registrations(checkout).ok_or_else(denied)?;
        if node.run_id != self.paths.run_id
            || self.intent.node_id != node.node_id
            || Path::new(checkout).canonicalize().ok().as_deref() != Some(Path::new(checkout))
            || git.head_branch(checkout).as_deref() != Some(branch)
            || !rows
                .iter()
                .any(|r| r.path == checkout && r.branch.as_deref() == Some(branch))
            || !rows.iter().any(|r| {
                r.branch.as_deref() == Some(source)
                    && Path::new(&r.path).canonicalize().ok().as_deref()
                        == Some(Path::new(source_repo))
            })
        {
            return Err(denied());
        }
        // A reserved but unbound generation is never safe to settle. A run on
        // which Pi was never reserved needs no native history.
        let lifecycle = node.caller_pi_lifecycle.as_ref();
        if self.intent.generation != lifecycle.map_or(0, |p| p.generation) {
            return Err(CliError::user(
                "writer_uncertain",
                "Pi generation changed after intent",
            ));
        }
        if lifecycle.is_none() && node.caller_pi_session.is_some() {
            return Err(CliError::user(
                "writer_uncertain",
                "Pi binding without reservation",
            ));
        }
        if let Some(pi) = lifecycle {
            let binding = node.caller_pi_session.as_ref().ok_or_else(|| {
                CliError::user(
                    "history_unavailable",
                    "reserved Pi generation has no bound native history",
                )
            })?;
            if binding.generation != Some(pi.generation)
                || binding.pi_session_id != pi.pi_session_id
                || binding.original_cwd != checkout
                || pi.session_path.as_deref() != Some(&binding.session_path)
            {
                return Err(CliError::user(
                    "history_unavailable",
                    "Pi binding differs from current generation",
                ));
            }
            let (dev, ino) = super::session::verify(
                &binding.session_path,
                &binding.pi_session_id,
                checkout,
                true,
            )?;
            if (dev, ino) != (binding.file_dev, binding.file_ino) {
                return Err(CliError::user(
                    "history_unavailable",
                    "native Pi history inode changed",
                ));
            }
        }
        Ok(())
    }
}

/// Fenced caller merge producer, shared by merge and salvage.
/// The caller must already have durably recorded this exact merge intent.
fn execute_caller_merge(
    paths: &taskfleet_core::RunPaths,
    node_id: &NodeId,
    key: &str,
    report_file: Option<&Path>,
    on_conflict: OnRebaseConflict,
) -> Result<u64, CliError> {
    let intent = RunLock::with_shared_lock(&paths.lock(), || {
        Ok(read_manifest_opt(paths)?.and_then(|m| m.caller_settlement_intent))
    })
    .map_err(from_core)?
    .ok_or_else(|| CliError::user("settlement_conflict", "missing caller merge intent"))?;
    if intent.key != key
        || intent.node_id != *node_id
        || intent.run_id != paths.run_id
        || intent.operation != SettlementOperation::Merge
        || intent.seq == 0
    {
        return Err(CliError::user(
            "settlement_conflict",
            "merge intent key/identity mismatch",
        ));
    }
    let authority = CallerMergeAuthority::acquire(paths, intent)?;
    let (manifest, node) = RunLock::with_shared_lock(&paths.lock(), || {
        Ok((read_manifest_opt(paths)?, read_node_opt(paths, node_id)?))
    })
    .map_err(from_core)?;
    let manifest = manifest.ok_or_else(|| CliError::user("run_not_found", "caller run missing"))?;
    let node = node.ok_or_else(|| CliError::user("node_not_found", "caller node missing"))?;
    if manifest.agent_owner != AgentOwner::Caller
        || (manifest.status.is_terminal() && manifest.status != taskfleet_core::Status::Failed)
        || (node.status.is_terminal() && node.status != taskfleet_core::Status::Failed)
        || (manifest.status == taskfleet_core::Status::Failed)
            != (node.status == taskfleet_core::Status::Failed)
        || node.pending_merge.is_some()
    {
        return Err(CliError::user(
            "merge_recovery_unverifiable",
            "caller run terminal or pending transaction; preserve for fenced recovery",
        ));
    }
    let repo = manifest
        .source_repo
        .as_deref()
        .ok_or_else(|| CliError::user("checkout_mismatch", "missing source repo"))?;
    let source = manifest
        .source_branch
        .as_deref()
        .ok_or_else(|| CliError::user("checkout_mismatch", "missing source branch"))?;
    let branch = node
        .branch
        .as_deref()
        .ok_or_else(|| CliError::user("checkout_mismatch", "missing worker branch"))?;
    let checkout = node
        .worktree_path
        .as_deref()
        .ok_or_else(|| CliError::user("checkout_mismatch", "missing checkout"))?;
    authority.verify(&node, repo, source)?;
    let (mut report, _) = build_report(report_file, branch, Some(source))?;
    let git = git_bin();
    let start = record_merge_start(
        paths,
        node_id,
        checkout,
        branch,
        &node,
        Some(source),
        &git,
        Some(&authority),
        false,
    )?
    .ok_or_else(|| {
        CliError::system(
            "merge_txn_record_failed",
            "caller merge requires transaction",
        )
    })?;
    // Crash injection is process-local and only reachable in the internal test;
    // the transaction and sticky intent remain for later fenced recovery.
    #[cfg(test)]
    if std::env::var_os("TASKFLEET_TEST_CALLER_MERGE_CRASH_AFTER_START").is_some() {
        std::process::exit(74);
    }
    if let Err(e) = run_git_merge(
        Path::new(checkout),
        branch,
        Some(source),
        Some(&start.expected_source_oid),
        on_conflict,
        || authority.verify(&node, repo, source),
        |integrated_oid| {
            authority.verify(&node, repo, source)?;
            append_and_apply_event(
                paths,
                "merge.rebased",
                Some(node_id),
                None,
                json!({"op_id":start.op_id,"intent_seq":authority.intent.seq,
                    "worker_oid":start.worker_oid,"integrated_oid":integrated_oid,
                    "expected_source_oid":start.expected_source_oid}),
            )
            .map_err(from_core)?;
            Ok(())
        },
    ) {
        abort_merge_start(paths, node_id, &start.op_id, "merge did not complete");
        return Err(e);
    }
    #[cfg(test)]
    if std::env::var_os("TASKFLEET_TEST_CALLER_MERGE_CRASH_AFTER_REF").is_some() {
        std::process::exit(75);
    }
    taskfleet_core::ReportOrigin::RunMerge {
        op_id: Some(start.op_id),
        worker_oid: Some(start.worker_oid),
        integrated_oid: None,
    }
    .stamp(&mut report);
    authority.verify(&node, repo, source)?;
    let key = format!("explicit-merge:{}:{node_id}", paths.run_id);
    let result = append_and_apply_event(paths, "node.report", Some(node_id), Some(&key), report)
        .map_err(from_core)?;
    // Do not call ensure_report_consumer here: supervisor teardown is not yet
    // lease-aware. The retained intent blocks launch and cleanup stays pending.
    Ok(result.seq)
}

/// Perform the read-only part of merge target eligibility for `--dry-run`.
///
/// Check for overlapping tracked edits when the commits already form a fast-forward.
/// A diverged worker needs a rebase to establish the actual delta. Dry-run
/// neither rebases nor locks the repository, so it cannot predict that case.
fn validate_dry_run_target(
    worktree_path: &str,
    branch: &str,
    source: Option<&str>,
) -> Result<(), CliError> {
    let git = git_bin();
    let g = Git::with_bin(&git);
    let registrations = g
        .worktree_registrations(worktree_path)
        .ok_or_else(|| merge_failed(branch, "could not inspect registered worktrees"))?;
    if let MergeTarget::Checkout {
        path,
        branch: source,
    } = resolve_merge_target(&g, worktree_path, &registrations, source, branch)?
    {
        let source_oid = merge_recovery::read_oid(&git, &path, &format!("refs/heads/{source}"))
            .ok_or_else(|| merge_failed(branch, "could not resolve source branch"))?;
        let worker_oid = merge_recovery::read_oid(&git, &path, &format!("refs/heads/{branch}"))
            .ok_or_else(|| merge_failed(branch, "could not resolve worker branch"))?;
        if g.is_ancestor(&path, &source_oid, &worker_oid) {
            check_target_overlap(&git, &path, branch, &source_oid, &worker_oid)?;
        }
    }
    Ok(())
}

/// Build the stable error shape for Git merge eligibility failures.
pub(crate) fn merge_failed(branch: &str, detail: impl Into<String>) -> CliError {
    CliError {
        kind: ExitKind::User,
        code: "merge_failed".to_string(),
        message: format!("git merge failed merging {branch}: {}", detail.into()),
        invalid_value: Some(branch.to_string()),
        expected: None,
        details: None,
    }
}

/// Guarantee the terminal `node.report` just appended has a live consumer, or
/// surface why not — never silent success. Returns the machine-readable
/// [`ConsumerOutcome`] plus the caller's `base` warnings with (at most) one
/// human-readable entry appended.
///
/// The recovery decision reasons across FOUR facts, read together under one
/// shared lock (state-integrity invariant #3): the manifest status, whether
/// teardown is warranted (`any_node_merged_explicitly`, since a `run merge`
/// always makes teardown warranted once its report is adopted), the
/// `supervisor.pid` liveness, and whether a supervisor was EVER started. The
/// discriminator for "reattach or not" is deliberately NOT "is a dead pid file
/// present" — an orphan can also have NO pid file (the `claim_pid_atomic` hint
/// tells an operator to delete a stale `supervisor.pid`, after which a merge
/// would otherwise silently strand the run). The sound rule is:
///
///   reattach  ⟺  no live supervisor  ∧  ever supervised
///                ∧  ( run not yet terminal  ∨  (terminal ∧ warranted) )
///
/// where "ever supervised" = a recorded pid (stale file) OR a `supervisor.started`
/// event in the log, and "warranted" = the adopted merge (or an autonomous kind)
/// means the supervisor will tear the worktree/branch/window down. The terminal
/// clause is what closes the swallowed-report leak (issues `merge-skips-teardown`,
/// `agent-died-merge-no-teardown-interactive`): a watchdog `agent-died` false
/// positive rolled the run up and its supervisor exited BEFORE the merge, so
/// reattaching one is the ONLY way teardown runs — and the reattached supervisor,
/// seeing the now-adopted `via: "explicit-merge"` report, warrants it.
///
/// The reattach is driven purely by DURABLE state (`manifest.status` + the adopted
/// merge marker), never by whether THIS call freshly adopted the report. An
/// earlier revision gated it on `AppendResult::applied`, but the 4-model review of
/// `reducer-adopt-explicit-merge` showed that leaks: if `run merge` adopts, then
/// crashes before reattaching, the retried merge is an idempotent replay
/// (`applied == false`) and would skip the reattach, stranding the worktree
/// forever. Reattaching whenever teardown is warranted-but-unmanned is safe
/// because the supervisor's cleanup is idempotent — a redundant reattach on an
/// already-torn-down run boots, finds nothing to remove, and exits — and
/// `spawn_supervisor`'s `supervisor_already_running` guard prevents a double
/// reattach race.
///
/// A never-materialized skeleton run (e.g. a `--skip-materialize` test run) has
/// no recorded pid and no `supervisor.started`, so it is left untouched
/// (`NotSupervised`) — spawning a supervisor for it would be wrong. This is never
/// a production worktree run: `run create` spawns + confirms a supervisor before
/// returning, so a real run always reads `ever supervised`.
///
/// KNOWN RESIDUAL: a legacy bare-integer `supervisor.pid` whose pid has been
/// recycled by an unrelated live process reads as `alive` (§7.6 identity check
/// cannot fire without a recorded start-time), so this returns `Alive` and skips
/// reattach. Modern pid files (the norm) carry a start-time and are immune.
fn ensure_report_consumer(
    paths: &taskfleet_core::RunPaths,
    run_id: &str,
    base: &[String],
) -> (ConsumerOutcome, Vec<String>) {
    // One shared-locked read of manifest.json + nodes/* + supervisor.pid +
    // events.jsonl: the reattach decision is a multi-projection read, so it must
    // not observe a half-applied set (invariant #3). The event scan is
    // short-circuited when a pid file is already present, so the common
    // (signal-death) path pays only the manifest read + node scan + pid probe.
    let probed = RunLock::with_shared_lock(&paths.lock(), || {
        let manifest = read_manifest_opt(paths)?;
        let terminal = manifest.as_ref().is_some_and(|m| m.status.is_terminal());
        // Teardown is warranted for an autonomous kind unconditionally, or for any
        // kind once an explicit `run merge` report has been adopted onto a node —
        // exactly the supervisor's own `cleanup` gate. Read under the same shared
        // lock as the manifest (the fold scans every node projection).
        let warranted = manifest
            .as_ref()
            .is_some_and(|m| m.kind.lifecycle() == taskfleet_core::Lifecycle::Autonomous)
            || cleanup::any_node_merged_explicitly(paths);
        let live = SupervisorView::probe(paths);
        let ever_supervised = live.pid.is_some()
            || read_all_events(&paths.events())?
                .iter()
                .any(|e| e.kind == "supervisor.started");
        Ok((terminal, warranted, live, ever_supervised))
    });

    let (terminal, warranted, live, ever_supervised) = match probed {
        Ok(v) => v,
        // A locked read failed (corrupt log / I/O). Don't guess the run's health
        // — the merge itself already landed; surface a deferred-teardown warning
        // so the caller can recover rather than assuming a clean close.
        Err(e) => {
            let mut warnings = base.to_vec();
            warnings.push(format!(
                "could not verify supervisor liveness after merge ({e}); if teardown \
                 does not complete, run `taskfleet run reattach {run_id}`"
            ));
            return (
                ConsumerOutcome::Deferred {
                    recovery_command: format!("taskfleet run reattach {run_id}"),
                },
                warnings,
            );
        }
    };

    // A live supervisor will consume the report on its next tick.
    if live.alive {
        return (ConsumerOutcome::Alive, base.to_vec());
    }
    // Never supervised (skeleton run): no teardown actor to restart.
    if !ever_supervised {
        return (ConsumerOutcome::NotSupervised, base.to_vec());
    }
    // Already rolled up by a supervisor that has since exited. When teardown is
    // NOT warranted (a terminal interactive run that ended without an explicit
    // merge — the human owns that window), there is nothing to tear down, so
    // report `Terminal`. But when teardown IS warranted (the adopted merge, or an
    // autonomous kind) and no supervisor is live, the exited supervisor never ran
    // it — fall through to reattach, the ONLY actor that will tear the worktree /
    // branch / window down (the swallowed-report path). Idempotent, so a retry
    // whose teardown already completed simply reattaches, no-ops, and exits.
    if terminal && !warranted {
        return (ConsumerOutcome::Terminal, base.to_vec());
    }

    // Orphaned: was supervised, no live supervisor remains to consume the
    // terminal report — either the run is still non-terminal, or it is terminal
    // but this call freshly adopted a merge that warrants teardown the exited
    // supervisor never saw. Restore the invariant by reattaching.
    let who = live.pid.map_or_else(
        || "the supervisor".to_string(),
        |p| format!("supervisor (pid {p})"),
    );
    let mut warnings = base.to_vec();
    let outcome = match reattach::spawn_supervisor(paths, run_id, false, None) {
        Ok(0) => {
            warnings.push(format!(
                "{who} was not running; restarted it to consume the terminal report \
                 and complete teardown (new pid not yet confirmed — check \
                 `taskfleet run show {run_id}`)"
            ));
            ConsumerOutcome::Reattached { pid: None }
        }
        Ok(new_pid) => {
            warnings.push(format!(
                "{who} was not running; restarted it (pid {new_pid}) to consume the \
                 terminal report and complete teardown"
            ));
            ConsumerOutcome::Reattached { pid: Some(new_pid) }
        }
        // A live supervisor appeared between the probe and the spawn attempt:
        // there is a consumer after all, so this is not a warning condition.
        Err(e) if e.code == "supervisor_already_running" => ConsumerOutcome::Alive,
        Err(e) => {
            let recovery_command = format!("taskfleet run reattach {run_id}");
            warnings.push(format!(
                "{who} is not running and auto-reattach failed ({}); teardown (tmux \
                 window, worktree, branch) is deferred — run `{recovery_command}` to \
                 complete it",
                e.message
            ));
            ConsumerOutcome::Deferred { recovery_command }
        }
    };
    (outcome, warnings)
}

/// A recorded, in-flight merge transaction's identity — what `run merge` needs
/// to CAS-guard the merge and to abort the transaction if the merge fails.
pub(crate) struct MergeStartHandle {
    /// The transaction's unique id, for a targeted `merge.aborted` on failure.
    pub(crate) op_id: String,
    /// The source ref OID recorded before the merge — the compare half of the
    /// compare-and-swap, checked under the Git merge lock.
    pub(crate) expected_source_oid: String,
    /// The worker tip OID the merge integrates — stamped into the terminal
    /// report's typed `RunMerge` origin for provenance (issue `typed-report-origin`).
    pub(crate) worker_oid: String,
}

/// Record the merge transaction (`merge.started`) BEFORE the git mutation, so a
/// crash between the git merge and the terminal report can be recovered
/// deterministically by OID (design.md §2.1b / A2, issue
/// `merge-transaction-recovery`).
///
/// An unresolvable source or worker ref is an error, never permission to
/// merge without a recoverable transaction.
///
/// A durable-append FAILURE (lock/IO) is NOT downgraded: it returns `Err`, failing
/// the merge BEFORE any git mutation (/llm-review finding). If the event log cannot
/// record the transaction, proceeding would reintroduce the exact false-failure this
/// change eliminates (a crash after the git merge with no recorded transaction to
/// recover from). Fail closed so the agent backs off and retries.
#[allow(clippy::too_many_arguments)] // Both producers pass explicit Git and immutable node/source identities.
pub(crate) fn record_merge_start(
    paths: &taskfleet_core::RunPaths,
    node_id: &NodeId,
    worktree_path: &str,
    worker_branch: &str,
    node: &Node,
    source_branch: Option<&str>,
    git: &str,
    caller: Option<&CallerMergeAuthority<'_>>,
    landing: bool,
) -> Result<Option<MergeStartHandle>, CliError> {
    let source_branch = source_branch.ok_or_else(|| {
        merge_failed(
            worker_branch,
            "cannot record a merge without a source branch",
        )
    })?;
    let expected_source_oid = merge_recovery::read_oid(git, worktree_path, source_branch)
        .ok_or_else(|| {
            merge_failed(
                worker_branch,
                format!(
                    "target branch '{source_branch}' does not exist or cannot be resolved; \
                     cannot record the merge transaction"
                ),
            )
        })?;
    let worker_oid = merge_recovery::read_oid(git, worktree_path, worker_branch)
        .ok_or_else(|| merge_failed(worker_branch, "cannot resolve worker ref for transaction"))?;
    let pid = std::process::id();
    let txn = MergeTxn {
        op_id: taskfleet_core::new_op_id(),
        source_branch: source_branch.to_string(),
        worker_branch: worker_branch.to_string(),
        expected_source_oid: expected_source_oid.clone(),
        worker_oid: worker_oid.clone(),
        base_sha: node.base_sha.clone(),
        driver_pid: Some(pid as i32),
        driver_pid_start_secs: crate::supervise::watchdog::pid_start_time(pid),
        driver_pid_start_identity: crate::supervise::watchdog::pid_start_identity(pid),
        started_at: Timestamp::now(),
        caller_authority: caller.map(|c| CallerMergeLink {
            intent_seq: c.intent.seq,
            intent_key: c.intent.key.clone(),
            writer_dev: c.intent.writer_dev,
            writer_ino: c.intent.writer_ino,
        }),
        landing,
    };
    let data = serde_json::to_value(&txn)
        .map_err(|e| CliError::system("merge_txn_serialize_failed", e.to_string()))?;
    // Record the transaction against the run only if it is still live. A
    // cancel that won the run lock first makes the run (and node) Cancelled;
    // appending a dead merge.started would then let Git mutate after the run
    // was already settled Cancelled. Once this transaction is recorded, a
    // racing cancel sees pending_merge under the same lock and refuses.
    let guard = RunLock::acquire(&paths.lock()).map_err(|e| {
        CliError::system(
            "merge_txn_record_failed",
            format!("could not lock run before merge: {e}"),
        )
    })?;
    taskfleet_core::replay_unapplied_unlocked(&guard.witness(), paths).map_err(|e| {
        CliError::system(
            "merge_txn_record_failed",
            format!("could not replay run before merge: {e}"),
        )
    })?;
    let current = read_manifest_opt(paths).map_err(|e| {
        CliError::system(
            "merge_txn_record_failed",
            format!("could not read run before merge: {e}"),
        )
    })?;
    if current
        .as_ref()
        .is_some_and(|m| m.status == taskfleet_core::Status::Cancelled)
    {
        return Err(CliError::user(
            "run_already_terminal",
            format!("run {} is cancelled — merge was not started", paths.run_id),
        )
        .with_invalid_value(paths.run_id.as_str()));
    }
    let current_node = read_node_opt(paths, node_id).map_err(|e| {
        CliError::system(
            "merge_txn_record_failed",
            format!("could not read node before merge: {e}"),
        )
    })?;
    if current_node
        .as_ref()
        .is_some_and(|n| n.status == taskfleet_core::Status::Cancelled)
    {
        return Err(CliError::user(
            "run_already_terminal",
            format!(
                "node {node_id} of run {} is cancelled — merge was not started",
                paths.run_id
            ),
        )
        .with_invalid_value(node_id.as_str()));
    }
    if current_node
        .as_ref()
        .is_some_and(|n| n.pending_merge.is_some())
    {
        return Err(CliError::user(
            "merge_in_progress",
            format!("node {node_id} already has a merge transaction"),
        )
        .with_invalid_value(node_id.as_str()));
    }
    taskfleet_core::append_and_apply_unlocked(
        &guard.witness(),
        paths,
        taskfleet_core::KIND_MERGE_STARTED,
        Some(node_id),
        None,
        data,
    )
    .map_err(|e| {
        CliError::system(
            "merge_txn_record_failed",
            format!(
                "could not durably record the merge transaction before mutating git ({e}); \
                 refusing to merge unguarded — retry"
            ),
        )
    })?;
    drop(guard);
    Ok(Some(MergeStartHandle {
        op_id: txn.op_id,
        expected_source_oid,
        worker_oid,
    }))
}

/// Clear a merge transaction we opened when the merge itself fails (conflict,
/// dirty tree, CAS mismatch, lock timeout), so a dangling `merge.started` does not
/// later trip recovery. Best-effort: a failure here is only cosmetic — the next
/// recovery tick would reject the still-pending transaction anyway (the source ref
/// is unchanged), so we log and move on.
pub(crate) fn abort_merge_start(
    paths: &taskfleet_core::RunPaths,
    node_id: &NodeId,
    op_id: &str,
    reason: &str,
) {
    let data = json!({ "op_id": op_id, "reason": reason });
    if let Err(e) = append_and_apply_event(
        paths,
        taskfleet_core::KIND_MERGE_ABORTED,
        Some(node_id),
        Some(&format!(
            "merge-aborted:{}:{node_id}:{op_id}",
            paths.run_id.as_str()
        )),
        data,
    ) {
        tracing::warn!(
            target: "taskfleet::merge",
            error = %e,
            "could not record merge.aborted after a failed merge; recovery will clear it"
        );
    }
}

/// The branch a node works on. Prefers the explicit `branch` field; a
/// well-formed worktree node always has it.
fn branch_for(node: &Node) -> Option<&str> {
    node.branch.as_deref().filter(|s| !s.is_empty())
}

/// Build (and validate) the terminal §7.3 report to submit on a clean merge.
///
/// With `report_file`, read the agent's payload (so an autonomous kind can
/// carry its `discussion_items` / `spinoff_proposals` /
/// `wrap_up_recommendations` in the same call) and stamp it with the
/// `via: "explicit-merge"` marker, overriding any caller-set `via`. Without
/// one, synthesize a minimal `{success, summary, via}` report — enough for a
/// simple spinoff.
///
/// Validation is **lenient on advisory fields** (issue
/// `merge-report-schema-lenience`): `success` and the `cancelled`/`reason`
/// constraints stay strict (a violation returns `schema_violation` and blocks the
/// merge), but a malformed *advisory* entry (`discussion_items` /
/// `spinoff_proposals` / `wrap_up_recommendations` / `summary`) is dropped from
/// the returned report and reported as an [`AdvisoryWarning`] — never a merge
/// blocker. Returns the sanitized report plus the drops.
fn build_report(
    report_file: Option<&Path>,
    branch: &str,
    source: Option<&str>,
) -> Result<(Value, Vec<AdvisoryWarning>), CliError> {
    let mut report = if let Some(path) = report_file {
        read_report_file(path)?
    } else {
        let summary = source.map_or_else(
            || format!("merged {branch} via run merge"),
            |src| format!("merged {branch} into {src} via run merge"),
        );
        json!({ "success": true, "summary": summary })
    };
    // `run merge` owns the marker: stamp it regardless of what the file held.
    let obj = report.as_object_mut().ok_or_else(|| {
        CliError::user(
            "report_not_object",
            "--report-file payload must be a JSON object",
        )
    })?;
    // A clean merge is by definition a SUCCESS. Reject (rather than silently
    // rewrite) a `--report-file` that claims `success: false` or `cancelled: true`:
    // such a report contradicts the merge that just landed, and — stamped with the
    // explicit-merge marker — it would either mis-terminalize a live node as
    // Failed/Cancelled or, against an already-terminal node, fail the reducer's
    // confirmed-merge adoption gate and strand teardown (4-model review of
    // `reducer-adopt-explicit-merge`). Silently changing the caller's outcome
    // fields would be worse than refusing, so refuse.
    if obj
        .get("success")
        .is_some_and(|v| v.as_bool() != Some(true))
        || obj
            .get("cancelled")
            .is_some_and(|v| v.as_bool() == Some(true))
    {
        return Err(CliError::user(
            "invalid_merge_report",
            "--report-file for `run merge` must set `success: true` (a merge is a success) \
             and must not set `cancelled: true`",
        ));
    }
    obj.insert(
        "via".to_string(),
        Value::String(taskfleet_core::VIA_EXPLICIT_MERGE.to_string()),
    );

    // Lenient advisory validation (issue `merge-report-schema-lenience`): a typo
    // in an *advisory* section (`discussion_items` / `spinoff_proposals` /
    // `wrap_up_recommendations` / `summary`) must not reject the terminal report
    // and block a clean, already-committed code merge. Required and
    // correctness-bearing fields (`success`, `cancelled`/`reason`) are still
    // strict — a violation there returns `schema_violation` and no merge happens.
    // Malformed advisory entries are dropped from the report the reducer projects
    // and returned as machine-readable warnings the caller surfaces.
    // A REQUIRED-field violation still errors; map it through the shared boundary
    // translator so the structured `expected` hint (e.g. `{field:"success",
    // type:"boolean"}`) survives to the envelope, exactly as `node report` does.
    let sanitized = sanitize_report_advisory(&report)
        .map_err(crate::node::report::map_report_validation_error)?;
    Ok((sanitized.report, sanitized.warnings))
}

/// Read and JSON-parse a `--report-file`, enforcing the size cap during the
/// read (TOCTOU-safe, mirroring `node report`'s `read_capped`).
fn read_report_file(path: &Path) -> Result<Value, CliError> {
    let mut f = std::fs::File::open(path).map_err(|e| {
        CliError::user(
            "report_file_unreadable",
            format!("open {}: {}", path.display(), e),
        )
        .with_invalid_value(path.display().to_string())
    })?;
    let mut buf = Vec::new();
    std::io::Read::by_ref(&mut f)
        .take(MAX_REPORT_BYTES + 1)
        .read_to_end(&mut buf)
        .map_err(|e| {
            CliError::user(
                "report_file_unreadable",
                format!("read {}: {}", path.display(), e),
            )
            .with_invalid_value(path.display().to_string())
        })?;
    if buf.len() as u64 > MAX_REPORT_BYTES {
        return Err(CliError::user(
            "report_file_too_large",
            format!("--report-file exceeds maximum of {MAX_REPORT_BYTES} bytes"),
        )
        .with_invalid_value(path.display().to_string()));
    }
    serde_json::from_slice(&buf).map_err(|e| {
        CliError::user(
            "report_file_invalid_json",
            format!("parse {}: {}", path.display(), e),
        )
        .with_invalid_value(path.display().to_string())
    })
}

/// A portable, atomic directory lock in the shared git directory. Never reclaim
/// an apparently stale lock automatically: removal could race a new owner.
pub(crate) struct MergeLock(PathBuf);

impl MergeLock {
    fn path(common: &Path) -> PathBuf {
        common.join("worktree-merge.lock")
    }

    pub(crate) fn try_acquire(common: &Path) -> std::io::Result<Self> {
        let path = Self::path(common);
        std::fs::create_dir(&path)?;
        Ok(Self(path))
    }
}

impl Drop for MergeLock {
    fn drop(&mut self) {
        if let Err(e) = std::fs::remove_dir(&self.0) {
            tracing::warn!(path = %self.0.display(), error = %e, "merge lock release failed");
        }
    }
}

fn git_output(git: &str, dir: &Path, args: &[&str], branch: &str) -> Result<String, CliError> {
    let stdout = git_bytes(git, dir, args, branch)?;
    Ok(String::from_utf8_lossy(&stdout).trim().to_string())
}

fn git_bytes(git: &str, dir: &Path, args: &[&str], branch: &str) -> Result<Vec<u8>, CliError> {
    let out = Command::new(git)
        .arg("-C")
        .arg(dir)
        .args(args)
        .output()
        .map_err(|e| merge_failed(branch, format!("git {args:?}: {e}")))?;
    if !out.status.success() {
        return Err(merge_failed(
            branch,
            format!(
                "git {args:?}: {}",
                String::from_utf8_lossy(&out.stderr).trim()
            ),
        ));
    }
    Ok(out.stdout)
}

/// Refuse even a staged change identical to the incoming one: Git can absorb
/// it in a fast-forward, silently clearing its staged status. Use raw Git
/// paths and both sides of renames (as delete/add), including file/dir
/// collisions. Let Git protect untracked and ignored files at checkout so a
/// small merge does not have to enumerate unrelated build trees.
fn check_target_overlap(
    git: &str,
    target: &str,
    branch: &str,
    old: &str,
    new: &str,
) -> Result<(), CliError> {
    let dir = Path::new(target);
    let changed = git_bytes(
        git,
        dir,
        &[
            "diff",
            "--name-only",
            "-z",
            "--no-renames",
            "--no-relative",
            "--no-ext-diff",
            "--ignore-submodules=none",
            old,
            new,
            "--",
        ],
        branch,
    )?;
    if changed.is_empty() {
        return Ok(());
    }
    // Git's untracked-file protection can accept a case-folded match to an
    // existing index entry. Check dirty index entries under the same policy.
    let ignore_case = git_output(
        git,
        dir,
        &[
            "config",
            "--type=bool",
            "--default=false",
            "--get",
            "core.ignorecase",
        ],
        branch,
    )? == "true";
    let incoming: HashSet<_> = nul_paths(&changed)
        .map(|p| path_key(p, ignore_case))
        .collect();
    let incoming_dirs: HashSet<_> = incoming.iter().flat_map(|path| parents(path)).collect();
    let status = git_bytes(
        git,
        dir,
        &[
            "--no-optional-locks",
            "status",
            "--porcelain=v1",
            "-z",
            "--no-renames",
            "--untracked-files=no",
            "--ignore-submodules=none",
        ],
        branch,
    )?;
    let mut paths = Vec::new();
    for record in nul_paths(&status) {
        // Porcelain v1 -z with renames disabled is always `XY path\0`.
        let raw = record
            .get(3..)
            .filter(|path| !path.is_empty())
            .ok_or_else(|| {
                merge_failed(
                    branch,
                    format!("could not parse target worktree status ({target})"),
                )
            })?;
        let key = path_key(raw, ignore_case);
        if incoming.contains(key.as_ref())
            || incoming_dirs.contains(key.as_ref())
            || parents(&key).any(|parent| incoming.contains(parent))
        {
            paths.push(match std::str::from_utf8(raw) {
                Ok(path) => path.to_owned(),
                Err(_) => raw.escape_ascii().to_string(),
            });
        }
    }
    paths.sort_unstable();
    paths.dedup();
    if paths.is_empty() {
        return Ok(());
    }
    Err(CliError::user(
        "merge_target_dirty",
        format!(
            "local changes in the target worktree {target:?} overlap the merge: {}; \
             ask the checkout owner to reconcile these paths before retrying",
            json!(paths)
        ),
    )
    .with_details(json!({"worktree": target, "paths": paths})))
}

fn nul_paths(bytes: &[u8]) -> impl Iterator<Item = &[u8]> {
    bytes
        .split(|&byte| byte == 0)
        .filter(|path| !path.is_empty())
}

fn path_key(path: &[u8], ignore_case: bool) -> Cow<'_, [u8]> {
    if ignore_case {
        Cow::Owned(path.to_ascii_lowercase())
    } else {
        Cow::Borrowed(path)
    }
}

fn parents(path: &[u8]) -> impl Iterator<Item = &[u8]> {
    path.iter()
        .enumerate()
        .filter_map(|(i, &b)| (b == b'/').then_some(&path[..i]))
}

/// What [`run_git_merge`] does when rebasing the worker branch stops on a
/// conflict.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum OnRebaseConflict {
    /// Leave the rebase in progress: a live worker owns the checkout and
    /// resolves the conflict before re-running `run merge`.
    LeaveForWorker,
    /// Abort the rebase this merge started and leave the branch as found. Used
    /// by `run salvage`, where nobody is in the worktree to resolve it and a
    /// half-rebased checkout would block anyone reading the preserved branch.
    Abort,
}

pub(crate) fn run_git_merge(
    worktree_path: &Path,
    branch: &str,
    source: Option<&str>,
    expected_source_oid: Option<&str>,
    on_conflict: OnRebaseConflict,
    before_mutation: impl Fn() -> Result<(), CliError>,
    before_ref_move: impl Fn(&str) -> Result<(), CliError>,
) -> Result<(), CliError> {
    let git = git_bin();
    let g = Git::with_bin(&git);
    if matches!(branch, "main" | "master") {
        return Err(merge_failed(branch, "Cannot merge from main/master branch"));
    }
    // Use the recorded identity, never an ambient HEAD or a prefix-matched
    // worktree listing. A moved/detached worker must not merge somebody else's work.
    if g.head_branch(worktree_path.to_str().unwrap_or_default())
        .as_deref()
        != Some(branch)
    {
        return Err(merge_failed(
            branch,
            "worktree is not checked out on the recorded branch",
        ));
    }
    let rows = g
        .worktree_registrations(worktree_path.to_str().unwrap_or_default())
        .ok_or_else(|| merge_failed(branch, "could not inspect registered worktrees"))?;
    if !rows
        .iter()
        .any(|r| Path::new(&r.path) == worktree_path && r.branch.as_deref() == Some(branch))
    {
        return Err(merge_failed(
            branch,
            "worker checkout is not a registered worktree for this repository",
        ));
    }
    let probe_dir = worktree_path.to_str().unwrap_or_default();
    let target = resolve_merge_target(&g, probe_dir, &rows, source, branch)?;
    let source = target.branch();
    if branch == source {
        return Err(merge_failed(
            branch,
            "refusing to merge a branch into itself",
        ));
    }
    if g.worktree_status_clean(worktree_path.to_str().unwrap_or_default()) != Some(true) {
        return Err(merge_failed(
            branch,
            "Uncommitted changes in worktree (or status unavailable); commit first",
        ));
    }
    let common = git_output(
        &git,
        worktree_path,
        &["rev-parse", "--path-format=absolute", "--git-common-dir"],
        branch,
    )?;
    let common = Path::new(&common);
    let lock_path = MergeLock::path(common);
    let timeout = std::env::var("MERGE_LOCK_TIMEOUT").unwrap_or_else(|_| "600".to_string());
    let seconds: u64 = timeout
        .parse()
        .ok()
        .filter(|n| (1..=86400).contains(n))
        .filter(|_| timeout.len() <= 5 && timeout.bytes().all(|b| b.is_ascii_digit()))
        .ok_or_else(|| {
            merge_failed(
                branch,
                format!(
                    "MERGE_LOCK_TIMEOUT must be an integer between 1 and 86400 (got '{timeout}')"
                ),
            )
        })?;
    let deadline = Instant::now() + Duration::from_secs(seconds);
    let _lock = loop {
        match MergeLock::try_acquire(common) {
            Ok(lock) => break lock,
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists && lock_path.is_dir() => {
                if Instant::now() >= deadline {
                    return Err(CliError::user("merge_in_progress", format!(
                        "another merge is holding the target branch '{source}'; lock {} timed out after {seconds}s (if stale, inspect before removing it)", lock_path.display())));
                }
                std::thread::sleep(Duration::from_millis(100));
            }
            Err(e) => {
                return Err(merge_failed(
                    branch,
                    format!("could not create merge lock {}: {e}", lock_path.display()),
                ))
            }
        }
    };
    // Whether the source is checked out may have changed while we waited for
    // the lock. Re-resolve under it: a branch checked out meanwhile must take
    // the worktree fast-forward (so its files follow), and a checkout removed
    // meanwhile must not be fast-forwarded through a stale path.
    let fresh_rows = g
        .worktree_registrations(probe_dir)
        .ok_or_else(|| merge_failed(branch, "could not inspect registered worktrees"))?;
    if resolve_merge_target(&g, probe_dir, &fresh_rows, Some(source), branch)? != target {
        return Err(merge_failed(
            branch,
            format!(
                "the checkout of target branch '{source}' changed while waiting for the merge \
                 lock; retry"
            ),
        ));
    }
    let ref_dir = match &target {
        MergeTarget::Checkout { path, .. } => {
            if g.head_branch(path).as_deref() != Some(source) {
                return Err(merge_failed(branch, "target worktree changed branch"));
            }
            path.as_str()
        }
        MergeTarget::RefOnly { .. } => probe_dir,
    };
    let upstream_ref = format!("refs/heads/{source}");
    let source_rev = upstream_ref.as_str();
    let worker_ref = format!("refs/heads/{branch}");
    // The source OID was recorded before the lock. Refuse if another writer
    // advanced it while we waited. Check again just before the FF below.
    let check_source = || -> Result<(), CliError> {
        if let Some(expected) = expected_source_oid {
            let actual = merge_recovery::read_oid(&git, ref_dir, source_rev)
                .ok_or_else(|| merge_failed(branch, "could not resolve target branch for CAS"))?;
            if actual != expected {
                return Err(CliError::user("merge_source_moved", format!(
                    "target branch '{source}' moved from expected {expected} to {actual}; rebase and retry")));
            }
        }
        Ok(())
    };
    check_source()?;
    // The previous backend rebased the worker then fast-forwarded
    // the checked-out target. Git does the same operations here; conflicts never
    // submit a report, and `on_conflict` decides whether the stopped rebase is
    // left for the worker or aborted.
    // An already integrated branch needs no rebase (idempotent retry).
    let worker_oid = merge_recovery::read_oid(&git, ref_dir, &worker_ref)
        .ok_or_else(|| merge_failed(branch, "could not resolve worker branch"))?;
    let source_oid = merge_recovery::read_oid(&git, ref_dir, source_rev)
        .ok_or_else(|| merge_failed(branch, "could not resolve source branch"))?;
    if worker_oid != source_oid {
        before_mutation()?;
        // Only a rebase this call started may be aborted, so note whether one
        // was already in progress (the branch check above makes that unlikely).
        let preexisting = rebase_in_progress(&git, worktree_path);
        if let Err(e) = git_output(&git, worktree_path, &["rebase", "--", source_rev], branch) {
            if on_conflict == OnRebaseConflict::Abort
                && !preexisting
                && rebase_in_progress(&git, worktree_path)
            {
                return Err(abort_started_rebase(
                    &git,
                    worktree_path,
                    branch,
                    source,
                    &worker_oid,
                    e,
                ));
            }
            return Err(e);
        }
    }
    check_source()?;
    let integrated_oid = merge_recovery::read_oid(&git, ref_dir, &worker_ref)
        .ok_or_else(|| merge_failed(branch, "could not resolve rebased worker tip"))?;
    if let MergeTarget::Checkout { path, .. } = &target {
        check_target_overlap(&git, path, branch, &source_oid, &integrated_oid)?;
    }
    before_ref_move(&integrated_oid)?;
    before_mutation()?;
    // No separate shell driver survives us. A git child may survive a SIGKILL
    // between this point and wait(), as in the old script's final merge call;
    // the recorded OIDs allow recovery to decide whether the ref moved.
    match &target {
        MergeTarget::Checkout { path, .. } => {
            // Leave checkout safety to Git after the overlap snapshot; the
            // Taskfleet lock does not exclude external Git commands. Override
            // defaults that would stash foreign work, overwrite ignored files,
            // or stage a squash without moving the source ref.
            if g.head_branch(path).as_deref() != Some(source) {
                return Err(merge_failed(branch, "target worktree changed branch"));
            }
            check_source()?;
            git_output(
                &git,
                Path::new(path),
                &[
                    "merge",
                    "--ff-only",
                    "--no-overwrite-ignore",
                    "--no-autostash",
                    "--no-squash",
                    "--",
                    &integrated_oid,
                ],
                branch,
            )?;
        }
        MergeTarget::RefOnly { .. } => {
            // No checkout follows the ref, so the fast-forward is a pure ref
            // move: refuse anything that is not one, then compare-and-swap the
            // ref from the recorded source OID in a single atomic update.
            let old = expected_source_oid.unwrap_or(&source_oid);
            if !g.is_ancestor(ref_dir, old, &integrated_oid) {
                return Err(merge_failed(
                    branch,
                    format!("rebased {branch} is not a fast-forward of '{source}'"),
                ));
            }
            let refname = format!("refs/heads/{source}");
            let reason = format!("taskfleet run merge: fast-forward {source} to {branch}");
            if let Err(e) = git_output(
                &git,
                worktree_path,
                &["update-ref", "-m", &reason, &refname, &integrated_oid, old],
                branch,
            ) {
                return Err(match merge_recovery::read_oid(&git, ref_dir, source_rev) {
                    Some(actual) if actual != old => CliError::user(
                        "merge_source_moved",
                        format!(
                            "target branch '{source}' moved from expected {old} to {actual}; \
                             rebase and retry"
                        ),
                    ),
                    _ => e,
                });
            }
        }
    }
    Ok(())
}

/// Where a merge's fast-forward lands.
#[derive(Debug, PartialEq, Eq)]
enum MergeTarget {
    /// The source branch is checked out in this worktree: fast-forward there,
    /// so its index and worktree follow the ref.
    Checkout { path: String, branch: String },
    /// The source branch exists but no worktree has it checked out: the
    /// fast-forward is a compare-and-swap of `refs/heads/<branch>` alone.
    RefOnly { branch: String },
}

impl MergeTarget {
    fn branch(&self) -> &str {
        match self {
            Self::Checkout { branch, .. } | Self::RefOnly { branch } => branch,
        }
    }
}

/// Resolve the merge target from the registered worktrees. A named source is
/// the worktree that has it checked out, else its bare local branch ref. With
/// no source, `main`/`master` is looked up the same way, checkouts first: run
/// state records a source as a short local branch name, so an existing
/// `main`/`master` ref is the same kind of target a recorded source would be.
fn resolve_merge_target(
    g: &Git,
    probe_dir: &str,
    rows: &[crate::git::repo::WorktreeRegistration],
    source: Option<&str>,
    branch: &str,
) -> Result<MergeTarget, CliError> {
    let checkout = |name: &str| {
        rows.iter()
            .find(|r| r.branch.as_deref() == Some(name))
            .map(|r| MergeTarget::Checkout {
                path: r.path.clone(),
                branch: name.to_string(),
            })
    };
    let ref_only = |name: &str| -> Result<Option<MergeTarget>, CliError> {
        match g.branch_exists(probe_dir, name) {
            Some(true) => Ok(Some(MergeTarget::RefOnly {
                branch: name.to_string(),
            })),
            Some(false) => Ok(None),
            None => Err(merge_failed(
                branch,
                format!("could not inspect target branch '{name}'"),
            )),
        }
    };
    if let Some(source) = source {
        if let Some(t) = checkout(source) {
            return Ok(t);
        }
        return ref_only(source)?.ok_or_else(|| {
            merge_failed(
                branch,
                format!(
                    "target branch '{source}' does not exist (no local branch refs/heads/{source})"
                ),
            )
        });
    }
    if let Some(name) = rows.iter().find_map(|r| {
        r.branch
            .as_deref()
            .filter(|b| matches!(*b, "main" | "master"))
    }) {
        return Ok(checkout(name).expect("registration found above"));
    }
    for name in ["main", "master"] {
        if let Some(t) = ref_only(name)? {
            return Ok(t);
        }
    }
    Err(merge_failed(
        branch,
        "no source branch given and no local main or master branch exists",
    ))
}

fn rebase_in_progress(git: &str, worktree: &Path) -> bool {
    ["rebase-merge", "rebase-apply"].iter().any(|name| {
        git_output(
            git,
            worktree,
            &["rev-parse", "--path-format=absolute", "--git-path", name],
            "",
        )
        .is_ok_and(|p| Path::new(&p).exists())
    })
}

/// Abort the rebase [`run_git_merge`] just started and turn the conflict into an
/// error that says what happened and how to resume. If the abort cannot be
/// verified (the branch is not back on its pre-rebase tip, or `--abort` itself
/// failed), the error says the worktree is still mid-rebase instead.
fn abort_started_rebase(
    git: &str,
    worktree: &Path,
    branch: &str,
    source: &str,
    worker_oid: &str,
    conflict: CliError,
) -> CliError {
    let wt = worktree.display();
    let abort = git_output(git, worktree, &["rebase", "--abort"], branch);
    let restored = abort.is_ok()
        && !rebase_in_progress(git, worktree)
        && Git::with_bin(git)
            .head_branch(worktree.to_str().unwrap_or_default())
            .as_deref()
            == Some(branch)
        && merge_recovery::read_oid(git, &worktree.to_string_lossy(), branch).as_deref()
            == Some(worker_oid);
    let (state, guidance) = if restored {
        (
            "aborted",
            format!(
                "the rebase onto '{source}' was aborted, so branch '{branch}' is back at                  {worker_oid} and worktree {wt} is as it was found. To finish the work,                  run `git rebase {source}` in that worktree, resolve the conflicts,                  `git rebase --continue`, then retry"
            ),
        )
    } else {
        let why = match &abort {
            Err(e) => format!("`git rebase --abort` failed ({})", e.message),
            Ok(_) => "the branch could not be verified back at its pre-rebase tip".to_string(),
        };
        (
            "in-progress",
            format!(
                "{why}; worktree {wt} may still be mid-rebase. Inspect it, then either run                  `git rebase --abort` there to restore branch '{branch}' (it was at                  {worker_oid}) or resolve the conflicts and `git rebase --continue`,                  then retry"
            ),
        )
    };
    CliError {
        message: format!("{} — {guidance}", conflict.message),
        ..conflict
    }
    .with_details(json!({
        "rebase": state,
        "worktree": worktree.to_string_lossy(),
        "branch": branch,
        "source": source,
        "branch_oid": worker_oid,
    }))
}

fn emit(
    payload: &MergePayload<'_>,
    spec: &OutputSpec,
    warnings: &[String],
) -> Result<(), CliError> {
    match spec.format {
        OutputFormat::Json | OutputFormat::Jsonl => {
            output::emit_envelope(payload, spec, warnings)?;
        }
        OutputFormat::Text => {
            println!("run-id:     {}", payload.run_id);
            println!("node-id:    {}", payload.node_id);
            println!("branch:     {}", payload.branch);
            match payload.source {
                Some(s) => println!("source:     {s}"),
                None => println!("source:     (auto-detect main/master)"),
            }
            if payload.dry_run == Some(true) {
                println!("note:       --dry-run (no merge, no report)");
            } else {
                println!("merged:     {}", payload.merged);
                if let Some(seq) = payload.report_seq {
                    println!("report_seq: {seq}");
                }
            }
            output::emit_text_warnings(warnings);
        }
    }
    Ok(())
}

#[cfg(test)]
mod caller_merge_tests {
    use super::*;
    use crate::run::private_fixture::{create_private_store, private_home};
    use std::fs;
    use std::os::fd::AsRawFd;
    use taskfleet_core::RunPaths;

    fn git(dir: &Path, args: &[&str]) -> String {
        let out = Command::new("git")
            .arg("-C")
            .arg(dir)
            .args(args)
            .output()
            .unwrap();
        assert!(
            out.status.success(),
            "git {args:?}: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        String::from_utf8(out.stdout).unwrap().trim().into()
    }
    struct Fixture {
        _tmp: tempfile::TempDir,
        paths: RunPaths,
        node: NodeId,
        repo: PathBuf,
        checkout: PathBuf,
    }
    impl Fixture {
        fn new() -> Self {
            Self::new_internal(false)
        }
        fn new_with_pi() -> Self {
            Self::new_internal(true)
        }
        fn new_internal(with_pi: bool) -> Self {
            let tmp = tempfile::tempdir_in("/var/tmp").unwrap();
            let repo = tmp.path().join("repo");
            fs::create_dir(&repo).unwrap();
            git(&repo, &["init", "-b", "main"]);
            git(&repo, &["config", "user.email", "test@example.invalid"]);
            git(&repo, &["config", "user.name", "Test"]);
            fs::write(repo.join("base"), "base").unwrap();
            git(&repo, &["add", "."]);
            git(&repo, &["commit", "-m", "base"]);
            let checkout = tmp.path().join("worker");
            git(
                &repo,
                &[
                    "worktree",
                    "add",
                    "-b",
                    "wt/worker",
                    checkout.to_str().unwrap(),
                ],
            );
            fs::write(checkout.join("change"), "change").unwrap();
            git(&checkout, &["add", "."]);
            git(&checkout, &["commit", "-m", "worker"]);
            let home = tmp.path().join("state");
            let runs = home.join("runs");
            let dir = runs.join("01jxsnap000000000000000000");
            for p in [&home, &runs, &dir] {
                fs::create_dir(p).unwrap();
                use std::os::unix::fs::PermissionsExt;
                fs::set_permissions(p, fs::Permissions::from_mode(0o700)).unwrap();
            }
            let paths = RunPaths::new(dir, "01jxsnap000000000000000000").unwrap();
            let fence = writer_fence::create(&paths).unwrap();
            append_and_apply_event(
                &paths,
                "run.created",
                None,
                None,
                json!({
                    "kind":"spinoff", "lifecycle":"interactive", "agent_owner":"caller",
                    "title":"test", "source_repo":repo, "source_branch":"main", "writer_fence":fence
                }),
            )
            .unwrap();
            let node = NodeId::parse_str("n-0001").unwrap();
            append_and_apply_event(
                &paths,
                "node.created",
                Some(&node),
                None,
                json!({
                    "kind":"spinoff", "branch":"wt/worker", "worktree_path":checkout
                }),
            )
            .unwrap();
            if with_pi {
                use std::os::unix::fs::{MetadataExt, PermissionsExt};
                let store =
                    Path::new(&std::env::var_os("HOME").unwrap()).join(".pi/agent/sessions");
                create_private_store(&store);
                let id = "b30d3508-a8d4-4aa7-bafa-7f5dfef72014";
                let timestamp = "2026-08-01T10:20:30.000Z";
                let path = store.join(format!(
                    "{}_{}.jsonl",
                    timestamp.replace([':', '.'], "-"),
                    id
                ));
                fs::write(&path, format!("{{\"type\":\"session\",\"version\":3,\"id\":\"{id}\",\"timestamp\":\"{timestamp}\",\"cwd\":\"{}\"}}\n", checkout.display())).unwrap();
                fs::set_permissions(&path, fs::Permissions::from_mode(0o600)).unwrap();
                append_and_apply_event(
                    &paths,
                    "caller.pi.lifecycle",
                    Some(&node),
                    None,
                    json!({"generation":1,"pi_session_id":id,"state":"reserved","reason":null}),
                )
                .unwrap();
                let meta = fs::metadata(&path).unwrap();
                append_and_apply_event(
                    &paths,
                    "caller.pi.session_bound",
                    Some(&node),
                    None,
                    json!({"pi_session_id":id,"session_path":path,"original_cwd":checkout,
                        "file_dev":meta.dev(),"file_ino":meta.ino(),"generation":1}),
                )
                .unwrap();
                append_and_apply_event(
                    &paths,
                    "caller.pi.lifecycle",
                    Some(&node),
                    None,
                    json!({"generation":1,"pi_session_id":id,"session_path":path,
                        "state":"started","reason":null}),
                )
                .unwrap();
            }
            writer_fence::record_intent(
                &paths,
                &node,
                "merge-key",
                SettlementOperation::Merge,
                "test",
                None,
                false,
            )
            .unwrap();
            Self {
                _tmp: tmp,
                paths,
                node,
                repo,
                checkout,
            }
        }
        fn drive(&self, key: &str) -> Result<u64, CliError> {
            execute_caller_merge(
                &self.paths,
                &self.node,
                key,
                None,
                OnRebaseConflict::LeaveForWorker,
            )
        }
    }
    #[test]
    fn caller_salvage_aborts_the_rebase_it_started_on_conflict() {
        let f = Fixture::new();
        fs::write(f.repo.join("change"), "source").unwrap();
        git(&f.repo, &["add", "."]);
        git(&f.repo, &["commit", "-m", "source"]);
        let main = git(&f.repo, &["rev-parse", "main"]);
        let worker = git(&f.repo, &["rev-parse", "wt/worker"]);
        let err = execute_caller_merge(
            &f.paths,
            &f.node,
            "merge-key",
            None,
            OnRebaseConflict::Abort,
        )
        .unwrap_err();
        assert_eq!(err.code, "merge_failed", "{}", err.message);
        assert_eq!(err.details.as_deref().unwrap()["rebase"], "aborted");
        assert_eq!(git(&f.repo, &["rev-parse", "main"]), main);
        assert_eq!(git(&f.checkout, &["rev-parse", "HEAD"]), worker);
        assert_eq!(
            git(&f.checkout, &["symbolic-ref", "--short", "HEAD"]),
            "wt/worker"
        );
        assert!(!rebase_in_progress(&git_bin(), &f.checkout));
        assert_eq!(git(&f.checkout, &["status", "--porcelain"]), "");
    }
    #[test]
    fn actual_caller_driver_records_linked_transaction_and_reports_only_under_lease() {
        let f = Fixture::new();
        assert_eq!(f.drive("wrong").unwrap_err().code, "settlement_conflict");
        let old = git(&f.repo, &["rev-parse", "main"]);
        let worker = git(&f.repo, &["rev-parse", "wt/worker"]);
        let fd = fs::OpenOptions::new()
            .read(true)
            .write(true)
            .open(f.paths.root.join("writer.lock"))
            .unwrap();
        assert_eq!(
            unsafe { libc::flock(fd.as_raw_fd(), libc::LOCK_SH | libc::LOCK_NB) },
            0
        );
        assert_eq!(f.drive("merge-key").unwrap_err().code, "writer_active");
        assert_eq!(git(&f.repo, &["rev-parse", "main"]), old);
        drop(fd);
        let report_seq = f.drive("merge-key").unwrap();
        assert_ne!(old, git(&f.repo, &["rev-parse", "main"]));
        assert_eq!(git(&f.repo, &["rev-parse", "main"]), worker);
        let events = read_all_events(&f.paths.events()).unwrap();
        let intent = read_manifest_opt(&f.paths)
            .unwrap()
            .unwrap()
            .caller_settlement_intent
            .unwrap();
        let started = events.iter().find(|e| e.kind == "merge.started").unwrap();
        let txn: MergeTxn = serde_json::from_value(started.data.clone()).unwrap();
        let link = txn.caller_authority.unwrap();
        assert_eq!(
            (link.intent_seq, link.intent_key.as_str(), link.writer_ino),
            (intent.seq, intent.key.as_str(), intent.writer_ino)
        );
        assert_eq!((txn.expected_source_oid, txn.worker_oid), (old, worker));
        assert_eq!(
            events.iter().find(|e| e.seq == report_seq).unwrap().kind,
            "node.report"
        );
        assert!(f.checkout.exists()); // no caller teardown until supervisor is fenced
    }
    #[test]
    fn caller_driver_crash_after_ref_preserves_intent_and_transaction() {
        let f = Fixture::new();
        let old = git(&f.repo, &["rev-parse", "main"]);
        let child = Command::new(std::env::current_exe().unwrap())
            .arg("--exact")
            .arg("run::merge::caller_merge_tests::crash_child")
            .env("TASKFLEET_CALLER_CRASH_FIXTURE", &f.paths.root)
            .env("TASKFLEET_TEST_CALLER_MERGE_CRASH_AFTER_REF", "1")
            .status()
            .unwrap();
        assert_eq!(child.code(), Some(75));
        assert_ne!(git(&f.repo, &["rev-parse", "main"]), old);
        let node = read_node_opt(&f.paths, &f.node).unwrap().unwrap();
        let txn = node.pending_merge.unwrap();
        let intent = read_manifest_opt(&f.paths)
            .unwrap()
            .unwrap()
            .caller_settlement_intent
            .unwrap();
        assert_eq!(
            txn.caller_authority.as_ref().unwrap().intent_seq,
            intent.seq
        );
        assert!(!node.status.is_terminal());
        assert_eq!(
            merge_recovery::recover_node(&f.paths, &f.node, &git_bin()),
            merge_recovery::Recovery::Completed
        );
        assert!(f.checkout.exists());
        assert!(read_all_events(&f.paths.events())
            .unwrap()
            .iter()
            .any(|e| e.kind == "node.report"));
    }
    #[test]
    fn supervisor_git_only_cleanup_from_real_producer() {
        let f = Fixture::new();
        f.drive("merge-key").unwrap();
        append_and_apply_event(&f.paths, "run.status", None, None, json!({"status":"done"}))
            .unwrap();
        let fd = fs::OpenOptions::new()
            .read(true)
            .write(true)
            .open(f.paths.root.join("writer.lock"))
            .unwrap();
        assert_eq!(
            unsafe { libc::flock(fd.as_raw_fd(), libc::LOCK_SH | libc::LOCK_NB) },
            0
        );
        assert!(!cleanup::cleanup_terminal_nodes(&f.paths));
        assert!(f.checkout.exists());
        drop(fd);
        assert!(cleanup::cleanup_terminal_nodes(&f.paths));
        assert!(!f.checkout.exists());
        assert!(merge_recovery::read_oid("git", f.repo.to_str().unwrap(), "wt/worker").is_none());
        assert!(f.paths.root.join("writer.lock").exists());
    }

    #[test]
    fn supervisor_crashed_producer_recovers_then_cleans() {
        let f = Fixture::new();
        let child = Command::new(std::env::current_exe().unwrap())
            .arg("--exact")
            .arg("run::merge::caller_merge_tests::crash_child")
            .env("TASKFLEET_CALLER_CRASH_FIXTURE", &f.paths.root)
            .env("TASKFLEET_TEST_CALLER_MERGE_CRASH_AFTER_REF", "1")
            .status()
            .unwrap();
        assert_eq!(child.code(), Some(75));
        assert_eq!(
            merge_recovery::recover_node(&f.paths, &f.node, &git_bin()),
            merge_recovery::Recovery::Completed
        );
        append_and_apply_event(&f.paths, "run.status", None, None, json!({"status":"done"}))
            .unwrap();
        assert!(cleanup::cleanup_terminal_nodes(&f.paths));
        assert!(!f.checkout.exists());
    }

    #[test]
    fn forged_report_without_transaction_cannot_clean_caller() {
        let f = Fixture::new();
        // A report marker is not a substitute for a linked merge.started event,
        // even when Git happens to have integrated the worker ref.
        git(&f.repo, &["merge", "--ff-only", "wt/worker"]);
        let mut report = json!({"success":true,"summary":"forged", "via":"explicit-merge"});
        taskfleet_core::ReportOrigin::RunMerge {
            op_id: Some("not-a-transaction".into()),
            worker_oid: Some(git(&f.repo, &["rev-parse", "wt/worker"])),
            integrated_oid: None,
        }
        .stamp(&mut report);
        append_and_apply_event(&f.paths, "node.report", Some(&f.node), None, report).unwrap();
        append_and_apply_event(&f.paths, "run.status", None, None, json!({"status":"done"}))
            .unwrap();
        assert!(!cleanup::cleanup_terminal_nodes(&f.paths));
        assert!(f.checkout.exists());
        assert!(read_all_events(&f.paths.events())
            .unwrap()
            .iter()
            .any(|e| e.kind == "cleanup.branch_preserved"));
    }

    #[test]
    fn cleanup_refuses_changed_checkout_or_writer_inode() {
        let f = Fixture::new();
        f.drive("merge-key").unwrap();
        append_and_apply_event(&f.paths, "run.status", None, None, json!({"status":"done"}))
            .unwrap();
        git(&f.checkout, &["switch", "--detach"]);
        assert!(!cleanup::cleanup_terminal_nodes(&f.paths));
        assert!(f.checkout.exists());
        git(&f.checkout, &["switch", "wt/worker"]);
        fs::rename(
            f.paths.root.join("writer.lock"),
            f.paths.root.join("old.lock"),
        )
        .unwrap();
        fs::write(f.paths.root.join("writer.lock"), "").unwrap();
        assert!(!cleanup::cleanup_terminal_nodes(&f.paths));
        assert!(f.checkout.exists());
    }

    #[test]
    fn native_history_survives_git_only_cleanup_and_missing_history_preserves() {
        // HOME is process-global. Run the real producer/consumer in an isolated
        // test process rather than changing the parallel nextest worker's HOME.
        let home = private_home();
        let child = Command::new(std::env::current_exe().unwrap())
            .arg("--exact")
            .arg("run::merge::caller_merge_tests::native_history_child")
            .env("TASKFLEET_CALLER_HISTORY_FIXTURE", "1")
            .env("HOME", home.path())
            .status()
            .unwrap();
        assert!(child.success());
    }

    #[test]
    fn native_history_child() {
        if std::env::var_os("TASKFLEET_CALLER_HISTORY_FIXTURE").is_none() {
            return;
        }
        use std::os::unix::fs::MetadataExt;
        let f = Fixture::new_with_pi();
        let binding = read_node_opt(&f.paths, &f.node)
            .unwrap()
            .unwrap()
            .caller_pi_session
            .unwrap();
        let path = Path::new(&binding.session_path);
        let meta = fs::metadata(path).unwrap();
        assert_eq!(
            f.drive("merge-key").unwrap(),
            read_all_events(&f.paths.events())
                .unwrap()
                .iter()
                .find(|e| e.kind == "node.report")
                .unwrap()
                .seq
        );
        append_and_apply_event(&f.paths, "run.status", None, None, json!({"status":"done"}))
            .unwrap();
        let moved = path.with_extension("held");
        fs::rename(path, &moved).unwrap();
        assert!(!cleanup::cleanup_terminal_nodes(&f.paths));
        assert!(f.checkout.exists());
        fs::rename(&moved, path).unwrap();
        let replaced = path.with_extension("original");
        fs::rename(path, &replaced).unwrap();
        fs::copy(&replaced, path).unwrap();
        assert!(!cleanup::cleanup_terminal_nodes(&f.paths));
        assert!(f.checkout.exists());
        fs::remove_file(path).unwrap();
        fs::rename(&replaced, path).unwrap();
        assert!(cleanup::cleanup_terminal_nodes(&f.paths));
        assert!(!f.checkout.exists());
        assert_eq!(fs::metadata(path).unwrap().ino(), meta.ino());
        assert!(fs::read_to_string(path)
            .unwrap()
            .contains(&binding.pi_session_id));
    }

    #[test]
    fn crash_child() {
        let Ok(root) = std::env::var("TASKFLEET_CALLER_CRASH_FIXTURE") else {
            return;
        };
        let paths = RunPaths::new(&root, "01jxsnap000000000000000000").unwrap();
        let node = NodeId::parse_str("n-0001").unwrap();
        execute_caller_merge(
            &paths,
            &node,
            "merge-key",
            None,
            OnRebaseConflict::LeaveForWorker,
        )
        .unwrap();
        panic!("crash injection did not fire");
    }
    #[test]
    fn caller_driver_refuses_replaced_writer_and_changed_checkout() {
        let f = Fixture::new();
        git(&f.checkout, &["switch", "--detach"]);
        assert_eq!(f.drive("merge-key").unwrap_err().code, "checkout_mismatch");
        git(&f.checkout, &["switch", "wt/worker"]);
        fs::rename(
            f.paths.root.join("writer.lock"),
            f.paths.root.join("old.lock"),
        )
        .unwrap();
        fs::write(f.paths.root.join("writer.lock"), "").unwrap();
        assert_eq!(
            f.drive("merge-key").unwrap_err().code,
            "writer_fence_unavailable"
        );
        assert!(!read_all_events(&f.paths.events())
            .unwrap()
            .iter()
            .any(|e| e.kind == "merge.started"));
    }
}

#[cfg(test)]
mod native_evidence_tests {
    use super::*;
    use taskfleet_core::RunPaths;

    const ID: &str = "01jxsnap000000000000000000";

    fn git(repo: &Path, args: &[&str]) -> String {
        let out = Command::new("git")
            .arg("-C")
            .arg(repo)
            .args(args)
            .output()
            .unwrap();
        assert!(
            out.status.success(),
            "git {args:?}: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        String::from_utf8(out.stdout).unwrap().trim().into()
    }

    #[test]
    fn native_crash_child() {
        if std::env::var_os("TASKFLEET_TEST_NATIVE_MERGE_CRASH").is_none() {
            return;
        }
        execute(&Args {
            run_id: ID.into(),
            source: Some("main".into()),
            node_id: None,
            report_file: None,
            settlement_key: None,
            actor: None,
            dry_run: false,
            spec: &OutputSpec::default(),
            warnings: &[],
        })
        .unwrap();
        panic!("expected crash injection");
    }

    #[test]
    fn native_producer_recovery_retains_rebased_oid_not_later_source_tip() {
        let tmp = tempfile::tempdir().unwrap();
        crash_round_trip(tmp.path(), "ref", 77);
    }

    #[test]
    fn native_prepared_evidence_alone_does_not_authorize_completion() {
        let tmp = tempfile::tempdir().unwrap();
        crash_round_trip(tmp.path(), "prepared", 76);
    }

    #[test]
    fn native_merge_evidence_under_symlinked_temp_root() {
        let tmp = tempfile::tempdir().unwrap();
        let real = tmp.path().join("real");
        std::fs::create_dir(&real).unwrap();
        let alias = tmp.path().join("alias");
        std::os::unix::fs::symlink(&real, &alias).unwrap();
        crash_round_trip(&alias, "ref", 77);
    }

    fn crash_round_trip(root: &Path, point: &str, code: i32) {
        // Git registers the physical checkout path, as the real launcher does.
        let root = root.canonicalize().unwrap();
        let repo = root.join("repo");
        std::fs::create_dir(&repo).unwrap();
        git(&repo, &["init", "-q", "-b", "main"]);
        git(&repo, &["config", "user.email", "fixture@example.invalid"]);
        git(&repo, &["config", "user.name", "Fixture"]);
        std::fs::write(repo.join("BASE"), "base").unwrap();
        git(&repo, &["add", "."]);
        git(&repo, &["commit", "-qm", "base"]);
        let base = git(&repo, &["rev-parse", "HEAD"]);
        let checkout = root.join("worker");
        git(
            &repo,
            &[
                "worktree",
                "add",
                "-b",
                "wt/worker",
                checkout.to_str().unwrap(),
            ],
        );
        std::fs::write(checkout.join("WORK"), "work\n").unwrap();
        git(&checkout, &["add", "."]);
        git(&checkout, &["commit", "-qm", "work"]);
        let worker = git(&checkout, &["rev-parse", "HEAD"]);
        std::fs::write(repo.join("SOURCE"), "source").unwrap();
        git(&repo, &["add", "."]);
        git(&repo, &["commit", "-qm", "source advance"]);
        let expected = git(&repo, &["rev-parse", "HEAD"]);
        let home = root.join("home");
        let dir = home.join("runs").join(ID);
        std::fs::create_dir_all(&dir).unwrap();
        let paths = RunPaths::new(dir, ID).unwrap();
        let nid = NodeId::parse_str("n-0001").unwrap();
        append_and_apply_event(
            &paths,
            "run.created",
            None,
            None,
            json!({"kind":"spinoff", "lifecycle":"interactive", "title":"native",
                "source_repo":repo, "source_branch":"main"}),
        )
        .unwrap();
        append_and_apply_event(
            &paths,
            "node.created",
            Some(&nid),
            None,
            json!({"kind":"spinoff", "branch":"wt/worker", "worktree_path":checkout,
                "base_sha":base}),
        )
        .unwrap();
        // The native driver reaches the crash points with only its declared Git
        // dependency. No installed harness, user manager, tmux or workmux may run.
        let bin = root.join("bin");
        std::fs::create_dir(&bin).unwrap();
        let git_exe = std::env::split_paths(&std::env::var_os("PATH").unwrap())
            .map(|dir| dir.join("git"))
            .find(|path| path.is_file())
            .unwrap();
        std::os::unix::fs::symlink(git_exe, bin.join("git")).unwrap();
        let child = Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "run::merge::native_evidence_tests::native_crash_child",
            ])
            .env("TASKFLEET_HOME", &home)
            .env("HOME", &home)
            .env("PATH", &bin)
            .env("TASKFLEET_TEST_NATIVE_MERGE_CRASH", point)
            .env_remove("TMUX")
            .status()
            .unwrap();
        assert_eq!(child.code(), Some(code));
        let events = read_all_events(&paths.events()).unwrap();
        assert!(!events
            .iter()
            .any(|e| e.kind == "merge.rebased" || e.kind == "node.report"));
        let proof = events
            .iter()
            .find(|e| e.kind == "merge.native_prepared")
            .unwrap();
        let tip = proof.data["integrated_oid"].as_str().unwrap();
        assert_ne!(tip, worker);
        let node = read_node_opt(&paths, &nid).unwrap().unwrap();
        let txn = node.pending_merge.unwrap();
        assert!(txn.caller_authority.is_none());
        assert_eq!(proof.data["op_id"], txn.op_id);
        if point == "prepared" {
            assert_eq!(git(&repo, &["rev-parse", "main"]), expected);
            assert!(matches!(
                merge_recovery::recover_node(&paths, &nid, "git"),
                merge_recovery::Recovery::Rejected { .. }
            ));
            assert!(read_node_opt(&paths, &nid)
                .unwrap()
                .unwrap()
                .last_report
                .is_none());
            assert!(checkout.exists());
            return;
        }
        // Later source work is not the historic result. No current worker ref
        // is needed to recover or inspect the recorded operation.
        git(&repo, &["commit", "--allow-empty", "-qm", "later"]);
        assert_ne!(git(&repo, &["rev-parse", "main"]), tip);
        assert_eq!(
            merge_recovery::recover_node(&paths, &nid, "git"),
            merge_recovery::Recovery::Completed
        );
        let report = read_node_opt(&paths, &nid)
            .unwrap()
            .unwrap()
            .last_report
            .unwrap();
        assert_eq!(report["origin"]["integrated_oid"], tip);
        assert_eq!(report["origin"]["worker_oid"], worker);
        assert_eq!(report["origin"]["op_id"], txn.op_id);
        append_and_apply_event(&paths, "run.status", None, None, json!({"status":"done"})).unwrap();
        assert!(cleanup::cleanup_terminal_nodes(&paths));
        assert!(!checkout.exists());
        assert!(merge_recovery::read_oid("git", repo.to_str().unwrap(), "wt/worker").is_none());
        assert_eq!(
            merge_recovery::recover_node(&paths, &nid, "git"),
            merge_recovery::Recovery::NothingPending
        );
        assert_eq!(
            read_node_opt(&paths, &nid)
                .unwrap()
                .unwrap()
                .last_report
                .unwrap(),
            report
        );
        let range = format!("{expected}..{tip}");
        assert_eq!(git(&repo, &["rev-list", "--count", &range]), "1");
        assert_eq!(git(&repo, &["diff", "--name-only", &range]), "WORK");
    }
}
