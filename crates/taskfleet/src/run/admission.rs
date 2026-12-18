//! Global worker-admission gate. Lock order: admission SH -> idempotency ->
//! per-run locks; upgrade EX -> per-run SH reads. Never acquire admission while
//! holding a per-run lock. The lock file is permanent (never unlink it), and
//! all versions participating in this protocol must use the same state root.
//! Before launching activation we persist an inhibit marker under EX. A dead
//! parent, timed-out child, or detached setsid descendant can never reopen
//! admissions by merely releasing the flock. Only a trusted synchronous
//! activation success, or explicit operator recovery, removes the marker.

use std::collections::{BTreeMap, BTreeSet};
use std::fs::{File, OpenOptions};
use std::io;
use std::os::fd::AsRawFd;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::{Duration, Instant};

use fs4::{FileExt, TryLockError};
use serde::{Deserialize, Serialize};
use taskfleet_core::STATE_SCHEMA_VERSION;

use crate::error::CliError;
use crate::output::{self, OutputFormat, OutputSpec};
use crate::run::from_core;
use crate::run::upgrade_survey::{self, Abandoned, LiveRun, Survey, WaitingResident, RECEIPT_DIR};
use crate::store::{self, Owner, Stores, LEGACY_SCHEMA};

const FILE: &str = ".worker-admission.lock";
const DEFAULT_WAIT: u64 = 10;
const INHIBIT: &str = ".worker-admission-inhibited";

pub(super) struct Gate(File);

fn acquire(root: &Path, exclusive: bool, wait: u64) -> Result<Gate, CliError> {
    std::fs::create_dir_all(root).map_err(|e| io_error(root, e))?;
    let path = root.join(FILE);
    // Refuse a redirected lock path. O_NOFOLLOW backs up the lstat check.
    if path
        .symlink_metadata()
        .is_ok_and(|m| m.file_type().is_symlink())
    {
        return Err(CliError::system(
            "admission_lock_invalid",
            format!("symlink lock: {}", path.display()),
        ));
    }
    let mut opts = OpenOptions::new();
    opts.read(true).write(true).create(true).truncate(false);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.mode(0o600).custom_flags(libc::O_NOFOLLOW);
    }
    let file = opts.open(&path).map_err(|e| io_error(&path, e))?;
    let deadline = Instant::now() + Duration::from_secs(wait);
    loop {
        let result = if exclusive {
            FileExt::try_lock(&file)
        } else {
            FileExt::try_lock_shared(&file)
        };
        match result {
            Ok(()) => return Ok(Gate(file)),
            Err(TryLockError::WouldBlock) if Instant::now() < deadline => {
                std::thread::sleep(Duration::from_millis(25));
            }
            Err(TryLockError::WouldBlock) => {
                return Err(CliError::system(
                    "admission_busy",
                    format!(
                        "worker admission lock {} busy after {wait}s; retry later",
                        path.display()
                    ),
                ))
            }
            Err(TryLockError::Error(e)) => return Err(io_error(&path, e)),
        }
    }
}

fn io_error(path: &Path, e: io::Error) -> CliError {
    CliError::system("admission_lock_io", format!("{}: {e}", path.display()))
}

/// Acquired before any create-side idempotency or per-run lock and held until
/// the create call returns, including child publication and replay repair.
pub(super) fn admit(root: &Path) -> Result<Gate, CliError> {
    let root =
        crate::store::active().map_or(root, |stores| stores.root(crate::store::Owner::Legacy));
    let gate = acquire(root, false, DEFAULT_WAIT)?;
    ensure_not_inhibited(root)?;
    crate::store::check_admission_binding(root)?;
    Ok(gate)
}

fn ensure_not_inhibited(root: &Path) -> Result<(), CliError> {
    let path = root.join(INHIBIT);
    match path.symlink_metadata() {
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(()),
        Ok(_) => Err(CliError::system("upgrade_inhibited", format!(
            "worker admission inhibited at {}; inspect activation and descendants, then use run upgrade-lock --recover --confirm-quiescent with a trusted synchronous reconciliation command", path.display()
        ))),
        Err(e) => Err(io_error(&path, e)),
    }
}

fn sync_root(root: &Path) -> Result<(), CliError> {
    File::open(root)
        .and_then(|dir| dir.sync_all())
        .map_err(|e| io_error(root, e))
}

fn inhibit(root: &Path) -> Result<(), CliError> {
    let path = root.join(INHIBIT);
    let mut opts = OpenOptions::new();
    opts.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.mode(0o600).custom_flags(libc::O_NOFOLLOW);
    }
    let file = opts.open(&path).map_err(|e| io_error(&path, e))?;
    file.sync_all().map_err(|e| io_error(&path, e))?;
    sync_root(root)
}

/// The two 0.28 gates still honor a nonempty marker but cannot recover it.
/// Preserve the writer decision and launch paths across attempts so recovery
/// cannot bless replacement bytes by taking a new baseline.
#[derive(Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
struct PartitionInhibit {
    version: u32,
    continuation: store::Continuation,
    launcher_sha256: BTreeMap<String, String>,
}

fn inhibit_partitioned(root: &Path, record: &PartitionInhibit) -> Result<(), CliError> {
    use std::os::unix::fs::PermissionsExt as _;
    let path = root.join(INHIBIT);
    let mut temp = tempfile::Builder::new()
        .prefix(".worker-admission-pending-")
        .permissions(std::fs::Permissions::from_mode(0o600))
        .tempfile_in(root)
        .map_err(|e| io_error(&path, e))?;
    serde_json::to_writer(&mut temp, record).map_err(|e| io_error(&path, io::Error::other(e)))?;
    temp.as_file().sync_all().map_err(|e| io_error(&path, e))?;
    temp.persist(&path).map_err(|e| io_error(&path, e.error))?;
    sync_root(root)
}

#[derive(Eq, PartialEq)]
enum Inhibition {
    Legacy,
    Partitioned(PartitionInhibit),
}

fn read_inhibit(root: &Path) -> Result<Option<Inhibition>, CliError> {
    use std::os::unix::fs::{MetadataExt as _, OpenOptionsExt as _};
    let path = root.join(INHIBIT);
    let invalid = || {
        CliError::system(
            "upgrade_state_unverifiable",
            format!("invalid inhibit marker at {}", path.display()),
        )
    };
    let file = match OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(&path)
    {
        Ok(file) => file,
        Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(_) => return Err(invalid()),
    };
    let meta = file.metadata().map_err(|_| invalid())?;
    if !meta.is_file() {
        return Err(invalid());
    }
    if meta.len() == 0 {
        return Ok(Some(Inhibition::Legacy));
    }
    if meta.uid() != unsafe { libc::geteuid() }
        || meta.mode() & 0o7777 != 0o600
        || meta.nlink() != 1
    {
        return Err(invalid());
    }
    let record: PartitionInhibit = serde_json::from_reader(file).map_err(|_| invalid())?;
    if record.version != 1 {
        return Err(invalid());
    }
    Ok(Some(Inhibition::Partitioned(record)))
}

fn clear_inhibit(root: &Path, expected: Inhibition) -> Result<(), CliError> {
    let path = root.join(INHIBIT);
    if read_inhibit(root)? != Some(expected) {
        return Err(CliError::system(
            "upgrade_state_unverifiable",
            format!(
                "inhibit marker changed at {}; admission remains blocked",
                path.display()
            ),
        ));
    }
    std::fs::remove_file(&path).map_err(|e| io_error(&path, e))?;
    sync_root(root)
}

/// Operator inputs to [`upgrade`]; each override flag is a separate, explicit
/// acceptance (see `upgrade_survey` for what each one may accept). The bools
/// mirror independent CLI flags.
#[allow(clippy::struct_excessive_bools)]
pub(super) struct UpgradeArgs {
    pub wait_secs: u64,
    pub command_timeout_secs: u64,
    pub argv: Vec<String>,
    pub recover: bool,
    pub confirm_quiescent: bool,
    pub allow_live_runs: bool,
    pub target_state_schema: Option<u32>,
    pub predecessor: Option<(PathBuf, String)>,
    pub abandon_stale_creations: bool,
}

#[derive(Serialize)]
struct UpgradeResult {
    /// True only when nothing was overridden: no live run accepted and no
    /// creation abandoned.
    quiescent: bool,
    checked_runs: usize,
    command_exit: i32,
    recovered: bool,
    state_schema_version: u32,
    accepted_live_runs: Vec<LiveRun>,
    abandoned_creations: Vec<Abandoned>,
    /// Resident runs between rounds that crossed the activation untouched
    /// except for their stopped supervisor; not an override.
    waiting_residents: Vec<WaitingResident>,
    /// Override receipt under `<root>/upgrade-receipts/`; null when no
    /// override accepted anything.
    receipt: Option<String>,
    /// Executables the accepted runs' launchers call (worker handshake,
    /// `run-worker`, Claude hooks). The activation must leave each in place
    /// or replace it in place while those runs live.
    predecessor_executables: Vec<PredecessorExecutable>,
    #[serde(skip_serializing_if = "Option::is_none")]
    state_transition: Option<store::Transition>,
}

#[derive(Clone, Serialize)]
struct PredecessorExecutable {
    path: String,
    run_ids: Vec<String>,
    present_after_activation: bool,
}

#[derive(Serialize)]
struct Receipt<'a> {
    receipt_id: &'a str,
    created_at: jiff::Timestamp,
    taskfleet_version: &'static str,
    mode: &'static str,
    activation_program: &'a str,
    state_schema_version: u32,
    target_state_schema: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    state_transition: Option<store::Transition>,
    #[serde(skip_serializing_if = "BTreeMap::is_empty")]
    launcher_sha256: &'a BTreeMap<String, String>,
    accepted_live_runs: &'a [LiveRun],
    abandoned_creations: &'a [Abandoned],
    outcome: &'a str,
}

fn write_receipt(root: &Path, receipt: &Receipt<'_>) -> Result<String, CliError> {
    let dir = root.join(RECEIPT_DIR);
    upgrade_survey::private_dir(&dir)?;
    let path = dir.join(format!("{}.json", receipt.receipt_id));
    taskfleet_core::atomic::write_json_atomic(&path, receipt).map_err(from_core)?;
    Ok(path.display().to_string())
}

/// Decide, before any mutation, what the survey allows. Every refusal leaves
/// admission and state exactly as they were.
fn accept(
    root: &Path,
    survey: &Survey,
    args: &UpgradeArgs,
    store_schema: Option<u32>,
) -> Result<Vec<(String, Vec<String>)>, CliError> {
    let creation_ids: Vec<&String> = survey.creations.keys().collect();
    if !creation_ids.is_empty() && !args.abandon_stale_creations {
        let (id, creation) = survey.creations.iter().next().expect("nonempty");
        let path = creation
            .staging_dir
            .clone()
            .or_else(|| creation.control_files.first().cloned())
            .unwrap_or_else(|| taskfleet_core::staging_dir(root));
        return Err(CliError::system(
            "upgrade_state_unverifiable",
            format!(
                "unpublished creation state at {} (creation {id}); inspect it, or pass --abandon-stale-creations to move provably abandoned creations aside",
                path.display()
            ),
        )
        .with_details(serde_json::json!({"creation_ids": creation_ids})));
    }
    let blockers: Vec<&String> = survey.live.iter().map(|r| &r.run_id).collect();
    if !args.allow_live_runs && (!blockers.is_empty() || !survey.unverifiable_runs.is_empty()) {
        let blockers: Vec<&String> = blockers
            .into_iter()
            .chain(&survey.unverifiable_runs)
            .collect();
        return Err(CliError::system(
            "upgrade_not_quiescent",
            format!(
                "{} live, awaiting-input, or recoverable runs block activation: {}; --allow-live-runs --target-state-schema <N> accepts them when the target release keeps this state schema",
                blockers.len(),
                blockers.iter().map(|s| s.as_str()).collect::<Vec<_>>().join(", ")
            ),
        )
        .with_details(serde_json::json!({
            "run_ids": blockers,
            "checked_runs": survey.checked_runs,
            "runs": survey.live,
        })));
    }
    if !survey.unverifiable_runs.is_empty() {
        return Err(CliError::system(
            "upgrade_state_unverifiable",
            format!(
                "unreadable supervisor pid record in runs {}; no override accepts an unclassifiable run",
                survey.unverifiable_runs.join(", ")
            ),
        )
        .with_details(serde_json::json!({"run_ids": survey.unverifiable_runs})));
    }
    if !blockers.is_empty() && args.target_state_schema.is_none() {
        return Err(CliError::user(
            "upgrade_target_schema_required",
            "--allow-live-runs requires --target-state-schema",
        ));
    }
    // A waiting resident never blocks, so it needs no flag. When the operator
    // does declare the target state schema, it is held to it like a live run:
    // the declaration says the new release continues runs at that schema.
    if args.target_state_schema.is_some() || store_schema.is_some() {
        let target =
            store_schema.unwrap_or_else(|| args.target_state_schema.expect("target declared"));
        let blockers: Vec<&String> = blockers
            .iter()
            .copied()
            .chain(survey.waiting_residents.iter().map(|r| &r.run_id))
            .collect();
        let mismatched: Vec<&String> = survey
            .live
            .iter()
            .map(|r| (&r.run_id, &r.state_schemas))
            .chain(
                survey
                    .waiting_residents
                    .iter()
                    .map(|r| (&r.run_id, &r.state_schemas)),
            )
            .filter(|(_, schemas)| schemas.iter().any(|v| *v != target))
            .map(|(id, _)| id)
            .collect();
        if (store_schema.is_none() && target != STATE_SCHEMA_VERSION) || !mismatched.is_empty() {
            return Err(CliError::system(
                "upgrade_state_schema_incompatible",
                format!(
                    "live runs may only cross an upgrade with a matching writer: target {target} for {}, mismatched runs [{}]; settle the live runs first",
                    root.display(),
                    mismatched.iter().map(|s| s.as_str()).collect::<Vec<_>>().join(", ")
                ),
            )
            .with_details(serde_json::json!({
                "target_state_schema": target,
                "state_schema_version": STATE_SCHEMA_VERSION,
                "run_ids": blockers,
                "mismatched_run_ids": mismatched,
            })));
        }
    }
    let mut proven = Vec::new();
    for (id, creation) in &survey.creations {
        let evidence = upgrade_survey::prove_abandoned(root, id, creation, store_schema)?;
        upgrade_survey::abandon_destination(root, id)?;
        proven.push((id.clone(), evidence));
    }
    Ok(proven)
}

struct CheckedStore<'a> {
    root: &'a Path,
    schema: Option<u32>,
    survey: Survey,
    proven: Vec<(String, Vec<String>)>,
}

fn check_stores<'a>(
    root: &'a Path,
    partitioned: bool,
    active: Option<&'a Stores>,
    args: &UpgradeArgs,
) -> Result<Vec<CheckedStore<'a>>, CliError> {
    if partitioned
        && args
            .target_state_schema
            .is_some_and(|target| target != STATE_SCHEMA_VERSION)
    {
        return Err(CliError::system(
            "upgrade_state_schema_incompatible",
            format!("partitioned gate requires a target native schema of {STATE_SCHEMA_VERSION}"),
        ));
    }
    let roots = std::iter::once((root, partitioned.then_some(LEGACY_SCHEMA)))
        .chain(active.map(|stores| (stores.root(Owner::Native), Some(STATE_SCHEMA_VERSION))));
    let mut ids = BTreeSet::new();
    let mut checked = Vec::new();
    for (root, schema) in roots {
        let survey = upgrade_survey::survey(root, args.wait_secs, schema)?;
        let occupied = survey
            .published
            .iter()
            .chain(survey.creations.keys())
            .collect::<BTreeSet<_>>();
        for id in occupied {
            if !ids.insert(id.clone()) {
                return Err(CliError::system(
                    "ambiguous_run_store",
                    format!("run {id} has evidence in both stores"),
                ));
            }
        }
        let proven = accept(root, &survey, args, schema)?;
        checked.push(CheckedStore {
            root,
            schema,
            survey,
            proven,
        });
    }
    Ok(checked)
}

fn launcher_digest(path: &str) -> Result<String, CliError> {
    store::executable_digest(Path::new(path)).map_err(|error| CliError::system(
        "upgrade_predecessor_unavailable",
        format!("live launchers require {path}: {error}; restore the owning executable before admitting workers"),
    ))
}

/// Hold an exclusive gate over a trusted fleet activation argv. No shell is
/// involved. The lock fd is inherited by the immediate child, so killing the
/// CLI parent cannot silently unlock while its activation process still runs.
pub(super) fn upgrade(
    args: UpgradeArgs,
    spec: &OutputSpec,
    warnings: &[String],
) -> Result<(), CliError> {
    let root = crate::home::logical_root()?;
    let gate = acquire(&root, true, args.wait_secs)?;
    crate::store::check_admission_binding(&root)?;
    let recover = args.recover;
    let previous_inhibit = if recover {
        if !args.confirm_quiescent {
            return Err(CliError::system("upgrade_recovery_unconfirmed", "recovery requires --confirm-quiescent after verifying all previous activation writers have stopped"));
        }
        Some(read_inhibit(&root)?.ok_or_else(|| {
            CliError::system(
                "upgrade_recovery_unneeded",
                "no inhibited upgrade to recover",
            )
        })?)
    } else {
        ensure_not_inhibited(&root)?;
        None
    };
    let active = store::active();
    if let Some(stores) = active {
        stores.verify_policy()?;
    }
    let prepared = args
        .predecessor
        .as_ref()
        .map(|(path, digest)| Stores::prepare(&root, path.clone(), digest.clone()))
        .transpose()?;
    let continuation = active.or(prepared.as_ref());
    let mut launcher_digests = match previous_inhibit {
        Some(Inhibition::Partitioned(record)) => {
            if !continuation.is_some_and(|stores| stores.continuation() == &record.continuation) {
                return Err(CliError::system("upgrade_recovery_policy_mismatch", "recovery requires the original retained predecessor path and digest; repeat the first activation's predecessor flags if the policy was not published"));
            }
            record.launcher_sha256
        }
        _ => BTreeMap::new(),
    };
    let mut surveys = check_stores(&root, continuation.is_some(), active, &args)?;
    let checked = surveys.iter().map(|s| s.survey.checked_runs).sum();
    let accepted_live_runs: Vec<_> = surveys
        .iter()
        .flat_map(|s| s.survey.live.iter().cloned())
        .collect();
    if let Some(stores) = continuation {
        stores.legacy_command()?;
        let paths = accepted_live_runs
            .iter()
            .flat_map(|r| &r.executables)
            .chain(surveys.iter().flat_map(|s| {
                s.survey
                    .waiting_residents
                    .iter()
                    .flat_map(|r| &r.executables)
            }));
        for path in paths.collect::<BTreeSet<_>>() {
            if !launcher_digests.contains_key(path) {
                launcher_digests.insert(path.clone(), launcher_digest(path)?);
            }
        }
    }
    for store in &mut surveys {
        // The legacy continuation is not being replaced. The native writer
        // may change, so restart its waiting supervisors on their next round.
        if store.schema != Some(LEGACY_SCHEMA) {
            upgrade_survey::stop_waiting_supervisors(
                &mut store.survey.waiting_residents,
                args.wait_secs,
            )?;
        }
    }
    let waiting_residents: Vec<_> = surveys
        .iter()
        .flat_map(|s| s.survey.waiting_residents.iter().cloned())
        .collect();
    let inhibition = if let Some(stores) = continuation {
        let record = PartitionInhibit {
            version: 1,
            continuation: stores.continuation().clone(),
            launcher_sha256: launcher_digests.clone(),
        };
        inhibit_partitioned(&root, &record)?;
        Inhibition::Partitioned(record)
    } else {
        if !recover {
            inhibit(&root)?;
        }
        Inhibition::Legacy
    };
    // Admission is now excluded (marker or prior marker plus EX). Move the
    // proven-abandoned creations aside and record every override before the
    // activation can change the installation.
    let receipt_id = ulid::Ulid::new().to_string().to_lowercase();
    let mut abandoned = Vec::new();
    for store in &mut surveys {
        for (id, evidence) in std::mem::take(&mut store.proven) {
            abandoned.push(upgrade_survey::move_aside(
                store.root,
                &id,
                &store.survey.creations[&id],
                evidence,
                &receipt_id,
                store.schema,
            )?);
        }
    }
    let overridden = !accepted_live_runs.is_empty() || !abandoned.is_empty();
    let receipt_for = |outcome: &str| -> Result<Option<String>, CliError> {
        if !overridden {
            return Ok(None);
        }
        write_receipt(
            &root,
            &Receipt {
                receipt_id: &receipt_id,
                created_at: jiff::Timestamp::now(),
                taskfleet_version: env!("CARGO_PKG_VERSION"),
                mode: if recover { "recover" } else { "activate" },
                activation_program: &args.argv[0],
                state_schema_version: STATE_SCHEMA_VERSION,
                target_state_schema: args.target_state_schema,
                state_transition: continuation.map(|_| store::transition()),
                launcher_sha256: &launcher_digests,
                accepted_live_runs: &accepted_live_runs,
                abandoned_creations: &abandoned,
                outcome,
            },
        )
        .map(Some)
    };
    let receipt = receipt_for("activating")?;
    let override_details = || {
        serde_json::json!({
            "receipt": receipt,
            "accepted_live_runs": accepted_live_runs.iter().map(|r| &r.run_id).collect::<Vec<_>>(),
            "abandoned_creations": abandoned.iter().map(|a| &a.creation_id).collect::<Vec<_>>(),
        })
    };
    let stopped: Vec<&String> = waiting_residents
        .iter()
        .filter(|r| r.supervisor_stopped)
        .map(|r| &r.run_id)
        .collect();
    let fail = |error: CliError, outcome: &str| -> CliError {
        let mut details = serde_json::Map::new();
        if !stopped.is_empty() {
            details.insert(
                "stopped_supervisor_run_ids".into(),
                serde_json::json!(stopped),
            );
        }
        if overridden {
            // The pre-activation receipt already names every override; a
            // failed final rewrite must not mask the activation error.
            let _ = receipt_for(outcome);
            if let serde_json::Value::Object(o) = override_details() {
                details.extend(o);
            }
        }
        if details.is_empty() {
            error
        } else {
            error.with_details(serde_json::Value::Object(details))
        }
    };
    if let (None, Some(stores)) = (active, &prepared) {
        stores
            .provision()
            .map_err(|e| fail(e, "provision_failed"))?;
    }
    let program = &args.argv;
    let mut cmd = Command::new(&program[0]);
    cmd.args(&program[1..]);
    // Activation output belongs on stderr; stdout is reserved for the JSON
    // result. A trusted program may emit diagnostics without corrupting it.
    cmd.stdout(std::process::Stdio::from(std::io::stderr()));
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        let fd = gate.0.as_raw_fd();
        // SAFETY: only async-signal-safe fcntl in the forked child, before exec.
        unsafe {
            cmd.pre_exec(move || {
                let flags = libc::fcntl(fd, libc::F_GETFD);
                if flags < 0 || libc::fcntl(fd, libc::F_SETFD, flags & !libc::FD_CLOEXEC) < 0 {
                    return Err(io::Error::last_os_error());
                }
                Ok(())
            });
        }
    }
    let mut child = cmd.spawn().map_err(|e| {
        fail(
            CliError::system(
                "upgrade_command_failed",
                format!("start {:?}: {e}", program[0]),
            ),
            "spawn_failed",
        )
    })?;
    let deadline = Instant::now() + Duration::from_secs(args.command_timeout_secs);
    let status = loop {
        if let Some(status) = child.try_wait().map_err(|e| {
            fail(
                CliError::system(
                    "upgrade_command_failed",
                    format!("wait for activation: {e}"),
                ),
                "wait_failed",
            )
        })? {
            break status;
        }
        if Instant::now() >= deadline {
            let _ = child.kill();
            let _ = child.wait();
            return Err(fail(CliError::system("upgrade_command_timeout", format!(
                "activation exceeded {}s; admission remains inhibited; inspect detached descendants and reconcile before recovery", args.command_timeout_secs
            )), "timeout"));
        }
        std::thread::sleep(Duration::from_millis(25));
    };
    if !status.success() {
        return Err(fail(
            CliError::system(
                "upgrade_command_failed",
                format!(
                    "activation exited with {status}; inspect and retry or roll back under the gate"
                ),
            ),
            "failed",
        ));
    }
    if let Some(stores) = continuation {
        stores
            .verify_policy()
            .and_then(|()| stores.legacy_command().map(|_| ()))
            .map_err(|e| fail(e, "continuation_unavailable"))?;
        for (path, digest) in &launcher_digests {
            if launcher_digest(path).map_err(|e| fail(e, "continuation_unavailable"))? != *digest {
                return Err(fail(CliError::system("upgrade_predecessor_unavailable", format!("activation changed the executable used by live launchers: {path}; restore the original artifact")), "continuation_unavailable"));
            }
        }
    }
    clear_inhibit(&root, inhibition).map_err(|e| fail(e, "marker_unclearable"))?;
    let mut warnings = warnings.to_vec();
    if overridden && receipt_for("completed").is_err() {
        warnings.push(format!(
            "override receipt {} still reads outcome=activating",
            receipt.as_deref().unwrap_or_default()
        ));
    }
    let mut dependents = std::collections::BTreeMap::<&str, Vec<String>>::new();
    for run in &accepted_live_runs {
        for exe in &run.executables {
            dependents.entry(exe).or_default().push(run.run_id.clone());
        }
    }
    let predecessor_executables: Vec<PredecessorExecutable> = dependents
        .into_iter()
        .map(|(path, run_ids)| {
            let present = Path::new(path).is_file();
            if !present {
                warnings.push(format!(
                    "predecessor executable {path} is missing after activation; accepted live runs {} call it from their launchers and Claude hooks and will fail until it is restored",
                    run_ids.join(", ")
                ));
            }
            PredecessorExecutable {
                path: path.to_string(),
                run_ids,
                present_after_activation: present,
            }
        })
        .collect();
    let result = UpgradeResult {
        quiescent: !overridden,
        checked_runs: checked,
        command_exit: 0,
        recovered: recover,
        state_schema_version: STATE_SCHEMA_VERSION,
        accepted_live_runs,
        abandoned_creations: abandoned,
        waiting_residents,
        receipt,
        predecessor_executables,
        state_transition: continuation.map(|_| store::transition()),
    };
    match spec.format {
        OutputFormat::Text => {
            println!("upgrade completed; {checked} runs checked");
            for run in &result.accepted_live_runs {
                println!(
                    "accepted live run {} ({})",
                    run.run_id,
                    run.reasons.join(", ")
                );
            }
            for resident in &result.waiting_residents {
                let supervisor = match (resident.supervisor_pid, resident.supervisor_stopped) {
                    (Some(pid), true) => format!(
                        "; stopped its supervisor pid {pid}, which its next `run message` restarts"
                    ),
                    _ => String::new(),
                };
                println!(
                    "kept waiting resident {} between rounds{supervisor}",
                    resident.run_id
                );
            }
            for creation in &result.abandoned_creations {
                println!(
                    "abandoned creation {} moved to {}",
                    creation.creation_id, creation.moved_to
                );
            }
            if let Some(receipt) = &result.receipt {
                println!("override receipt: {receipt}");
            }
            for warning in &warnings {
                eprintln!("warning: {warning}");
            }
        }
        _ => output::emit_envelope(&result, spec, &warnings)?,
    }
    drop(gate);
    Ok(())
}
