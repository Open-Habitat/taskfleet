//! `run cancel` — thin wrapper over [`taskfleet_core::cancel_run`] (whole run) and
//! [`taskfleet_core::cancel_node`] (a single live node, `--node <id>`).
//!
//! All the cancel semantics (single-lock transaction, terminal-run refusal,
//! convergent re-cancel, honest node accounting, log-authoritative node
//! resolution) live in core. This file resolves the run, dispatches to the
//! whole-run or per-node path, and translates the core outcome / errors into
//! the CLI's envelope.

use std::collections::{HashMap, HashSet, VecDeque};
use std::path::Path;

use serde::Serialize;
use serde_json::json;

use taskfleet_core::{
    cancel_node, cancel_run, read_manifest_opt, AgentOwner, CancelOutcome, Kind, NodeCancelOutcome,
    NodeId, RunId, RunLock, RunPaths, Status,
};

use crate::error::CliError;
use crate::output::{self, OutputFormat, OutputSpec};
use crate::run::{from_core, parse_node_id, run_paths_from_cli_arg, runs_root, status_kebab};

#[derive(Serialize)]
struct LiveChildRef {
    run_id: String,
    title: String,
    status: String,
}

#[derive(Serialize)]
struct CancelPayload {
    run_id: String,
    cancelled_nodes: Vec<String>,
    nodes_already_terminal: Vec<String>,
    already_cancelled: bool,
    /// Live runs started from this one by `created_by_run_id` or
    /// `parent_run_id`, at any depth. Plain cancel does not stop them.
    live_children: Vec<LiveChildRef>,
}

#[derive(Clone)]
struct ScannedRun {
    run_id: RunId,
    paths: RunPaths,
    title: String,
    status: Status,
    kind: Kind,
    agent_owner: AgentOwner,
    transport_terminal: bool,
    conversation: bool,
    resident: bool,
    created_by_run_id: Option<RunId>,
    parent_run_id: Option<RunId>,
}

enum TreeAction {
    AlreadyEnded,
    Stopped,
    Cancelled { nodes: Vec<NodeId>, mutated: bool },
    NotStopped { reason: String },
}

struct TreeEntry {
    info: ScannedRun,
    depth: usize,
    action: TreeAction,
}

#[derive(Serialize)]
struct TreeRunOutcome {
    run_id: String,
    title: String,
    depth: usize,
    parent_run_id: Option<String>,
    created_by_run_id: Option<String>,
    status: String,
    outcome: &'static str,
    proven_ended: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    reason: Option<String>,
}

#[derive(Serialize)]
struct CancelTreePayload {
    run_id: String,
    dry_run: bool,
    complete: bool,
    runs: Vec<TreeRunOutcome>,
}

/// Per-node (`--node`) cancel payload — distinct from the whole-run shape so an
/// AI caller can tell them apart without inferring intent from the flag it sent.
#[derive(Serialize)]
struct NodeCancelPayload {
    run_id: String,
    node: String,
    /// True when this call settled the node terminally cancelled (fresh append
    /// or crash-convergence). False on an idempotent already-terminal no-op.
    cancelled: bool,
    /// True when the node was already terminal on entry — a clean idempotent
    /// no-op, not a fresh cancel.
    already_terminal: bool,
    /// The terminal status the run was rolled up to when this cancel settled the
    /// LAST live node (`cancelled` / `failed`), or `null` when siblings remain
    /// live (the run stays live). Lets an AI caller detect terminalization
    /// without a follow-up `run show`.
    run_rolled_up_to: Option<String>,
}

#[allow(clippy::too_many_arguments)]
pub fn run(
    run_id: &str,
    node_arg: Option<&str>,
    with_children: bool,
    dry_run: bool,
    note: Option<&str>,
    settlement_key: Option<&str>,
    spec: &OutputSpec,
    warnings: &[String],
) -> Result<(), CliError> {
    // Validate a `--node` argument's format up front (before any lock/side
    // effect), so a malformed id is a loud `invalid_id` rather than a silent
    // no-match. The run's node SET is still resolved log-authoritatively in core.
    let node_id = match node_arg {
        Some(n) => Some(parse_node_id(n)?),
        None => None,
    };
    if (with_children || dry_run) && node_id.is_some() {
        return Err(CliError::user(
            "invalid_arguments",
            "--with-children and --dry-run cannot be combined with --node",
        ));
    }

    let root = crate::home::root_dir()?;
    let paths = run_paths_from_cli_arg(&root, run_id)?;
    // `run_id` may have been an unambiguous prefix; from here on report the full
    // resolved id so payloads/messages never echo a partial id back to the user.
    let run_id = paths.run_id.as_str();

    // Friendly `run_not_found` (exit 1) for a missing manifest, BEFORE taking
    // the lock — and, importantly, before core calls `RunLock::acquire`, which
    // would create `<run-dir>/.lock` (and its parent) as a side effect for a
    // bogus run-id. This pre-check is best-effort, not authoritative: if the run
    // is deleted in the window between here and the lock, core's own manifest
    // read fails with a NotFound I/O error, which the matches below map back to
    // the same `run_not_found` envelope so the race can't leak an `io_error`.
    // A resident (ADR 0003) is cancelled outside any in-flight resume, land,
    // or idle expiry, so no worker is started after the run settles. A dry run
    // changes nothing and takes no resident operation lock.
    let _resident_lock = if dry_run || with_children {
        None
    } else {
        match read_manifest_opt(&paths) {
            Ok(Some(m)) if m.resident.is_some() || !m.transport.is_terminal() => {
                Some(crate::run::resident::ResidentLock::acquire(
                    &paths,
                    std::time::Duration::from_secs(150),
                )?)
            }
            _ => None,
        }
    };
    match read_manifest_opt(&paths).map_err(from_core)? {
        None => return Err(run_not_found(run_id)),
        // A run recorded under a removed kind is read-only (ADR §D7) — refuse
        // before core appends its cancel events and rewrites the manifest
        // (which would overwrite the legacy kind with `"unknown"`).
        Some(m) => {
            crate::run::reject_legacy_kind(m.kind, paths.run_id.as_str())?;
            if m.conversation.is_some() {
                return Err(CliError::user(
                    "conversation_target_required",
                    "End requires the complete --target from run show",
                ));
            }
            if m.agent_owner == taskfleet_core::AgentOwner::Caller {
                if with_children || dry_run {
                    return Err(CliError::user(
                        "with_children_unsupported",
                        "tree cancellation is not defined for caller-owned runs",
                    ));
                }
                return cancel_caller(
                    &paths,
                    node_id.as_ref(),
                    note,
                    settlement_key,
                    spec,
                    warnings,
                );
            }
            if settlement_key.is_some() {
                return Err(CliError::user(
                    "invalid_settlement_key",
                    "--settlement-key is only for caller-owned runs",
                ));
            }
            if (with_children || dry_run) && !m.transport.is_terminal() {
                return Err(CliError::user(
                    "with_children_unsupported",
                    "--with-children supports terminal transport runs only",
                ));
            }
            #[cfg(target_os = "linux")]
            if !dry_run && !with_children && !m.transport.is_terminal() {
                let nid = node_id.unwrap_or_else(|| parse_node_id("n-0001").expect("default node"));
                let settled = crate::run::structured_owner::worker_cancel(&paths, &nid, note)?;
                if spec.format == OutputFormat::Text {
                    println!(
                        "run {run_id}: {}; worktree preserved",
                        if settled {
                            "cancelled"
                        } else {
                            "cancellation recorded; waiting for verified shutdown"
                        }
                    );
                    return Ok(());
                }
                return output::emit_envelope(
                    &json!({"run_id":run_id,"node_id":nid,"cancelled":settled,"cancellation_requested":true,"preserved_work":true}),
                    spec,
                    warnings,
                );
            }
            if !dry_run {
                crate::run::require_writer_fence(&m)?;
            }
        }
    }

    if dry_run || with_children {
        return run_tree(&root, &paths, dry_run, note, spec, warnings);
    }

    if let Some(node_id) = node_id {
        let outcome = match try_cancel_node(&paths, &node_id, note) {
            Ok(o) => o,
            // A Done/Failed run can't be cancelled node-by-node either — mirror
            // the whole-run refusal so the CLI never claims a transition the
            // reducer would drop.
            Err(taskfleet_core::Error::RunAlreadyTerminal { status }) => {
                let s = status_kebab(status);
                return Err(CliError::user(
                    "run_already_terminal",
                    format!("run is {s}, cannot cancel"),
                )
                .with_invalid_value(s)
                .with_expected(json!(["running", "pending", "blocked"])));
            }
            // The named node isn't in this run's log — a caller error, mapped to
            // the same `node_not_found` code `run merge` uses.
            Err(taskfleet_core::Error::NodeNotFound { node_id }) => {
                return Err(CliError::user(
                    "node_not_found",
                    format!("no node {node_id} in run {run_id}"),
                )
                .with_invalid_value(node_id));
            }
            Err(taskfleet_core::Error::Io { source, .. })
                if source.kind() == std::io::ErrorKind::NotFound =>
            {
                return Err(run_not_found(run_id));
            }
            Err(e) => return Err(from_core(e)),
        };
        stop_cancelled_workers(&paths, std::iter::once(&node_id))?;
        return emit_node(run_id, &outcome, spec, warnings);
    }

    let outcome = match try_cancel_run(&paths, note) {
        Ok(o) => o,
        // A Done/Failed run can't be cancelled: refusing here is honest where
        // the old path appended events the reducer then dropped while still
        // printing success.
        Err(taskfleet_core::Error::RunAlreadyTerminal { status }) => {
            let s = status_kebab(status);
            return Err(CliError::user(
                "run_already_terminal",
                format!("run is {s}, cannot cancel"),
            )
            .with_invalid_value(s)
            .with_expected(json!(["running", "pending", "blocked"])));
        }
        // The run vanished between the pre-check and the lock: report it as the
        // same missing-run condition rather than a generic system I/O error.
        Err(taskfleet_core::Error::Io { source, .. })
            if source.kind() == std::io::ErrorKind::NotFound =>
        {
            return Err(run_not_found(run_id));
        }
        Err(e) => return Err(from_core(e)),
    };

    stop_cancelled_workers(
        &paths,
        outcome
            .nodes_cancelled
            .iter()
            .chain(&outcome.nodes_already_terminal),
    )?;
    match live_descendants(&root, &paths.run_id) {
        Ok(live_children) => emit(run_id, &outcome, &live_children, spec, warnings),
        Err(error) => {
            let mut output_warnings = warnings.to_vec();
            output_warnings.push(format!(
                "live child discovery failed; child runs may exist: {}",
                error.message
            ));
            emit(run_id, &outcome, &[], spec, &output_warnings)
        }
    }
}

/// Cancellation is durable before signalling. Include previously cancelled
/// nodes so a repeat converges if the first CLI died before stopping them.
/// The supervisor remains responsible for checkout and window teardown.
fn stop_cancelled_workers<'a>(
    paths: &taskfleet_core::RunPaths,
    ids: impl Iterator<Item = &'a NodeId>,
) -> Result<(), CliError> {
    use taskfleet_core::{read_node_opt, RunLock, Status};
    let nodes = RunLock::with_shared_lock(&paths.lock(), || {
        let mut nodes = Vec::new();
        for id in ids {
            if let Some(node) = read_node_opt(paths, id)? {
                if node.status == Status::Cancelled {
                    nodes.push(node);
                }
            }
        }
        Ok(nodes)
    })
    .map_err(from_core)?;
    let mut failures = Vec::new();
    for node in &nodes {
        if let Err(error) = super::worker::stop_worker(node) {
            failures.push(error.message);
        }
    }
    if failures.is_empty() {
        Ok(())
    } else {
        Err(CliError::system(
            "worker_stop_failed",
            format!(
                "cancellation was recorded for run {}, but worker shutdown was not confirmed: {}",
                paths.run_id,
                failures.join("; ")
            ),
        ))
    }
}

/// The lease is held until both terminal events are durable. Intent is sticky:
/// an active Pi only leaves a recoverable intent, never a terminal run.
fn cancel_caller(
    paths: &taskfleet_core::RunPaths,
    selected_node: Option<&NodeId>,
    note: Option<&str>,
    key: Option<&str>,
    spec: &OutputSpec,
    warnings: &[String],
) -> Result<(), CliError> {
    use taskfleet_core::schema::SettlementOperation;
    use taskfleet_core::{read_all_events, read_node_opt, RunLock, Status};
    if selected_node.is_some() {
        return Err(CliError::user(
            "invalid_node",
            "caller-owned cancellation must settle the whole single-node run",
        ));
    }
    let key = key.ok_or_else(|| {
        CliError::user(
            "invalid_settlement_key",
            "caller-owned cancellation requires --settlement-key",
        )
    })?;
    let note = note.filter(|s| !s.trim().is_empty()).ok_or_else(|| {
        CliError::user(
            "invalid_note",
            "caller-owned cancellation requires a nonblank --note",
        )
    })?;
    let run_id = paths.run_id.as_str();
    let nid = parse_node_id("n-0001")?;
    let recovery = || {
        format!(
            "taskfleet run cancel {run_id} --settlement-key {} --note {}",
            shell_quote(key),
            shell_quote(note)
        )
    };
    let intent = crate::run::writer_fence::record_intent(
        paths,
        &nid,
        key,
        SettlementOperation::Cancel,
        "caller-cli",
        Some(note),
        false,
    )?;
    let lease = crate::run::writer_fence::acquire_exclusive(paths, &intent).map_err(|e| {
        e.with_details(json!({
            "run_id":run_id,"phase":"intent-recorded","intent_seq":intent.seq,
            "recovery_command":recovery(),
        }))
    })?;
    // Do not use the ordinary CLI's unlocked manifest pre-check as authority.
    // Validate the creation ledger, checkout, native generation/history and all
    // log-visible nodes while holding EX; never turn an unrelated report into a cancel.
    let guard = RunLock::acquire_existing(&paths.lock()).map_err(from_core)?;
    taskfleet_core::replay_unapplied_unlocked(&guard.witness(), paths).map_err(from_core)?;
    lease.revalidate_unlocked(paths, &intent)?;
    let manifest = taskfleet_core::read_manifest(paths).map_err(from_core)?;
    let n = read_node_opt(paths, &nid)
        .map_err(from_core)?
        .ok_or_else(|| CliError::user("writer_uncertain", "caller node projection missing"))?;
    let facts = taskfleet_core::read_node_status_facts(paths, None).map_err(from_core)?;
    if facts.len() != 1 || facts[0].node_id != nid || manifest.node_count != 1 {
        return Err(CliError::user(
            "writer_uncertain",
            "caller cancellation requires exactly one recorded node",
        ));
    }
    if !matches!(
        manifest.status,
        Status::Pending | Status::Running | Status::Blocked | Status::Cancelled
    ) || (n.status.is_terminal() && n.status != Status::Cancelled)
        || (manifest.status == Status::Cancelled && n.status != Status::Cancelled)
    {
        return Err(CliError::user(
            "settlement_conflict",
            "caller run already settled by a different outcome",
        ));
    }
    // Reject unrelated failed/done reports even if their projection was torn.
    let events = read_all_events(&paths.events()).map_err(from_core)?;
    if events.iter().any(|e| {
        e.node_id.as_ref() == Some(&nid)
            && e.kind == "node.report"
            && e.data.get("cancelled") != Some(&json!(true))
    }) {
        return Err(CliError::user(
            "settlement_conflict",
            "caller node has an unrelated terminal report",
        ));
    }
    if manifest.status == Status::Cancelled {
        drop(guard);
        let authority = crate::run::merge::CallerMergeAuthority::acquire_with_lease(
            paths,
            intent.clone(),
            lease,
        );
        let repo = manifest
            .source_repo
            .as_deref()
            .ok_or_else(|| CliError::user("checkout_mismatch", "source repo missing"))?;
        let source = manifest
            .source_branch
            .as_deref()
            .ok_or_else(|| CliError::user("checkout_mismatch", "source branch missing"))?;
        authority.verify(&n, repo, source)?;
        return emit(
            run_id,
            &taskfleet_core::CancelOutcome {
                run_was_already_cancelled: true,
                nodes_cancelled: vec![],
                nodes_already_terminal: vec![nid],
            },
            &[],
            spec,
            warnings,
        );
    }
    drop(guard);
    let authority =
        crate::run::merge::CallerMergeAuthority::acquire_with_lease(paths, intent.clone(), lease);
    let repo = manifest
        .source_repo
        .as_deref()
        .ok_or_else(|| CliError::user("checkout_mismatch", "source repo missing"))?;
    let source = manifest
        .source_branch
        .as_deref()
        .ok_or_else(|| CliError::user("checkout_mismatch", "source branch missing"))?;
    authority.verify(&n, repo, source)?;
    let guard = RunLock::acquire_existing(&paths.lock()).map_err(from_core)?;
    taskfleet_core::replay_unapplied_unlocked(&guard.witness(), paths).map_err(from_core)?;
    authority.revalidate_unlocked()?;
    // A report may have raced with verification. Re-check under the same lock
    // before core's convergent cancel transaction appends anything.
    let facts = taskfleet_core::read_node_status_facts(paths, None).map_err(from_core)?;
    if facts.len() != 1 || (facts[0].status.is_terminal() && facts[0].status != Status::Cancelled) {
        return Err(CliError::user(
            "settlement_conflict",
            "caller node terminal outcome changed",
        ));
    }
    let outcome = taskfleet_core::cancel_run_unlocked(&guard.witness(), paths, Some(note))
        .map_err(from_core)?;
    drop(guard);
    drop(authority);
    emit(run_id, &outcome, &[], spec, warnings)
}

/// `--reason` and `--note` name the same record (clap refuses both at once).
/// A blank `--reason` is refused like `run discard`'s; a blank `--note` keeps
/// its older meaning of "no note".
pub fn reason_or_note<'a>(
    reason: Option<&'a str>,
    note: Option<&'a str>,
) -> Result<Option<&'a str>, CliError> {
    match reason {
        Some(r) if r.trim().is_empty() => Err(CliError::user(
            "invalid_reason",
            "--reason must contain non-whitespace text",
        )
        .with_invalid_value(r)),
        Some(r) => Ok(Some(r)),
        None => Ok(note),
    }
}

fn shell_quote(s: &str) -> String {
    format!("'{}'", s.replace('\'', "'\\''"))
}

fn run_not_found(run_id: &str) -> CliError {
    CliError::user("run_not_found", format!("no run with id {run_id}")).with_invalid_value(run_id)
}

fn manifest_to_scanned(paths: &RunPaths, m: taskfleet_core::Manifest) -> ScannedRun {
    ScannedRun {
        run_id: m.run_id,
        paths: paths.clone(),
        title: m.title,
        status: m.status,
        kind: m.kind,
        agent_owner: m.agent_owner,
        transport_terminal: m.transport.is_terminal(),
        conversation: m.conversation.is_some(),
        resident: m.resident.is_some(),
        created_by_run_id: m.created_by_run_id,
        parent_run_id: m.parent_run_id,
    }
}

fn read_scanned(paths: &RunPaths) -> Result<Option<ScannedRun>, CliError> {
    let manifest =
        RunLock::with_shared_lock(&paths.lock(), || read_manifest_opt(paths)).map_err(from_core)?;
    Ok(manifest.map(|m| manifest_to_scanned(paths, m)))
}

fn scan_runs(root: &Path) -> Result<Vec<ScannedRun>, CliError> {
    let mut runs = Vec::new();
    let mut seen = HashSet::new();
    for store_root in crate::store::roots(root) {
        let dir = runs_root(store_root);
        let entries = match std::fs::read_dir(&dir) {
            Ok(entries) => entries,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => continue,
            Err(e) => {
                return Err(CliError::system(
                    "io_error",
                    format!("read_dir {}: {e}", dir.display()),
                ))
            }
        };
        for entry in entries {
            let entry = entry.map_err(|e| CliError::system("io_error", e.to_string()))?;
            if !entry.file_type().is_ok_and(|t| t.is_dir()) {
                continue;
            }
            let Some(name) = entry.file_name().to_str().map(str::to_owned) else {
                continue;
            };
            let Ok(run_id) = RunId::parse_str(&name) else {
                continue;
            };
            let paths =
                RunPaths::from_validated(entry.path(), run_id.clone()).map_err(from_core)?;
            if !seen.insert(run_id.clone()) {
                return Err(CliError::user(
                    "ambiguous_run_store",
                    format!("run {run_id} occurs in multiple stores"),
                ));
            }
            if let Some(info) = read_scanned(&paths)? {
                runs.push(info);
            }
        }
    }
    runs.sort_by(|a, b| a.run_id.cmp(&b.run_id));
    Ok(runs)
}

fn preview_tree(
    root_id: &RunId,
    runs: &[ScannedRun],
) -> Result<Vec<(ScannedRun, usize)>, CliError> {
    let root = runs
        .iter()
        .find(|r| &r.run_id == root_id)
        .cloned()
        .ok_or_else(|| run_not_found(root_id.as_str()))?;
    let mut out = vec![(root, 0usize)];
    let mut visited = HashSet::from([root_id.clone()]);
    let mut queue = VecDeque::from([(root_id.clone(), 0usize)]);
    while let Some((id, depth)) = queue.pop_front() {
        let mut children: Vec<ScannedRun> = runs
            .iter()
            .filter(|r| {
                !visited.contains(&r.run_id)
                    && (r.created_by_run_id.as_ref() == Some(&id)
                        || r.parent_run_id.as_ref() == Some(&id))
            })
            .cloned()
            .collect();
        children.sort_by(|a, b| a.run_id.cmp(&b.run_id));
        for child in children {
            visited.insert(child.run_id.clone());
            out.push((child.clone(), depth + 1));
            queue.push_back((child.run_id, depth + 1));
        }
    }
    Ok(out)
}

fn live_descendants(root: &Path, root_id: &RunId) -> Result<Vec<LiveChildRef>, CliError> {
    let runs = scan_runs(root)?;
    let mut visited = HashSet::from([root_id.clone()]);
    let mut queue = VecDeque::from([root_id.clone()]);
    let mut live = Vec::new();
    while let Some(id) = queue.pop_front() {
        let mut children: Vec<ScannedRun> = runs
            .iter()
            .filter(|r| {
                !visited.contains(&r.run_id)
                    && (r.created_by_run_id.as_ref() == Some(&id)
                        || r.parent_run_id.as_ref() == Some(&id))
            })
            .cloned()
            .collect();
        children.sort_by(|a, b| a.run_id.cmp(&b.run_id));
        for child in children {
            visited.insert(child.run_id.clone());
            queue.push_back(child.run_id.clone());
            if !child.status.is_terminal() {
                live.push(LiveChildRef {
                    run_id: child.run_id.to_string(),
                    title: child.title.clone(),
                    status: status_kebab(child.status).to_string(),
                });
            }
        }
    }
    Ok(live)
}

fn try_cancel_run(
    paths: &RunPaths,
    note: Option<&str>,
) -> Result<CancelOutcome, taskfleet_core::Error> {
    match cancel_run(paths, note) {
        Err(taskfleet_core::Error::MergeInProgress { node_id }) => {
            let recovery = NodeId::parse_str(&node_id).ok().map(|node| {
                let git = crate::supervise::cleanup::git_bin();
                super::merge_recovery::recover_node(paths, &node, &git)
            });
            match recovery {
                Some(super::merge_recovery::Recovery::DriverAlive) => {
                    Err(taskfleet_core::Error::MergeInProgress { node_id })
                }
                Some(super::merge_recovery::Recovery::CannotVerify) => {
                    Err(taskfleet_core::Error::MergeRecoveryUnverifiable { node_id })
                }
                Some(super::merge_recovery::Recovery::Completed) => {
                    // Recovery completed a landed merge. Do not append a
                    // cancelled run status over an all-Done batch.
                    let statuses = taskfleet_core::read_node_statuses(paths)?;
                    if taskfleet_core::aggregate_terminal_status(
                        statuses.into_iter().map(|(_, status)| status),
                    ) == Some(Status::Done)
                    {
                        Err(taskfleet_core::Error::RunAlreadyTerminal {
                            status: Status::Done,
                        })
                    } else {
                        cancel_run(paths, note)
                    }
                }
                Some(_) | None => cancel_run(paths, note),
            }
        }
        other => other,
    }
}

fn try_cancel_node(
    paths: &RunPaths,
    node_id: &NodeId,
    note: Option<&str>,
) -> Result<NodeCancelOutcome, taskfleet_core::Error> {
    match cancel_node(paths, node_id, note) {
        Err(taskfleet_core::Error::MergeInProgress { node_id: pending }) => {
            let git = crate::supervise::cleanup::git_bin();
            match super::merge_recovery::recover_node(paths, node_id, &git) {
                super::merge_recovery::Recovery::DriverAlive => {
                    Err(taskfleet_core::Error::MergeInProgress { node_id: pending })
                }
                super::merge_recovery::Recovery::CannotVerify => {
                    Err(taskfleet_core::Error::MergeRecoveryUnverifiable { node_id: pending })
                }
                _ => cancel_node(paths, node_id, note),
            }
        }
        other => other,
    }
}

fn tree_admission_reason(info: &ScannedRun) -> Option<&'static str> {
    if info.kind == Kind::Unknown {
        Some("legacy_run_read_only")
    } else if info.conversation {
        Some("conversation_target_required")
    } else if info.agent_owner == AgentOwner::Caller {
        Some("with_children_unsupported: caller-owned run")
    } else if !info.transport_terminal {
        Some("with_children_unsupported: structured transport run")
    } else {
        None
    }
}

fn stop_cancelled_nodes(paths: &RunPaths, ids: &[NodeId]) -> Result<bool, CliError> {
    use taskfleet_core::{read_node_opt, Status};
    let nodes = RunLock::with_shared_lock(&paths.lock(), || {
        let mut nodes = Vec::new();
        for id in ids {
            if let Some(node) = read_node_opt(paths, id)? {
                if node.status == Status::Cancelled {
                    nodes.push(node);
                }
            }
        }
        Ok(nodes)
    })
    .map_err(from_core)?;
    let mut attempted = false;
    let mut failures = Vec::new();
    for node in &nodes {
        match super::worker::classify_worker(node) {
            super::worker::WorkerState::Live { .. }
            | super::worker::WorkerState::Unverifiable { .. } => {
                attempted = true;
                if let Err(error) = super::worker::stop_worker(node) {
                    failures.push(error.message);
                }
            }
            _ => {}
        }
    }
    if failures.is_empty() {
        Ok(attempted)
    } else {
        Err(CliError::system(
            "worker_stop_failed",
            format!(
                "cancellation was recorded for run {}, but worker shutdown was not confirmed: {}",
                paths.run_id,
                failures.join("; ")
            ),
        ))
    }
}

fn verify_run_ended(paths: &RunPaths, ids: &[NodeId]) -> Result<bool, CliError> {
    use taskfleet_core::read_node_opt;
    let (manifest, nodes) = RunLock::with_shared_lock(&paths.lock(), || {
        let manifest = read_manifest_opt(paths)?;
        let mut nodes = Vec::new();
        for id in ids {
            if let Some(node) = read_node_opt(paths, id)? {
                nodes.push(node);
            }
        }
        Ok((manifest, nodes))
    })
    .map_err(from_core)?;
    let Some(manifest) = manifest else {
        return Ok(false);
    };
    if !manifest.status.is_terminal() {
        return Ok(false);
    }
    for node in &nodes {
        if !node.status.is_terminal() {
            return Ok(false);
        }
        match super::worker::classify_worker(node) {
            super::worker::WorkerState::Live { .. }
            | super::worker::WorkerState::Unverifiable { .. } => return Ok(false),
            _ => {}
        }
    }
    Ok(true)
}

fn run_tree(
    root: &Path,
    root_paths: &RunPaths,
    dry_run: bool,
    note: Option<&str>,
    spec: &OutputSpec,
    warnings: &[String],
) -> Result<(), CliError> {
    let root_id = root_paths.run_id.clone();
    if dry_run {
        let scanned = scan_runs(root)?;
        let tree = preview_tree(&root_id, &scanned)?;
        let mut runs = Vec::new();
        let mut all_ended = true;
        for (info, depth) in tree {
            let ended = info.status.is_terminal();
            all_ended &= ended;
            let refusal = if ended {
                None
            } else {
                tree_admission_reason(&info).map(str::to_string)
            };
            let outcome = if ended {
                "already_ended"
            } else if refusal.is_some() {
                "not_stopped"
            } else {
                "would_stop"
            };
            runs.push(TreeRunOutcome {
                run_id: info.run_id.to_string(),
                title: info.title,
                depth,
                parent_run_id: info.parent_run_id.map(|id| id.to_string()),
                created_by_run_id: info.created_by_run_id.map(|id| id.to_string()),
                status: status_kebab(info.status).to_string(),
                outcome,
                proven_ended: ended,
                reason: refusal,
            });
        }
        let payload = CancelTreePayload {
            run_id: root_id.to_string(),
            dry_run: true,
            complete: all_ended,
            runs,
        };
        return emit_tree(&payload, spec, warnings);
    }

    let scanned = scan_runs(root)?;
    let root_info = scanned
        .iter()
        .find(|r| r.run_id == root_id)
        .cloned()
        .ok_or_else(|| run_not_found(root_id.as_str()))?;
    let mut entries = vec![TreeEntry {
        info: root_info,
        depth: 0,
        action: TreeAction::AlreadyEnded,
    }];
    let mut by_id = HashMap::from([(root_id.clone(), 0usize)]);
    let mut queue = VecDeque::from([0usize]);
    while !queue.is_empty() {
        let level: Vec<usize> = queue.drain(..).collect();
        let child_depth = level
            .iter()
            .map(|idx| entries[*idx].depth)
            .min()
            .unwrap_or(0)
            + 1;
        let mut level_ids = Vec::new();
        for idx in level {
            let id = entries[idx].info.run_id.clone();
            let paths = entries[idx].info.paths.clone();
            if let Some(fresh) = read_scanned(&paths)? {
                entries[idx].info = fresh;
            }
            let status = entries[idx].info.status;
            let admission = tree_admission_reason(&entries[idx].info);
            let action = if matches!(status, Status::Done | Status::Failed) {
                TreeAction::AlreadyEnded
            } else if let Some(reason) = admission {
                if status == Status::Cancelled {
                    TreeAction::AlreadyEnded
                } else {
                    TreeAction::NotStopped {
                        reason: reason.to_string(),
                    }
                }
            } else {
                let resident_lock = if entries[idx].info.resident {
                    Some(crate::run::resident::ResidentLock::acquire(
                        &paths,
                        std::time::Duration::from_secs(5),
                    ))
                } else {
                    None
                };
                match resident_lock {
                    Some(Err(error)) => TreeAction::NotStopped {
                        reason: format!("{}: {}", error.code, error.message),
                    },
                    other => {
                        let _guard = other.and_then(Result::ok);
                        match try_cancel_run(&paths, note) {
                            Ok(outcome) => {
                                let mut nodes = outcome.nodes_cancelled.clone();
                                nodes.extend(outcome.nodes_already_terminal.iter().cloned());
                                let mutated = !outcome.run_was_already_cancelled
                                    || !outcome.nodes_cancelled.is_empty();
                                TreeAction::Cancelled { nodes, mutated }
                            }
                            Err(taskfleet_core::Error::RunAlreadyTerminal { status }) => {
                                entries[idx].info.status = status;
                                TreeAction::AlreadyEnded
                            }
                            Err(taskfleet_core::Error::MergeInProgress { node_id }) => {
                                TreeAction::NotStopped {
                                    reason: format!("merge_in_progress: node {node_id}"),
                                }
                            }
                            Err(taskfleet_core::Error::MergeRecoveryUnverifiable { node_id }) => {
                                TreeAction::NotStopped {
                                    reason: format!("merge_recovery_unverifiable: node {node_id}"),
                                }
                            }
                            Err(error) => {
                                let error = from_core(error);
                                TreeAction::NotStopped {
                                    reason: format!("{}: {}", error.code, error.message),
                                }
                            }
                        }
                    }
                }
            };
            entries[idx].action = action;
            level_ids.push(id);
        }

        // Every run in this level is now closed to new runs when cancellation
        // succeeded. One fresh scan finds children published before that
        // closure; children attempted later are refused by create.
        let fresh_scan = scan_runs(root)?;
        for candidate in fresh_scan {
            let linked = level_ids.iter().any(|id| {
                candidate.created_by_run_id.as_ref() == Some(id)
                    || candidate.parent_run_id.as_ref() == Some(id)
            });
            if linked && !by_id.contains_key(&candidate.run_id) {
                let new_idx = entries.len();
                by_id.insert(candidate.run_id.clone(), new_idx);
                entries.push(TreeEntry {
                    info: candidate,
                    depth: child_depth,
                    action: TreeAction::AlreadyEnded,
                });
                queue.push_back(new_idx);
            }
        }
    }

    let mut stop_order: Vec<usize> = (0..entries.len()).collect();
    stop_order.sort_by(|&a, &b| {
        entries[b]
            .depth
            .cmp(&entries[a].depth)
            .then_with(|| entries[b].info.run_id.cmp(&entries[a].info.run_id))
    });
    for idx in stop_order {
        let (nodes, mutated) = match &entries[idx].action {
            TreeAction::Cancelled { nodes, mutated } => (nodes.clone(), *mutated),
            _ => continue,
        };
        let paths = entries[idx].info.paths.clone();
        let action = match stop_cancelled_nodes(&paths, &nodes) {
            Ok(attempted) => match verify_run_ended(&paths, &nodes) {
                Ok(true) if mutated || attempted => TreeAction::Stopped,
                Ok(true) => TreeAction::AlreadyEnded,
                Ok(false) => TreeAction::NotStopped {
                    reason: "run or worker was not proven ended".into(),
                },
                Err(error) => TreeAction::NotStopped {
                    reason: format!("{}: {}", error.code, error.message),
                },
            },
            Err(error) => TreeAction::NotStopped {
                reason: format!("{}: {}", error.code, error.message),
            },
        };
        entries[idx].action = action;
    }

    let mut runs = Vec::new();
    let mut complete = true;
    for entry in &entries {
        let fresh_status =
            read_scanned(&entry.info.paths)?.map_or(entry.info.status, |info| info.status);
        let status = if matches!(entry.action, TreeAction::AlreadyEnded)
            && entry.info.status.is_terminal()
        {
            entry.info.status
        } else {
            fresh_status
        };
        let (outcome, proven_ended, reason) = match &entry.action {
            TreeAction::Stopped => ("stopped", true, None),
            TreeAction::AlreadyEnded => ("already_ended", true, None),
            TreeAction::NotStopped { reason } => {
                complete = false;
                ("not_stopped", false, Some(reason.clone()))
            }
            TreeAction::Cancelled { .. } => {
                complete = false;
                (
                    "not_stopped",
                    false,
                    Some("not stopped before the tree walk ended".into()),
                )
            }
        };
        runs.push(TreeRunOutcome {
            run_id: entry.info.run_id.to_string(),
            title: entry.info.title.clone(),
            depth: entry.depth,
            parent_run_id: entry.info.parent_run_id.as_ref().map(ToString::to_string),
            created_by_run_id: entry
                .info
                .created_by_run_id
                .as_ref()
                .map(ToString::to_string),
            status: status_kebab(status).to_string(),
            outcome,
            proven_ended,
            reason,
        });
    }
    let payload = CancelTreePayload {
        run_id: root_id.to_string(),
        dry_run: false,
        complete,
        runs,
    };
    emit_tree(&payload, spec, warnings)
}

fn emit_tree(
    payload: &CancelTreePayload,
    spec: &OutputSpec,
    warnings: &[String],
) -> Result<(), CliError> {
    match spec.format {
        OutputFormat::Json | OutputFormat::Jsonl => {
            output::emit_envelope(payload, spec, warnings)?;
        }
        OutputFormat::Text => {
            for run in &payload.runs {
                let reason = run
                    .reason
                    .as_ref()
                    .map_or_default(|reason| format!(": {reason}"));
                println!(
                    "{}: {} ({}) [{}]{}",
                    run.outcome, run.title, run.run_id, run.status, reason
                );
            }
            output::emit_text_warnings(warnings);
        }
    }
    if payload.complete || payload.dry_run {
        Ok(())
    } else {
        let not_stopped = payload
            .runs
            .iter()
            .filter(|run| run.outcome == "not_stopped")
            .count();
        let details = serde_json::to_value(payload)
            .map_err(|e| CliError::system("internal_serialize", e.to_string()))?;
        Err(CliError::user(
            "children_not_stopped",
            format!(
                "{not_stopped} run(s) in the tree were not stopped; repeat the command to converge"
            ),
        )
        .with_details(details))
    }
}

fn emit_node(
    run_id: &str,
    outcome: &NodeCancelOutcome,
    spec: &OutputSpec,
    warnings: &[String],
) -> Result<(), CliError> {
    let run_rolled_up_to = outcome.rolled_up.map(status_kebab).map(str::to_string);
    let payload = NodeCancelPayload {
        run_id: run_id.to_string(),
        node: outcome.node_id.as_str().to_string(),
        cancelled: outcome.cancelled,
        already_terminal: outcome.already_terminal,
        run_rolled_up_to,
    };
    match spec.format {
        OutputFormat::Json | OutputFormat::Jsonl => {
            output::emit_envelope(&payload, spec, warnings)?;
        }
        OutputFormat::Text => {
            let action = if payload.already_terminal {
                format!(
                    "no-op: node {} of run {} was already terminal",
                    payload.node, payload.run_id,
                )
            } else {
                format!(
                    "cancelled node {} of run {} (branch + worktree preserved)",
                    payload.node, payload.run_id,
                )
            };
            match &payload.run_rolled_up_to {
                // This settled the last live node — the run terminalized here,
                // under the same lock, so the operator isn't left waiting on a
                // rollup that (with a dead supervisor) might never come.
                Some(status) => println!("{action}; run rolled up to {status}"),
                None => println!("{action}; run stays live until all nodes settle"),
            }
            output::emit_text_warnings(warnings);
        }
    }
    Ok(())
}

fn emit(
    run_id: &str,
    outcome: &CancelOutcome,
    live_children: &[LiveChildRef],
    spec: &OutputSpec,
    warnings: &[String],
) -> Result<(), CliError> {
    let payload = CancelPayload {
        run_id: run_id.to_string(),
        cancelled_nodes: outcome.nodes_cancelled.iter().map(node_str).collect(),
        nodes_already_terminal: outcome
            .nodes_already_terminal
            .iter()
            .map(node_str)
            .collect(),
        already_cancelled: outcome.run_was_already_cancelled,
        live_children: live_children
            .iter()
            .map(|child| LiveChildRef {
                run_id: child.run_id.clone(),
                title: child.title.clone(),
                status: child.status.clone(),
            })
            .collect(),
    };
    match spec.format {
        OutputFormat::Json | OutputFormat::Jsonl => {
            output::emit_envelope(&payload, spec, warnings)?;
        }
        OutputFormat::Text => {
            let cancelled = payload.cancelled_nodes.len();
            let already = payload.nodes_already_terminal.len();
            if payload.already_cancelled {
                println!(
                    "no-op: run {} was already cancelled, converged {cancelled} additional node(s) ({already} already terminal)",
                    payload.run_id,
                );
            } else {
                println!(
                    "cancelled run {} ({cancelled} node(s) cancelled, {already} already terminal)",
                    payload.run_id,
                );
            }
            if !payload.live_children.is_empty() {
                let names = payload
                    .live_children
                    .iter()
                    .map(|child| format!("{} ({}), {}", child.run_id, child.status, child.title))
                    .collect::<Vec<_>>()
                    .join("; ");
                println!(
                    "live child runs: {names} — use `run cancel {} --with-children` to stop them",
                    payload.run_id,
                );
            }
            output::emit_text_warnings(warnings);
        }
    }
    Ok(())
}

fn node_str(id: &NodeId) -> String {
    id.as_str().to_string()
}
