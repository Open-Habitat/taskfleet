//! State survey and operator overrides behind `run upgrade-lock`.
//!
//! Runs only while the exclusive admission gate is held. Every participating
//! `run create` and `run reattach` holds admission SH from before staging until
//! publication, so holding EX already proves that no participating creator
//! process is in flight. The survey classifies what it finds and never
//! mutates; [`super::admission::upgrade`] decides what an explicit override
//! accepts, and moves stale creations aside only after every refusal has been
//! ruled out.
//!
//! **Live runs (`--allow-live-runs`).** A running supervisor or worker keeps
//! its old executable image when the installation is replaced (Linux and
//! macOS keep a mapped image alive after unlink or rename). What crosses the
//! version boundary is the on-disk run state: the new CLI will read and
//! append to runs the old processes are still reducing, and the old processes
//! will read what the new CLI writes. That format is versioned by
//! [`taskfleet_core::STATE_SCHEMA_VERSION`], so the rule is: live runs are
//! accepted only when the operator declares the target release's state
//! schema and it equals this binary's. Each accepted manifest and node must
//! match its continuation writer: schema 3 for retained legacy, otherwise
//! the native schema. Anything else refuses with
//! `upgrade_state_schema_incompatible`, flag or not. A run whose supervisor
//! pid record is unreadable cannot be classified and still refuses.
//!
//! **Waiting residents (no flag).** A named resident between rounds (ADR 0003:
//! its current attempt reported its round, the report is still open, the
//! worker has a told exit, no agent is live, no merge is in flight) is not a
//! live run here. Its only process is its supervisor, which would survive the
//! binary swap (mapped image; it execs no Taskfleet executable while the
//! resident waits) but would then adjudicate the next round, started by the
//! new CLI, with the old reducer. The single-store gate stops it (SIGTERM,
//! graceful); a partitioned gate does the same for its native residents and
//! leaves legacy ones to their retained continuation writer. Both hold
//! the resident operation lock from survey through activation; `run message`
//! holds admission SH, so a round cannot start meanwhile. Published residents'
//! staging control files are not unfinished creation state.
//!
//! **Stale creations (`--abandon-stale-creations`).** An unpublished
//! staging record counts as abandoned only when nothing that could still
//! write it is alive: admission EX (no creator), its staging `.lock` free, its
//! keyed materializer lease (if any) released, no live recorded supervisor,
//! agent or handshake pid, and no Pi message socket that still accepts
//! connections. Any probe that cannot decide refuses. An abandoned creation is
//! renamed, not deleted, into its own store's archive together with
//! its staging control files (`message-<id>*`, `round-<id>-*`) and an
//! `abandoned.json` record. A control file whose run is published is that
//! run's, never a creation: a live run refuses through the run survey, and a
//! terminal run's leftovers are inert.
//! A launcher that `workmux add` started outlives a killed creator and holds no
//! lease; its handshake fails closed once the staging path is gone, and
//! [`move_aside`] re-probes the moved tree so a handshake that landed between
//! the probes and the rename is caught and the move undone.
//!
//! Schema equality is a release discipline, not a field-level proof: typed
//! projections are rewritten whole, so an older same-schema writer drops
//! optional fields a newer release added (0.17.3 added PID start identities
//! within schema 1). `docs/UPGRADE-ADMISSION.md` states the consequence.

use std::collections::{BTreeMap, BTreeSet};
use std::fs::{File, OpenOptions};
use std::io;
use std::os::unix::fs::FileTypeExt as _;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use fs4::{FileExt, TryLockError};
use serde::Serialize;
use taskfleet_core::{read_manifest_opt, read_node_opt, NodeId, RunId, RunLock, RunPaths, Shared};

use crate::error::CliError;
use crate::run::from_core;
use crate::run::resident::ResidentLock;
use crate::supervise::pid_file::{classify_pid_record, PidRecord};
use crate::supervise::watchdog::RecordedStart;

/// Directory under the state root that receives abandoned creations.
const ABANDONED_DIR: &str = "abandoned-creations";

pub(super) fn abandoned_dir(root: &Path) -> PathBuf {
    root.join(if crate::store::isolated(root) {
        "abandoned"
    } else {
        ABANDONED_DIR
    })
}

/// Directory under the state root that receives override receipts.
pub(super) const RECEIPT_DIR: &str = "upgrade-receipts";

/// How long a waiting resident's supervisor may take to exit after SIGTERM.
/// It exits at the end of its current tick, which is well under a second
/// unless an idle-expiry git operation is in progress.
const SUPERVISOR_STOP_SECS: u64 = 30;

/// What the exclusive survey found.
pub(super) struct Survey {
    pub checked_runs: usize,
    pub published: BTreeSet<String>,
    /// Published runs that a live upgrade would run alongside.
    pub live: Vec<LiveRun>,
    /// Resident runs between rounds, which never block an upgrade.
    pub waiting_residents: Vec<WaitingResident>,
    /// The resident operation lock of every waiting resident, held until the
    /// survey is dropped (after the activation).
    pub _resident_locks: Vec<ResidentLock>,
    /// Published runs whose liveness cannot be classified at all.
    pub unverifiable_runs: Vec<String>,
    /// Unpublished creations keyed by run id.
    pub creations: BTreeMap<String, Creation>,
}

#[derive(Clone, Serialize)]
pub(super) struct LiveRun {
    pub run_id: String,
    /// Why the run is not quiescent: `not_terminal`, `agent_live`,
    /// `merge_pending`, `supervisor_live`.
    pub reasons: Vec<&'static str>,
    /// Every `schema_version` read from the run's manifest and nodes.
    pub state_schemas: BTreeSet<u32>,
    /// Taskfleet executables the run's generated launchers call (worker
    /// handshake, `run-worker`, Claude hooks): the old release's path, which
    /// must survive the activation while the run lives.
    pub executables: BTreeSet<String>,
}

/// A named resident run between rounds (ADR 0003): its worker reported the
/// round and exited, so no process of the run runs Taskfleet code except its
/// supervisor, which the gate stops before activation (see
/// [`stop_waiting_supervisors`]). Its worktree, branch, round marker, Pi
/// message adapter, and Pi session under `.creating` stay as they are; the
/// next `run message` resumes it with the then-installed release, which
/// regenerates the launcher and restarts the supervisor.
#[derive(Clone, Serialize)]
pub(super) struct WaitingResident {
    pub run_id: String,
    /// Every `schema_version` read from the run's manifest and node.
    pub state_schemas: BTreeSet<u32>,
    /// The supervisor that was live at the survey, if any.
    pub supervisor_pid: Option<u32>,
    /// Whether the gate stopped that supervisor.
    pub supervisor_stopped: bool,
    #[serde(skip)]
    pub supervisor: Option<(u32, RecordedStart)>,
    #[serde(skip)]
    pub executables: BTreeSet<String>,
    #[serde(skip)]
    pub paths: RunPaths,
}

#[derive(Default)]
pub(super) struct Creation {
    pub staging_dir: Option<PathBuf>,
    pub control_files: Vec<PathBuf>,
}

/// One creation an operator override moved aside.
#[derive(Clone, Serialize)]
pub(super) struct Abandoned {
    pub creation_id: String,
    pub moved_to: String,
    pub moved: Vec<String>,
    pub evidence: Vec<String>,
}

fn unverifiable(message: String) -> CliError {
    CliError::system("upgrade_state_unverifiable", message)
}

fn io_error(path: &Path, e: io::Error) -> CliError {
    CliError::system("admission_lock_io", format!("{}: {e}", path.display()))
}

/// The run a `.creating` control file (Pi adapter, message socket, resident
/// round marker) belongs to; see [`crate::run::control_files`].
fn control_file_run_id(name: &str) -> Option<String> {
    crate::run::control_files::run_of(name).map(str::to_owned)
}

pub(super) fn survey(
    root: &Path,
    wait_secs: u64,
    store_schema: Option<u32>,
) -> Result<Survey, CliError> {
    survey_with(root, wait_secs, store_schema, false)
}

/// The home upgrade never takes resident operation locks (which may create
/// files) or stops supervisors. It only needs a consistent, replay-free read.
pub(super) fn survey_home(root: &Path, schema: u32, wait_secs: u64) -> Result<Survey, CliError> {
    survey_with(root, wait_secs, Some(schema), true)
}

fn survey_with(
    root: &Path,
    wait_secs: u64,
    store_schema: Option<u32>,
    home_upgrade: bool,
) -> Result<Survey, CliError> {
    let deadline = Instant::now() + Duration::from_secs(wait_secs);
    let (checked_runs, live, waiting_residents, resident_locks, unverifiable_runs, published) =
        survey_runs(root, deadline, store_schema, home_upgrade)?;
    let creations = survey_staging(root, &published)?;
    Ok(Survey {
        checked_runs,
        published,
        live,
        waiting_residents,
        _resident_locks: resident_locks,
        unverifiable_runs,
        creations,
    })
}

type RunSurvey = (
    usize,
    Vec<LiveRun>,
    Vec<WaitingResident>,
    Vec<ResidentLock>,
    Vec<String>,
    BTreeSet<String>,
);

/// What one shared-locked read of a published run says about its liveness.
/// Independent facts, one per reason `run upgrade-lock` reports.
#[allow(clippy::struct_excessive_bools)]
struct RunFacts {
    terminal: bool,
    state_schemas: BTreeSet<u32>,
    agent_live: bool,
    merge_pending: bool,
    /// A resident run between rounds: see [`WaitingResident`].
    between_rounds: bool,
    pid_file_exists: bool,
    record: Option<(u32, RecordedStart)>,
    home_executables: BTreeSet<String>,
}

impl RunFacts {
    fn supervisor_live(&self) -> bool {
        self.record.as_ref().is_some_and(|(pid, start)| {
            crate::supervise::pid_file::pid_live_with_identity(*pid, start)
        })
    }

    /// Whether the gate may stop this run's supervisor, if any, by pid: no
    /// live supervisor, or a live one whose kernel start identity (or legacy
    /// start seconds) positively matches its record, so the signal cannot
    /// reach a recycled pid.
    fn supervisor_stoppable(&self) -> bool {
        match &self.record {
            None => true,
            Some((pid, start)) => {
                !crate::supervise::pid_file::pid_live_with_identity(*pid, start)
                    || start.matches(*pid) == Some(true)
            }
        }
    }
}

/// Read one published run under its shared run lock, retrying a busy lock
/// until `deadline` (a live supervisor holds it briefly and often; never block
/// on a per-run writer while holding admission EX).
fn read_run(
    paths: &RunPaths,
    id: &str,
    deadline: Instant,
    home_upgrade: bool,
) -> Result<RunFacts, CliError> {
    if home_upgrade {
        for path in [paths.lock(), paths.manifest(), paths.events()] {
            if !owned_regular(&path) {
                return Err(unverifiable(format!(
                    "missing or unsafe run file {}",
                    path.display()
                )));
            }
        }
    }
    let lock = loop {
        if let Some(lock) =
            RunLock::<Shared>::try_acquire_shared_existing(&paths.lock()).map_err(from_core)?
        {
            break lock;
        }
        if Instant::now() >= deadline {
            return Err(if home_upgrade {
                CliError::system("busy", format!("busy run {id}; retry"))
            } else {
                unverifiable(format!("busy run {id}; retry"))
            });
        }
        std::thread::sleep(Duration::from_millis(25));
    };
    let manifest = read_manifest_opt(paths)
        .map_err(from_core)?
        .ok_or_else(|| unverifiable(format!("missing manifest for run {id}")))?;
    if home_upgrade {
        if manifest.run_id.as_str() != id
            || manifest.applied_seq == 0
            || taskfleet_core::recover_last_seq(&paths.events())
                .map_err(|_| unverifiable(format!("unreadable event watermark for run {id}")))?
                != manifest.applied_seq
        {
            return Err(unverifiable(format!(
                "unverified projection watermark or identity for run {id}"
            )));
        }
        match paths.nodes_dir().symlink_metadata() {
            Ok(m) if manifest.node_count != 0 && m.is_dir() => (),
            // A refused model selection publishes terminal history before it
            // creates a node. There is no worker or session to preserve.
            Err(e)
                if e.kind() == io::ErrorKind::NotFound
                    && manifest.node_count == 0
                    && manifest.status == taskfleet_core::Status::Failed
                    && manifest.model_launch.refusal.is_some() => {}
            _ => {
                return Err(unverifiable(format!(
                    "missing or unsafe nodes directory for {id}"
                )))
            }
        }
    }
    if !manifest.transport.is_terminal() {
        // Terminal status alone cannot retire a structured writer. Require
        // both verified containment and the supervisor's teardown decision.
        let nid = NodeId::parse_str("n-0001").expect("default node");
        if home_upgrade && (manifest.node_count != 1 || !owned_regular(&paths.node(&nid))) {
            return Err(unverifiable(format!("unsupported structured run {id}")));
        }
        let node = read_node_opt(paths, &nid).map_err(from_core)?;
        let attempt = node.as_ref().and_then(|n| n.structured_attempt.as_deref());
        let finished = node
            .as_ref()
            .filter(|n| n.pending_merge.is_none() && n.status.is_terminal());
        let quiescent = finished.is_some()
            && manifest.status.is_terminal()
            && attempt.is_some_and(|a| a.contained)
            && !paths
                .supervisor_pid()
                .try_exists()
                .map_err(|e| unverifiable(e.to_string()))?;
        let settled = quiescent
            && if manifest.kind == taskfleet_core::Kind::Conversation {
                attempt.is_some_and(|a| {
                    matches!(
                        a.candidate.trust_policy.as_str(),
                        taskfleet_core::structured::PI_CONVERSATION_TRUST
                            | taskfleet_core::structured::PI_CONVERSATION_EXTENSIONS_TRUST
                            | taskfleet_core::structured::PI_CONVERSATION_EXPECTED_TRUST
                            | taskfleet_core::structured::PI_CONVERSATION_CHECKOUT_TRUST
                    )
                }) && manifest.conversation.as_ref().is_some_and(|c| {
                    c.phase == taskfleet_core::conversation::Phase::Ended
                        && c.revision <= manifest.applied_seq
                })
            } else {
                attempt.is_some_and(|a| {
                    a.candidate.trust_policy == taskfleet_core::structured::PI_WORKER_TRUST
                }) && taskfleet_core::read_all_events(&paths.events())
                    .map_err(from_core)?
                    .iter()
                    .any(|e| {
                        e.seq <= manifest.applied_seq
                            && e.node_id.as_ref() == Some(&nid)
                            && e.kind == "cleanup.structured_finished"
                    })
            };
        if let (Some(n), true) = (finished, settled) {
            return Ok(RunFacts {
                terminal: true,
                state_schemas: BTreeSet::from([manifest.schema_version, n.schema_version]),
                agent_live: false,
                merge_pending: false,
                between_rounds: false,
                pid_file_exists: false,
                record: None,
                home_executables: BTreeSet::new(),
            });
        }
        let reason = match attempt {
            Some(a) if a.contained => {
                "contained, but structured settlement and teardown are not complete"
            }
            Some(a) if a.claim.is_some() => "claimed invocation has not been verified contained",
            Some(a) if a.unit.is_some() => "start requested without a verified claim",
            Some(_) => "pending launch",
            None => "missing or unreadable attempt evidence",
        };
        return Err(unverifiable(format!(
            "structured run {id}: {reason}; preserve its state"
        )));
    }
    let mut state_schemas = BTreeSet::from([manifest.schema_version]);
    // Terminal status alone is insufficient: merge recovery, live worker
    // or supervisor teardown may still depend on this binary. Conversely,
    // settled failed/cancelled work is preserved on disk across upgrades.
    let mut agent_live = false;
    let mut merge_pending = false;
    let mut nodes = Vec::new();
    for index in 1..=manifest.node_count {
        let node_id = NodeId::parse_str(&format!("n-{index:04}"))
            .map_err(|e| unverifiable(format!("run {id} node index {index}: {e}")))?;
        if home_upgrade && !owned_regular(&paths.node(&node_id)) {
            return Err(unverifiable(format!(
                "missing or unsafe {node_id} in run {id}"
            )));
        }
        let node = read_node_opt(paths, &node_id)
            .map_err(from_core)?
            .ok_or_else(|| unverifiable(format!("missing {node_id} in run {id}")))?;
        if node.structured_attempt.is_some() {
            return Err(unverifiable(format!(
                "terminal run {id} has structured attempt evidence"
            )));
        }
        if home_upgrade && node.node_id != node_id {
            return Err(unverifiable(format!(
                "conflicting node identity for run {id}"
            )));
        }
        state_schemas.insert(node.schema_version);
        agent_live |= node
            .agent_pid
            .and_then(|pid| u32::try_from(pid).ok())
            .is_some_and(|pid| {
                crate::supervise::pid_file::pid_live_with_identity(
                    pid,
                    &RecordedStart::of_agent(&node),
                )
            });
        merge_pending |= node.pending_merge.is_some();
        nodes.push(node);
    }
    let terminal = manifest.status.is_terminal();
    if home_upgrade && terminal && nodes.iter().any(|n| !n.status.is_terminal()) {
        return Err(unverifiable(format!(
            "inconsistent terminal status in run {id}"
        )));
    }
    // Between rounds (ADR 0003): a non-terminal resident whose only node is
    // not terminal, whose current attempt reported its round (the report is
    // still open) and has a told exit, with no live agent and no merge in
    // flight. Told facts only; no process of this run runs Taskfleet code
    // except its supervisor.
    let between_rounds = manifest.resident.is_some()
        && !terminal
        && !agent_live
        && !merge_pending
        && matches!(nodes.as_slice(), [node]
            if !node.status.is_terminal()
                && node.worker_exit.is_some()
                && node
                    .resident
                    .as_deref()
                    .and_then(taskfleet_core::ResidentState::open_round)
                    .is_some_and(|round| round.attempt == node.retry_attempts));
    let pid_path = paths.supervisor_pid();
    if home_upgrade {
        match pid_path.symlink_metadata() {
            Ok(_) if owned_regular(&pid_path) => (),
            Err(e) if e.kind() == io::ErrorKind::NotFound => (),
            _ => return Err(unverifiable(format!("unsafe supervisor record for {id}"))),
        }
    }
    let (pid_file_exists, record) = match classify_pid_record(&pid_path) {
        PidRecord::Absent => (false, None),
        PidRecord::Unreadable => (true, None),
        PidRecord::Present { pid, start } => (true, Some((pid, start))),
    };
    let mut facts = RunFacts {
        terminal,
        state_schemas,
        agent_live,
        merge_pending,
        between_rounds,
        pid_file_exists,
        record,
        home_executables: BTreeSet::new(),
    };
    if home_upgrade && (!terminal || agent_live || merge_pending || facts.supervisor_live()) {
        facts.home_executables =
            home_launchers(&paths.root, id, manifest.agent_owner.is_taskfleet())?;
        if facts.supervisor_live() {
            let (pid, start) = facts.record.as_ref().expect("live recorded supervisor");
            facts
                .home_executables
                .insert(supervisor_executable(id, *pid, start)?);
        }
    }
    drop(lock);
    Ok(facts)
}

fn check_store_schema(expected: Option<u32>, actual: u32, dir: &Path) -> Result<(), CliError> {
    if expected.is_some_and(|expected| {
        if expected == crate::store::LEGACY_SCHEMA {
            actual > expected
        } else {
            actual != expected
        }
    }) {
        return Err(CliError::system("upgrade_state_schema_incompatible", format!("schema {actual} does not belong to the store at {}; reconcile the origin before upgrading", dir.display())));
    }
    Ok(())
}

fn survey_runs(
    root: &Path,
    deadline: Instant,
    store_schema: Option<u32>,
    home_upgrade: bool,
) -> Result<RunSurvey, CliError> {
    let runs = taskfleet_core::runs_dir(root);
    let entries = match std::fs::read_dir(&runs) {
        Ok(entries) => entries,
        Err(e) if e.kind() == io::ErrorKind::NotFound => {
            return Ok((
                0,
                Vec::new(),
                Vec::new(),
                Vec::new(),
                Vec::new(),
                BTreeSet::new(),
            ))
        }
        Err(e) => return Err(io_error(&runs, e)),
    };
    let mut checked = 0;
    let mut live = Vec::new();
    let mut waiting = Vec::new();
    let mut resident_locks = Vec::new();
    let mut unverifiable_runs = Vec::new();
    let mut published = BTreeSet::new();
    for entry in entries {
        let entry = entry.map_err(|e| io_error(&runs, e))?;
        if !entry
            .file_type()
            .map_err(|e| io_error(&entry.path(), e))?
            .is_dir()
        {
            return Err(unverifiable(format!(
                "unexpected entry in runs: {}",
                entry.path().display()
            )));
        }
        let id = entry.file_name().to_string_lossy().to_string();
        let paths = RunPaths::new(entry.path(), id.clone())
            .map_err(|e| unverifiable(format!("invalid run entry {id}: {e}")))?;
        published.insert(id.clone());
        let mut facts = read_run(&paths, &id, deadline, home_upgrade).map_err(|e| {
            if home_upgrade {
                // Projection parse diagnostics can quote worker text.
                let e = if matches!(e.code.as_str(), "busy" | "continuity_missing") {
                    e
                } else {
                    CliError::system(
                        "upgrade_state_unverifiable",
                        format!("cannot verify a consistent snapshot of run {id}"),
                    )
                };
                if e.details.is_some() {
                    e
                } else {
                    e.with_details(serde_json::json!({"run_ids": [&id], "paths": [entry.path()]}))
                }
            } else {
                e
            }
        })?;
        for schema in &facts.state_schemas {
            check_store_schema(store_schema, *schema, &entry.path()).map_err(|e| {
                if home_upgrade {
                    e.with_details(serde_json::json!({"run_ids": [&id], "paths": [entry.path()]}))
                } else {
                    e
                }
            })?;
        }
        checked += 1;
        if facts.pid_file_exists && facts.record.is_none() {
            unverifiable_runs.push(id);
            continue;
        }
        if home_upgrade && facts.between_rounds {
            waiting.push(WaitingResident {
                run_id: id,
                state_schemas: facts.state_schemas,
                supervisor_pid: None,
                supervisor_stopped: false,
                supervisor: None,
                executables: facts.home_executables,
                paths,
            });
            continue;
        }
        let mut resident_busy = false;
        if facts.between_rounds && facts.supervisor_stoppable() {
            // Hold the resident operation lock through the activation, so no
            // `run land` or idle expiry acts on the run meanwhile (`run
            // message` is already excluded by admission EX). Re-read under it:
            // an operation that finished between the two reads may have
            // changed the round.
            match ResidentLock::try_acquire(&paths)? {
                Some(lock) => {
                    facts = read_run(&paths, &id, deadline, false)?;
                    if facts.pid_file_exists && facts.record.is_none() {
                        unverifiable_runs.push(id);
                        continue;
                    }
                    if facts.between_rounds && facts.supervisor_stoppable() {
                        let supervisor = facts.record.clone().filter(|(pid, start)| {
                            crate::supervise::pid_file::pid_live_with_identity(*pid, start)
                        });
                        let executables = if store_schema
                            .is_some_and(|schema| schema != taskfleet_core::STATE_SCHEMA_VERSION)
                            && supervisor.is_some()
                        {
                            launcher_executables(&entry.path())?
                        } else {
                            BTreeSet::new()
                        };
                        waiting.push(WaitingResident {
                            run_id: id,
                            state_schemas: facts.state_schemas,
                            supervisor_pid: supervisor.as_ref().map(|(pid, _)| *pid),
                            supervisor_stopped: false,
                            supervisor,
                            executables,
                            paths,
                        });
                        resident_locks.push(lock);
                        continue;
                    }
                }
                None => resident_busy = true,
            }
        }
        let reasons: Vec<&'static str> = [
            (!facts.terminal, "not_terminal"),
            (facts.agent_live, "agent_live"),
            (facts.merge_pending, "merge_pending"),
            (facts.supervisor_live(), "supervisor_live"),
            (resident_busy, "resident_operation_in_progress"),
        ]
        .into_iter()
        .filter_map(|(hit, reason)| hit.then_some(reason))
        .collect();
        if !reasons.is_empty() {
            let executables = if home_upgrade {
                facts.home_executables
            } else {
                launcher_executables(&entry.path())?
            };
            live.push(LiveRun {
                run_id: id,
                reasons,
                state_schemas: facts.state_schemas,
                executables,
            });
        }
    }
    Ok((
        checked,
        live,
        waiting,
        resident_locks,
        unverifiable_runs,
        published,
    ))
}

/// Stop the old supervisor of every waiting resident before activation.
///
/// Called only after every refusal has been ruled out and while admission EX
/// and each resident's operation lock are held, so no message, land, or idle
/// expiry can change a round meanwhile. Each run is re-read first; a run that
/// left its between-rounds state (a concurrent `run cancel` or `run merge`)
/// refuses before its supervisor is signalled. SIGTERM is the supervisor's
/// graceful exit: it finishes its tick, appends `supervisor.exited`, and
/// removes its pid file; it never terminalizes the run or touches the worktree
/// or the `.creating` control files. The next `run message` (or `run merge`,
/// or `run reattach`) starts a supervisor from the new release.
///
/// On a refusal the error names every supervisor already stopped; those runs
/// are still waiting residents and resume the same way.
pub(super) fn stop_waiting_supervisors(
    waiting: &mut [WaitingResident],
    wait_secs: u64,
) -> Result<(), CliError> {
    let mut stopped: Vec<String> = Vec::new();
    let refuse = |error: CliError, stopped: &[String]| {
        error.with_details(serde_json::json!({ "stopped_supervisor_run_ids": stopped }))
    };
    for resident in waiting.iter_mut() {
        let Some((pid, start)) = resident.supervisor.clone() else {
            continue;
        };
        let deadline = Instant::now() + Duration::from_secs(wait_secs.max(1));
        let facts = read_run(&resident.paths, &resident.run_id, deadline, false)
            .map_err(|e| refuse(e, &stopped))?;
        if !facts.between_rounds {
            return Err(refuse(
                CliError::system(
                    "upgrade_not_quiescent",
                    format!(
                        "resident run {} is no longer waiting between rounds; admission was not changed",
                        resident.run_id
                    ),
                ),
                &stopped,
            ));
        }
        // Signal only the supervisor the survey saw, still recorded and still
        // the same process; one that exited meanwhile needs no signal.
        let target = crate::supervise::pid_file::to_pid_t(pid).filter(|_| {
            facts.record.as_ref() == Some(&(pid, start.clone())) && start.matches(pid) == Some(true)
        });
        if let Some(target) = target {
            // SAFETY: plain kill(2) on an in-range pid whose start identity
            // was just matched against the supervisor's own record.
            if unsafe { libc::kill(target, libc::SIGTERM) } != 0 {
                let error = io::Error::last_os_error();
                if error.raw_os_error() != Some(libc::ESRCH) {
                    return Err(refuse(
                        unverifiable(format!(
                            "signal supervisor pid {pid} of resident run {}: {error}",
                            resident.run_id
                        )),
                        &stopped,
                    ));
                }
            }
        }
        let stop_deadline = Instant::now() + Duration::from_secs(SUPERVISOR_STOP_SECS);
        while crate::supervise::pid_file::pid_live_with_identity(pid, &start) {
            if Instant::now() >= stop_deadline {
                return Err(refuse(
                    CliError::system(
                        "upgrade_supervisor_stop_timeout",
                        format!(
                            "supervisor pid {pid} of waiting resident run {} did not exit within {SUPERVISOR_STOP_SECS}s of SIGTERM; admission was not changed",
                            resident.run_id
                        ),
                    ),
                    &stopped,
                ));
            }
            std::thread::sleep(Duration::from_millis(25));
        }
        if target.is_some() {
            resident.supervisor_stopped = true;
            stopped.push(resident.run_id.clone());
        }
    }
    Ok(())
}

/// The Taskfleet executable each generated `candidate-launch-*.sh` invokes
/// for its worker handshake. The launcher writes that line with the creating
/// process's exact `current_exe()` as a single-quoted shell word.
fn launcher_executables(run_dir: &Path) -> Result<BTreeSet<String>, CliError> {
    let mut found = BTreeSet::new();
    for entry in std::fs::read_dir(run_dir).map_err(|e| io_error(run_dir, e))? {
        let entry = entry.map_err(|e| io_error(run_dir, e))?;
        let name = entry.file_name().to_string_lossy().to_string();
        if !(name.starts_with("candidate-launch-")
            && Path::new(&name)
                .extension()
                .is_some_and(|ext| ext.eq_ignore_ascii_case("sh")))
        {
            continue;
        }
        let path = entry.path();
        if !entry.file_type().map_err(|e| io_error(&path, e))?.is_file() {
            return Err(unverifiable(format!("unsafe launcher {}", path.display())));
        }
        let body = std::fs::read_to_string(&path).map_err(|e| io_error(&path, e))?;
        let exe = body.lines().find_map(handshake_executable).ok_or_else(|| {
            unverifiable(format!(
                "launcher {} names no worker-handshake executable",
                path.display()
            ))
        })?;
        found.insert(exe);
    }
    Ok(found)
}

fn owned_regular(path: &Path) -> bool {
    use std::os::unix::fs::MetadataExt as _;
    path.symlink_metadata()
        .is_ok_and(|m| m.is_file() && m.uid() == unsafe { libc::geteuid() })
}

/// Reattach can replace the supervisor independently of a worker's launcher.
/// Preserve its actual executable too, never a pathname now naming other bytes.
fn supervisor_executable(id: &str, pid: u32, start: &RecordedStart) -> Result<String, CliError> {
    use std::os::unix::fs::MetadataExt as _;
    let proc_exe = PathBuf::from(format!("/proc/{pid}/exe"));
    let started = start.matches(pid) == Some(true);
    let path = std::fs::read_link(&proc_exe)
        .ok()
        .and_then(|p| p.into_os_string().into_string().ok());
    if let Some(path) = &path {
        if started
            && proc_exe
                .metadata()
                .ok()
                .zip(std::fs::metadata(path).ok())
                .is_some_and(|(mapped, reachable)| {
                    mapped.dev() == reachable.dev() && mapped.ino() == reachable.ino()
                })
            && start.matches(pid) == Some(true)
        {
            return Ok(path.clone());
        }
    }
    if !crate::supervise::pid_file::pid_live_with_identity(pid, start) {
        return Err(CliError::system(
            "busy",
            "recorded supervisor changed during preview; retry",
        ));
    }
    if let Some(path) = path.filter(|_| started && start.matches(pid) == Some(true)) {
        let path = path.strip_suffix(" (deleted)").unwrap_or(&path);
        return Err(CliError::system(
            "continuity_missing",
            "restore the recorded supervisor's executable",
        )
        .with_details(serde_json::json!({"run_ids": [id], "paths": [path]})));
    }
    Err(unverifiable(format!(
        "unverifiable supervisor identity for run {id}"
    )))
}

fn home_launchers(dir: &Path, id: &str, required: bool) -> Result<BTreeSet<String>, CliError> {
    let paths = launcher_executables(dir)?;
    if required && paths.is_empty() {
        return Err(CliError::system(
            "continuity_missing",
            "missing launch evidence for an unsettled worker",
        )
        .with_details(serde_json::json!({"run_ids": [id], "paths": [dir]})));
    }
    Ok(paths)
}

/// Parse `'<exe>' 'worker-handshake' ...`, undoing the `'\''` quote escape.
fn handshake_executable(line: &str) -> Option<String> {
    let mut rest = line.strip_prefix('\'')?;
    let mut word = String::new();
    loop {
        let end = rest.find('\'')?;
        word.push_str(&rest[..end]);
        rest = &rest[end + 1..];
        match rest.strip_prefix("\\''") {
            Some(next) => {
                word.push('\'');
                rest = next;
            }
            None => break,
        }
    }
    rest.starts_with(" 'worker-handshake' ").then_some(word)
}

fn survey_staging(
    root: &Path,
    published: &BTreeSet<String>,
) -> Result<BTreeMap<String, Creation>, CliError> {
    let staging = taskfleet_core::staging_dir(root);
    let runs = taskfleet_core::runs_dir(&staging);
    let collection = runs.file_name().expect("collection basename");
    let entries = match std::fs::read_dir(&staging) {
        Ok(entries) => entries,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(BTreeMap::new()),
        Err(e) => return Err(io_error(&staging, e)),
    };
    let mut creations: BTreeMap<String, Creation> = BTreeMap::new();
    let mut control = Vec::new();
    let unpublished = |path: &Path| {
        unverifiable(format!(
            "unpublished creation state at {}; inspect/recover before activation",
            path.display()
        ))
    };
    for entry in entries {
        let entry = entry.map_err(|e| io_error(&staging, e))?;
        let path = entry.path();
        let file_type = entry.file_type().map_err(|e| io_error(&path, e))?;
        let Some(name) = entry.file_name().to_str().map(str::to_owned) else {
            return Err(unpublished(&path));
        };
        match name.as_str() {
            // The private Pi session store outlives publication by design.
            "pi-sessions" if file_type.is_dir() => {}
            // ensure_root(.creating) makes an empty logs/ directory.
            "logs"
                if file_type.is_dir()
                    && std::fs::read_dir(&path).is_ok_and(|mut d| d.next().is_none()) => {}
            _ if name.as_str() == collection && file_type.is_dir() => {
                for run in std::fs::read_dir(&path).map_err(|e| io_error(&path, e))? {
                    let run = run.map_err(|e| io_error(&path, e))?;
                    let run_path = run.path();
                    let id = run.file_name().to_str().map(str::to_owned);
                    let is_dir = run.file_type().is_ok_and(|t| t.is_dir());
                    match id.filter(|id| is_dir && RunId::parse_str(id).is_ok()) {
                        Some(id) => creations.entry(id).or_default().staging_dir = Some(run_path),
                        None => return Err(unpublished(&run_path)),
                    }
                }
            }
            _ => match control_file_run_id(&name) {
                Some(id) if !file_type.is_dir() => control.push((id, path)),
                _ => return Err(unpublished(&path)),
            },
        }
    }
    // A published run's control files belong to that run: its liveness is
    // judged by the run survey (a live run refuses on its own), and once it is
    // terminal they are inert leftovers its teardown removes. Releases before
    // terminal teardown swept them by name could leave them behind, so they
    // never count as creation state.
    for (id, path) in control {
        if !published.contains(&id) {
            creations.entry(id).or_default().control_files.push(path);
        }
    }
    Ok(creations)
}

fn creation_live(id: &str, why: String) -> CliError {
    CliError::system(
        "upgrade_creation_live",
        format!("creation {id} is not provably abandoned: {why}"),
    )
    .with_details(serde_json::json!({ "creation_ids": [id] }))
}

fn evidence_entry(
    path: &Path,
    valid: impl FnOnce(std::fs::FileType) -> bool,
) -> Result<bool, CliError> {
    match std::fs::symlink_metadata(path) {
        Ok(meta) if valid(meta.file_type()) => Ok(true),
        Ok(_) => Err(unverifiable(format!(
            "unexpected evidence entry {}",
            path.display()
        ))),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(false),
        Err(e) => Err(unverifiable(format!(
            "inspect evidence {}: {e}",
            path.display()
        ))),
    }
}

/// Check a manifest-less staging tree for a durable non-terminal bootstrap.
/// Both upgrade archival and keyed terminal reclaim must respect this
/// append-before-projection window. Caller holds the staging run lock if present.
pub(super) fn has_nonterminal_bootstrap(paths: &RunPaths) -> taskfleet_core::Result<bool> {
    let events = paths.events();
    match events.symlink_metadata() {
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(false),
        Err(e) => return Err(taskfleet_core::Error::io(events, e)),
        Ok(m) if m.is_file() => {}
        Ok(_) => {
            return Err(taskfleet_core::Error::CorruptEventLog {
                path: events,
                reason: "staging log is not a regular file".into(),
            })
        }
    }
    Ok(taskfleet_core::read_all_events(&events)?.iter().any(|e| {
        e.kind == "run.created" && e.data.get("transport").is_some_and(|t| t != "terminal")
    }))
}

/// Probe everything recorded inside one staging tree that could still write
/// it: its run lock, supervisor pid, recorded agents, and handshaked workers.
fn probe_staging(
    dir: &Path,
    id: &str,
    evidence: &mut Vec<String>,
    store_schema: Option<u32>,
) -> Result<(), CliError> {
    let meta = dir.symlink_metadata().map_err(|e| io_error(dir, e))?;
    if !meta.is_dir() {
        return Err(unverifiable(format!(
            "staging entry {} is not a directory",
            dir.display()
        )));
    }
    let lock = dir.join(".lock");
    let staging_lock = if evidence_entry(&lock, |kind| kind.is_file())? {
        let mut opts = OpenOptions::new();
        opts.read(true).write(true);
        taskfleet_core::nofollow(&mut opts);
        let file: File = opts.open(&lock).map_err(|e| io_error(&lock, e))?;
        match FileExt::try_lock(&file) {
            Ok(()) => {
                evidence.push("staging_lock_free".into());
                Some(file)
            }
            Err(TryLockError::WouldBlock) => {
                return Err(creation_live(id, "its staging lock is held".into()))
            }
            Err(TryLockError::Error(e)) => return Err(io_error(&lock, e)),
        }
    } else {
        None
    };
    let paths = RunPaths::new(dir, id.to_string())
        .map_err(|e| unverifiable(format!("invalid staging run {id}: {e}")))?;
    let manifest = read_manifest_opt(&paths).map_err(from_core)?;
    if let Some(manifest) = &manifest {
        check_store_schema(store_schema, manifest.schema_version, dir)?;
    }
    if manifest.is_none() && has_nonterminal_bootstrap(&paths).map_err(from_core)? {
        return Err(unverifiable(format!(
            "staging run {id} has a transport bootstrap without a manifest"
        )));
    }
    let structured = manifest
        .as_ref()
        .is_some_and(|m| !m.transport.is_terminal());
    if let Some(m) = manifest.as_ref().filter(|_| structured) {
        if staging_lock.is_none() {
            return Err(unverifiable(format!(
                "structured staging run {id} has no run lock"
            )));
        }
        // A crash after log fsync but before the node fold can hide launch
        // intent from the projections. Never move an unreconciled staging tail.
        let events = paths.events();
        if !events
            .symlink_metadata()
            .map_err(|e| io_error(&events, e))?
            .is_file()
        {
            return Err(unverifiable(format!(
                "structured staging run {id} has no regular event log"
            )));
        }
        let last = taskfleet_core::recover_last_seq(&events).map_err(from_core)?;
        if last == 0 || last != m.applied_seq {
            return Err(unverifiable(format!(
                "structured staging run {id} has an unreconciled event log"
            )));
        }
    }
    let pid_path = paths.supervisor_pid();
    if evidence_entry(&pid_path, |kind| kind.is_file())? {
        match crate::supervise::pid_file::read_pid_record(&pid_path) {
            Some((pid, start))
                if crate::supervise::pid_file::pid_live_with_identity(pid, &start) =>
            {
                return Err(creation_live(id, format!("supervisor pid {pid} is live")))
            }
            Some(_) => evidence.push("supervisor_dead".into()),
            None => {
                return Err(unverifiable(format!(
                    "unreadable supervisor pid record {}",
                    pid_path.display()
                )))
            }
        }
    }
    let nodes = paths.nodes_dir();
    if evidence_entry(&nodes, |kind| kind.is_dir())? {
        for entry in std::fs::read_dir(&nodes).map_err(|e| io_error(&nodes, e))? {
            let entry = entry.map_err(|e| io_error(&nodes, e))?;
            let name = entry.file_name().to_string_lossy().to_string();
            let node_id = name
                .strip_suffix(".json")
                .and_then(|stem| NodeId::parse_str(stem).ok())
                .ok_or_else(|| {
                    unverifiable(format!("unexpected node file {}", entry.path().display()))
                })?;
            let node = read_node_opt(&paths, &node_id)
                .map_err(from_core)?
                .ok_or_else(|| unverifiable(format!("vanished node {node_id} in {id}")))?;
            check_store_schema(store_schema, node.schema_version, dir)?;
            if let Some(attempt) = &node.structured_attempt {
                if !structured
                    || attempt.epoch.attempt != 0
                    || attempt.unit.is_some()
                    || attempt.claim.is_some()
                    || attempt.child.is_some()
                    || attempt.session.is_some()
                    || attempt.contained
                    || attempt.owner_seq != 0
                    || node.worker_exit.is_some()
                {
                    return Err(unverifiable(format!("structured staging run {id} has attempt activity; its manager invocation cannot be verified")));
                }
            }

            let live = node
                .agent_pid
                .and_then(|pid| u32::try_from(pid).ok())
                .is_some_and(|pid| {
                    crate::supervise::pid_file::pid_live_with_identity(
                        pid,
                        &crate::supervise::watchdog::RecordedStart::of_agent(&node),
                    )
                });
            if live {
                return Err(creation_live(id, format!("agent of {node_id} is live")));
            }
        }
        evidence.push("recorded_agents_dead".into());
        if structured {
            evidence.push("structured_launch_not_requested".into());
        }
    }
    for entry in std::fs::read_dir(dir).map_err(|e| io_error(dir, e))? {
        let entry = entry.map_err(|e| io_error(dir, e))?;
        let name = entry.file_name().to_string_lossy().to_string();
        let is_json = Path::new(&name)
            .extension()
            .is_some_and(|ext| ext.eq_ignore_ascii_case("json"));
        if !(name.starts_with("worker-handshake-") && is_json) {
            continue;
        }
        let path = entry.path();
        if !evidence_entry(&path, |kind| kind.is_file())? {
            return Err(unverifiable(format!(
                "vanished worker handshake {}",
                path.display()
            )));
        }
        let handshake: crate::worker_handshake::WorkerHandshake = std::fs::read(&path)
            .ok()
            .and_then(|bytes| serde_json::from_slice(&bytes).ok())
            .ok_or_else(|| {
                unverifiable(format!("unreadable worker handshake {}", path.display()))
            })?;
        let start = crate::supervise::watchdog::RecordedStart::new(
            Some(handshake.start_time),
            Some(&handshake.start_identity),
        );
        if crate::supervise::pid_file::pid_live_with_identity(handshake.pid, &start) {
            return Err(creation_live(
                id,
                format!("handshaked worker pid {} is live", handshake.pid),
            ));
        }
        evidence.push(format!("handshake_worker_dead:{name}"));
    }
    Ok(())
}

/// Whether a Unix socket has a listener. Nonblocking, so a listener with a
/// full accept queue cannot wedge the gate while it holds admission EX; such a
/// listener counts as live.
fn socket_has_listener(path: &Path) -> io::Result<bool> {
    use std::os::fd::{FromRawFd as _, OwnedFd};
    use std::os::unix::ffi::OsStrExt as _;
    let bytes = path.as_os_str().as_bytes();
    // SAFETY: sockaddr_un is plain old data; all-zero is a valid value.
    let mut addr: libc::sockaddr_un = unsafe { std::mem::zeroed() };
    if bytes.len() >= addr.sun_path.len() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "socket path too long",
        ));
    }
    addr.sun_family = libc::AF_UNIX as libc::sa_family_t;
    for (dst, src) in addr.sun_path.iter_mut().zip(bytes) {
        *dst = *src as libc::c_char;
    }
    // SAFETY: plain socket(2); the result is checked before use.
    let raw = unsafe { libc::socket(libc::AF_UNIX, libc::SOCK_STREAM, 0) };
    if raw < 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: `raw` is a freshly created descriptor owned by nobody else.
    let fd = unsafe { OwnedFd::from_raw_fd(raw) };
    let raw = std::os::fd::AsRawFd::as_raw_fd(&fd);
    // SAFETY: F_GETFL/F_SETFL on the descriptor owned above.
    let set = unsafe {
        let flags = libc::fcntl(raw, libc::F_GETFL);
        flags >= 0 && libc::fcntl(raw, libc::F_SETFL, flags | libc::O_NONBLOCK) >= 0
    };
    if !set {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: `addr` is an initialized sockaddr_un and the length matches it.
    let rc = unsafe {
        libc::connect(
            raw,
            (&raw const addr).cast::<libc::sockaddr>(),
            libc::socklen_t::try_from(std::mem::size_of::<libc::sockaddr_un>())
                .expect("sockaddr_un fits socklen_t"),
        )
    };
    if rc == 0 {
        return Ok(true);
    }
    let error = io::Error::last_os_error();
    match error.raw_os_error() {
        Some(libc::ECONNREFUSED) => Ok(false),
        Some(code) if code == libc::EAGAIN || code == libc::EINPROGRESS => Ok(true),
        _ => Err(error),
    }
}

/// Collect positive evidence that nothing can still write creation `id`.
/// Called only under admission EX (which already excludes the creator).
pub(super) fn prove_abandoned(
    root: &Path,
    id: &str,
    creation: &Creation,
    store_schema: Option<u32>,
) -> Result<Vec<String>, CliError> {
    let mut evidence = vec!["admission_exclusive_held".to_string()];
    if let Some(dir) = &creation.staging_dir {
        probe_staging(dir, id, &mut evidence, store_schema)?;
    }
    let lease = root
        .join("idempotency")
        .join("materializers")
        .join(format!("{id}.lease"));
    if evidence_entry(&lease, |kind| kind.is_file())? {
        match crate::idempotency::materializer_liveness(&lease.to_string_lossy()) {
            crate::idempotency::LeaseLiveness::Dead => {
                evidence.push("materializer_lease_released".into());
            }
            crate::idempotency::LeaseLiveness::Live => {
                return Err(creation_live(id, "its materializer lease is held".into()))
            }
            crate::idempotency::LeaseLiveness::Unverifiable => {
                return Err(unverifiable(format!(
                    "materializer lease {} cannot be probed",
                    lease.display()
                )))
            }
        }
    }
    for file in &creation.control_files {
        if !file.to_string_lossy().ends_with(".sock") {
            continue;
        }
        if !evidence_entry(file, |kind| kind.is_socket())? {
            return Err(unverifiable(format!(
                "vanished Pi message socket {}",
                file.display()
            )));
        }
        match socket_has_listener(file) {
            Ok(true) => {
                return Err(creation_live(
                    id,
                    format!("Pi message socket {} accepts connections", file.display()),
                ))
            }
            Ok(false) => {
                evidence.push(format!(
                    "message_socket_refused:{}",
                    file.file_name().unwrap_or_default().to_string_lossy()
                ));
            }
            Err(e) => {
                return Err(unverifiable(format!(
                    "probe Pi message socket {}: {e}",
                    file.display()
                )))
            }
        }
    }
    Ok(evidence)
}

/// Destination for an abandoned creation. Refuses to reuse one, so an earlier
/// abandonment is never overwritten.
pub(super) fn abandon_destination(root: &Path, id: &str) -> Result<PathBuf, CliError> {
    let archive = abandoned_dir(root);
    match archive.symlink_metadata() {
        Ok(meta) if !meta.is_dir() => {
            return Err(unverifiable(format!(
                "{} is not a real directory",
                archive.display()
            )))
        }
        Ok(_) => (),
        Err(e) if e.kind() == io::ErrorKind::NotFound => (),
        Err(e) => return Err(io_error(&archive, e)),
    }
    let dest = archive.join(id);
    match dest.symlink_metadata() {
        Ok(_) => Err(unverifiable(format!(
            "{} already exists; inspect the earlier abandonment of {id}",
            dest.display()
        ))),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(dest),
        Err(e) => Err(io_error(&dest, e)),
    }
}

pub(super) fn private_dir(path: &Path) -> Result<(), CliError> {
    match path.symlink_metadata() {
        Ok(meta) if meta.is_dir() => Ok(()),
        Ok(_) => Err(unverifiable(format!(
            "{} is not a real directory",
            path.display()
        ))),
        Err(e) if e.kind() == io::ErrorKind::NotFound => {
            let mut builder = std::fs::DirBuilder::new();
            #[cfg(unix)]
            {
                use std::os::unix::fs::DirBuilderExt as _;
                builder.mode(0o700);
            }
            builder.create(path).map_err(|e| io_error(path, e))?;
            sync_dir(path.parent().unwrap_or(path))
        }
        Err(e) => Err(io_error(path, e)),
    }
}

pub(super) fn sync_dir(dir: &Path) -> Result<(), CliError> {
    File::open(dir)
        .and_then(|d| d.sync_all())
        .map_err(|e| io_error(dir, e))
}

/// Rename a proven-abandoned creation aside, recording why first.
pub(super) fn move_aside(
    root: &Path,
    id: &str,
    creation: &Creation,
    evidence: Vec<String>,
    receipt_id: &str,
    store_schema: Option<u32>,
) -> Result<Abandoned, CliError> {
    private_dir(&abandoned_dir(root))?;
    let dest = abandon_destination(root, id)?;
    private_dir(&dest)?;
    let mut renames = Vec::new();
    if let Some(dir) = &creation.staging_dir {
        renames.push((dir.clone(), dest.join("run")));
    }
    for file in &creation.control_files {
        renames.push((
            file.clone(),
            dest.join(file.file_name().unwrap_or_default()),
        ));
    }
    let record = serde_json::json!({
        "creation_id": id,
        "abandoned_at": jiff::Timestamp::now(),
        "receipt_id": receipt_id,
        "taskfleet_version": env!("CARGO_PKG_VERSION"),
        "evidence": evidence,
        "moves": renames.iter().map(|(from, to)| serde_json::json!({
            "from": from.display().to_string(),
            "to": to.display().to_string(),
        })).collect::<Vec<_>>(),
        "restore": "rename each `to` back to its `from` while no taskfleet process uses this state root",
    });
    taskfleet_core::atomic::write_json_atomic(&dest.join("abandoned.json"), &record)
        .map_err(from_core)?;
    let mut moved = Vec::new();
    for (index, (from, to)) in renames.iter().enumerate() {
        std::fs::rename(from, to).map_err(|e| io_error(from, e))?;
        if index == 0 && creation.staging_dir.is_some() {
            // A surviving launcher's handshake that landed between the probes
            // and this rename is now inside the moved tree; any later one
            // fails closed because its bound staging path no longer exists.
            // Re-probe so neither window hides a live worker.
            if let Err(error) = probe_staging(to, id, &mut Vec::new(), store_schema) {
                let restored = std::fs::rename(to, from).is_ok();
                return Err(error.with_details(serde_json::json!({
                    "creation_ids": [id],
                    "restored": restored,
                    "moved_to": to.display().to_string(),
                })));
            }
        }
        moved.push(from.display().to_string());
        if let Some(parent) = from.parent() {
            sync_dir(parent)?;
        }
    }
    sync_dir(&dest)?;
    Ok(Abandoned {
        creation_id: id.to_string(),
        moved_to: dest.display().to_string(),
        moved,
        evidence,
    })
}

#[cfg(test)]
mod tests {
    use super::control_file_run_id;

    #[test]
    fn handshake_line_names_the_launcher_executable() {
        use super::handshake_executable;
        assert_eq!(
            handshake_executable("'/opt/v0.17.1/taskfleet' 'worker-handshake' '--path' 'x'")
                .as_deref(),
            Some("/opt/v0.17.1/taskfleet")
        );
        assert_eq!(
            handshake_executable("'/o'\\''d/taskfleet' 'worker-handshake' '--pid' \"$$\"")
                .as_deref(),
            Some("/o'd/taskfleet")
        );
        assert_eq!(handshake_executable("'/bin/pi' '--print'"), None);
        assert_eq!(handshake_executable("exec '/x' run-worker"), None);
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn supervisor_executable_requires_the_recorded_process_identity() {
        use super::RecordedStart;
        use crate::supervise::pid_file::{read_pid_record, write_pid};
        let dir = tempfile::tempdir().unwrap();
        let record = dir.path().join("supervisor.pid");
        let pid = std::process::id();
        write_pid(&record, pid).unwrap();
        let (pid, start) = read_pid_record(&record).unwrap();
        let exe = super::supervisor_executable("fixture", pid, &start).unwrap();
        assert_eq!(std::path::Path::new(&exe), std::env::current_exe().unwrap());
        assert!(
            super::supervisor_executable("fixture", pid, &RecordedStart::new(None, None)).is_err()
        );
    }

    #[test]
    fn control_files_name_their_run() {
        let id = "01m5sx7xmqpmmp5dv2dm4hes7t";
        assert_eq!(
            control_file_run_id(&format!("message-{id}.ts")).as_deref(),
            Some(id)
        );
        assert_eq!(
            control_file_run_id(&format!("message-{id}-12.sock")).as_deref(),
            Some(id)
        );
        assert_eq!(control_file_run_id(&format!("message-{id}-.sock")), None);
        assert_eq!(control_file_run_id(&format!("message-{id}.tsx")), None);
        assert_eq!(control_file_run_id("message-not-a-run.ts"), None);
        assert_eq!(
            control_file_run_id(&format!("round-{id}-3.reported")).as_deref(),
            Some(id)
        );
        assert_eq!(control_file_run_id("orphan"), None);
    }
}
