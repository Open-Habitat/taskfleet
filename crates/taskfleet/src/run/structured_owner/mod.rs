//! Attempt ownership for opt-in Pi workers and disposable protocol fixtures.
//! A published structured attempt never reaches the terminal watchdog. The run
//! supervisor settles work; only the separate owner touches the harness pipes.

mod acp;
mod claude;
mod codex;
pub(crate) mod conversation;
mod duplex;
mod expected_launch;
mod manager;
mod native_sign_in;
mod outbox;
mod owner;
pub(super) mod parent;
mod pi;
mod worker;
pub(crate) use pi::qualify_pi;
pub(crate) fn manager_ready() -> Result<(), CliError> {
    manager::preflight()
}
pub(crate) use worker::{
    emit_create, preflight_worker, prepare_worker, require_worker, verify_worker_checkout,
    worker_active, worker_authority, worker_cancel, worker_interruptible,
};

use std::fs::File;
use std::io::{self, Read};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use serde_json::json;
use sha2::{Digest, Sha256};
use taskfleet_core::structured::delivery::{self, Ledger, Target};
use taskfleet_core::structured::{
    AttemptCandidate, AttemptChange, AttemptControl, AttemptControlFact as Fact, AttemptEpoch,
    AttemptTransition, StructuredAttempt, WorkerTransport, ATTEMPT_CONTROL, ATTEMPT_TRANSITION,
};
use taskfleet_core::{LockedRun, Manifest, Node, NodeId, RunId, RunLock, RunPaths};
use uuid::Uuid;

use super::{admission, direct, from_core, supervisor_spawn, writer_fence};
use crate::error::CliError;
use crate::idempotency::{self, CreatorLease, MaterializerLease, Reservation, ReservationRecord};

const ADAPTER: &str = "owner-fixture-v1";
const REQUEST: &str = "structured-initial";
const MAX_INPUT: usize = 4096;
const POLL: Duration = Duration::from_millis(100);

#[derive(clap::Subcommand, Debug)]
pub(crate) enum Action {
    Create {
        #[arg(long)]
        repo: PathBuf,
        #[arg(long)]
        source: String,
        #[arg(long)]
        fixture: PathBuf,
        #[arg(long, conflicts_with_all = ["codex_rpc_fixture", "claude_sdk_fixture"])]
        pi_rpc_fixture: bool,
        #[arg(long, conflicts_with = "claude_sdk_fixture")]
        codex_rpc_fixture: bool,
        #[arg(long)]
        claude_sdk_fixture: bool,
        #[arg(long)]
        key: String,
        #[arg(long)]
        no_hooks: bool,
    },
    Owner {
        run: String,
        generation: Uuid,
    },
    HeldExec {
        run: String,
        generation: Uuid,
    },
    Cancel {
        run: String,
    },
    Post {
        run: String,
        #[arg(long)]
        key: String,
        #[arg(long, conflicts_with = "follow_up")]
        dialog: Option<Uuid>,
        #[arg(long)]
        follow_up: bool,
    },
    Receipt {
        run: String,
        id: Uuid,
    },
}

pub(crate) fn dispatch(action: Action) -> Result<(), CliError> {
    match action {
        Action::Create {
            repo,
            source,
            fixture,
            pi_rpc_fixture,
            codex_rpc_fixture,
            claude_sdk_fixture,
            key,
            no_hooks,
        } => {
            let revision = if pi_rpc_fixture {
                delivery::PI_RPC
            } else if codex_rpc_fixture {
                delivery::CODEX_RPC
            } else if claude_sdk_fixture {
                delivery::CLAUDE_SDK
            } else {
                delivery::FIXTURE
            };
            create(&repo, &source, &fixture, &key, no_hooks, revision)
        }
        Action::Owner { run, generation } => owner::run(&exact(&run)?, generation),
        Action::HeldExec { run, generation } => owner::held_exec(&exact(&run)?, generation),
        Action::Cancel { run } => locked(&exact(&run)?, |paths, w, state| {
            if pi::native(&state.attempt()?.candidate) {
                return Err(CliError::user(
                    "fixture_only",
                    "use run cancel for a production worker",
                ));
            }
            if !state.cancelled && !state.attempt()?.contained {
                state.control(paths, w, Fact::Cancelled)?;
            }
            Ok(())
        }),
        Action::Post {
            run,
            key,
            dialog,
            follow_up,
        } => {
            let paths = exact(&run)?;
            fixture_opt_in()?;
            let mut bytes = vec![];
            io::stdin()
                .take((delivery::MAX_BODY + 1) as u64)
                .read_to_end(&mut bytes)
                .map_err(error)?;
            let target = dialog.map_or(
                if follow_up {
                    Target::FollowUp
                } else {
                    Target::Message
                },
                |dialog| Target::Reply { dialog },
            );
            let id = locked(&paths, |paths, w, state| {
                outbox::queue(paths, w, &state, &key, target, &bytes)
            })?;
            print_receipt(&paths, id)
        }
        Action::Receipt { run, id } => {
            let paths = exact(&run)?;
            fixture_opt_in()?;
            print_receipt(&paths, id)
        }
    }
}

fn print_receipt(paths: &RunPaths, id: Uuid) -> Result<(), CliError> {
    let _ = maintain_outbox(paths);
    let receipt = locked(paths, |paths, _, state| {
        let receipt = state
            .ledger
            .receipts
            .get(&id)
            .cloned()
            .ok_or_else(|| error("unknown delivery request"))?;
        outbox::sync_journal(paths)?;
        Ok(receipt)
    })?;
    println!("{}", serde_json::to_string(&receipt).map_err(error)?);
    Ok(())
}

fn error(message: impl std::fmt::Display) -> CliError {
    CliError::system("structured_owner_unverified", message.to_string())
}

fn node_id() -> NodeId {
    NodeId::parse_str("n-0001").expect("internal single-node run")
}

fn exact(run: &str) -> Result<RunPaths, CliError> {
    super::run_paths_exact(
        &crate::home::root_dir()?,
        &RunId::parse_str(run).map_err(error)?,
    )
}

fn home_digest(home: &Path) -> String {
    format!("{:x}", Sha256::digest(home.as_os_str().as_bytes()))
}

fn digest(file: &mut File) -> Result<String, CliError> {
    let mut hash = Sha256::new();
    io::copy(file, &mut hash).map_err(error)?;
    Ok(format!("{:x}", hash.finalize()))
}

fn uid() -> u32 {
    // SAFETY: geteuid has no preconditions.
    unsafe { libc::geteuid() }
}

fn ensure_private_file(file: &File) -> Result<(), CliError> {
    let m = file.metadata().map_err(error)?;
    if !m.is_file() || m.uid() != uid() || m.mode() & 0o7777 != 0o600 || m.nlink() != 1 {
        return Err(error("expected a private, same-user regular file"));
    }
    Ok(())
}

fn request(paths: &RunPaths) -> Result<Vec<u8>, CliError> {
    let dir = writer_fence::open_directory(&paths.root, 3, false).map_err(error)?;
    let file = writer_fence::open_at(&dir, REQUEST, libc::O_RDONLY | libc::O_NONBLOCK, 0)?;
    ensure_private_file(&file)?;
    let mut bytes = vec![];
    file.take((MAX_INPUT + 1) as u64)
        .read_to_end(&mut bytes)
        .map_err(error)?;
    if bytes.is_empty() || bytes.len() > MAX_INPUT || bytes.last() != Some(&b'\n') {
        return Err(error("invalid fixture request size or framing"));
    }
    Ok(bytes)
}

fn fixture_opt_in() -> Result<(), CliError> {
    let home = crate::home::logical_root()?;
    if std::env::var_os("TASKFLEET_TEST_STRUCTURED_HOME")
        .as_deref()
        .map(Path::new)
        != Some(home.as_path())
    {
        return Err(error("structured fixture creation is disabled; explicitly select a disposable TASKFLEET_HOME and set TASKFLEET_TEST_STRUCTURED_HOME to that canonical path"));
    }
    Ok(())
}

fn create(
    repo: &Path,
    source: &str,
    fixture: &Path,
    key: &str,
    no_hooks: bool,
    revision: &str,
) -> Result<(), CliError> {
    let root = crate::home::root_dir()?;
    fixture_opt_in()?;
    if root.canonicalize().map_err(error)? != root {
        return Err(error("use a canonical state home"));
    }
    let repo = repo.canonicalize().map_err(error)?;
    let repo_text = repo
        .to_str()
        .ok_or_else(|| error("fixture repo path is not UTF-8"))?;
    let fixture = fixture.canonicalize().map_err(error)?;
    let executable = fixture
        .to_str()
        .ok_or_else(|| error("fixture executable path is not UTF-8"))?;
    let executable_digest = digest(&mut File::open(&fixture).map_err(error)?)?;
    let mut bytes = vec![];
    io::stdin()
        .take((MAX_INPUT + 1) as u64)
        .read_to_end(&mut bytes)
        .map_err(error)?;
    if bytes.last() != Some(&b'\n')
        || bytes.len() > MAX_INPUT
        || bytes[..bytes.len() - 1].contains(&b'\n')
        || key.trim().is_empty()
        || std::str::from_utf8(&bytes).is_err()
    {
        return Err(error(
            "require a key and one newline-terminated fixture input frame (at most 4096 bytes)",
        ));
    }
    if revision != delivery::FIXTURE && !no_hooks {
        return Err(error("native protocol fixtures require --no-hooks"));
    }
    let admission = admission::admit(&root)?;
    writer_fence::preflight(&root)?;
    let keys = root.join(".structured-fixtures");
    writer_fence::open_directory(&keys, 2, true).map_err(error)?;
    let secret = outbox::create_secret(&root)?;
    let signature = outbox::mac(
        &secret,
        &(
            "fixture-create",
            revision,
            executable,
            &executable_digest,
            no_hooks,
            &bytes,
        ),
    )?;
    let id = {
        let proposed = taskfleet_core::new_run_id();
        let lease = MaterializerLease::acquire(&root, &proposed)?;
        let mut reservation = ReservationRecord::new(
            &proposed,
            CreatorLease {
                pid: std::process::id(),
                pid_start_secs: crate::supervise::watchdog::pid_start_time(std::process::id()),
                started_at: jiff::Timestamp::now(),
                materializer_lease_path: Some(lease.path().display().to_string()),
            },
        );
        reservation.structured_request = Some(signature.clone());
        match idempotency::reserve_in(&keys, Some(repo_text), Some(source), key, &reservation)? {
            Reservation::AlreadyReserved(prior) => {
                // Keep lookup of v1 reservations readable. Never create a
                // new legacy signature or feed legacy input to a v2 owner.
                let legacy = || {
                    format!(
                        "{:x}",
                        Sha256::digest(
                            serde_json::to_vec(&json!([
                                ADAPTER,
                                executable,
                                executable_digest,
                                no_hooks,
                                bytes
                            ]))
                            .expect("fixture reservation tuple is serializable")
                        )
                    )
                };
                if prior.structured_request.as_ref().is_none_or(|value| {
                    value != &signature && (revision != delivery::FIXTURE || value != &legacy())
                }) {
                    return Err(error(
                        "idempotency key already used for a different operation",
                    ));
                }
                let paths = exact(&prior.run_id)?;
                if !paths.manifest().is_file() {
                    return Err(error(format!("run {}: reserved but not published; preserve staging and inspect the direct preparation journal before any new invocation", prior.run_id)));
                }
                // A lost response is a lookup, not new launch authority.
                return print_create(&paths, "published");
            }
            Reservation::Reserved => (),
        }
        direct::crash_at("reservation");
        let public = exact(&proposed)?;
        let dir = taskfleet_core::runs_dir(&taskfleet_core::staging_dir(&root)).join(&proposed);
        writer_fence::open_directory(&dir, 4, true).map_err(error)?;
        let stage = RunPaths::from_validated(&dir, public.run_id.clone()).map_err(from_core)?;
        direct::crash_at("request");
        let plan = direct::prepare_structured(
            &repo,
            Some(source),
            &format!("wt/{proposed}"),
            &dir,
            no_hooks,
        )?;
        let epoch = AttemptEpoch {
            state_home_digest: home_digest(&root),
            run_id: public.run_id.clone(),
            node_id: node_id(),
            attempt: 0,
            generation: Uuid::new_v4(),
        };
        let candidate = match revision {
            delivery::PI_RPC => pi::candidate(executable, executable_digest),
            delivery::CODEX_RPC => codex::candidate(executable, executable_digest),
            delivery::CLAUDE_SDK => claude::candidate(executable, executable_digest),
            _ => AttemptCandidate {
                candidate_index: 0,
                harness: delivery::FIXTURE.into(),
                executable: executable.into(),
                version: "2".into(),
                executable_digest,
                adapter_revision: delivery::FIXTURE.into(),
                model: "fixture".into(),
                settings_sources: vec![],
                trust_policy: "fixture-only".into(),
                capabilities: vec!["correlated-delivery".into(), "typed-dialog".into()],
            },
        };
        RunLock::with_lock(&stage, |w| {
            let append = |kind, node, data| taskfleet_core::append_and_apply_unlocked(w, &stage, kind, node, None, data);
            append("run.created", None, json!({"kind":"spinoff", "title":"structured owner fixture", "lifecycle":"autonomous", "transport":"structured", "repo": repo, "source_branch":plan.source}))?;
            direct::crash_at("manifest");
            append("node.created", Some(&epoch.node_id), json!({"kind":"spinoff", "branch":plan.branch, "base_sha":plan.base, "worktree_path":plan.checkout}))?;
            direct::crash_at("node");
            append(ATTEMPT_TRANSITION, Some(&epoch.node_id), json!(AttemptTransition { epoch: epoch.clone(), change: AttemptChange::Prepared { candidate } }))?;
            Ok(())
        }).map_err(from_core)?;
        {
            let guard = RunLock::acquire_existing(&stage.lock()).map_err(from_core)?;
            outbox::stage(&stage, &guard.witness(), &epoch, true, &bytes)?;
        }
        direct::crash_at("prepared");
        std::fs::rename(&dir, &public.root).map_err(error)?;
        for path in [&dir, &public.root] {
            File::open(path.parent().expect("run parent"))
                .and_then(|f| f.sync_all())
                .map_err(error)?;
        }
        direct::crash_at("published");
        proposed
    };
    drop(admission);
    let paths = exact(&id)?;
    let phase = match supervisor_spawn::spawn_for_run(&paths, &id) {
        Ok(supervisor_spawn::SupervisorSpawn::Confirmed { .. }) => "supervisor-confirmed",
        _ => "published",
    };
    print_create(&paths, phase)
}

fn print_create(paths: &RunPaths, phase: &str) -> Result<(), CliError> {
    let mut result = json!({"run_id": paths.run_id, "phase": phase});
    locked(paths, |paths, _, s| {
        if s.v2() {
            let receipt = s
                .ledger
                .receipts
                .values()
                .find(|r| r.target == Target::Initial)
                .ok_or_else(|| error("published fixture is missing initial intent"))?;
            outbox::sync_journal(paths)?;
            result["request_id"] = json!(receipt.id);
            result["delivery_phase"] = json!(receipt.phase);
        }
        Ok(())
    })?;
    println!("{result}");
    Ok(())
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Dispatch {
    Held,
    Authorized,
    Claimed,
}

fn is_fixture(a: &StructuredAttempt) -> bool {
    let c = &a.candidate;
    pi::qualified(c)
        || pi::native(c)
        || codex::qualified(c)
        || codex::conversation(c)
        || acp::recorded(c)
        || claude::qualified(c)
        || (matches!(c.adapter_revision.as_str(), ADAPTER | delivery::FIXTURE)
            && c.harness == c.adapter_revision
            && c.trust_policy == "fixture-only")
}

// Transport loss, cancellation, authentication and reattachment are independent journal facts.
#[allow(clippy::struct_excessive_bools)]
struct State {
    manifest: Manifest,
    node: Node,
    cgroup: Option<String>,
    dispatch: Dispatch,
    cancelled: bool,
    lost: bool,
    reconnect_unverified: bool,
    auth_required: bool,
    journal_complete: bool,
    startup_refusal: Option<conversation::StartupRefusalReason>,
    cancel_note: Option<String>,
    status: taskfleet_core::Status,
    ledger: Ledger,
}

impl State {
    fn chat(&self) -> Option<&taskfleet_core::conversation::Conversation> {
        self.manifest.conversation.as_deref()
    }

    fn chat_closing(&self) -> bool {
        use taskfleet_core::conversation::Phase;
        self.chat()
            .is_some_and(|c| matches!(c.phase, Phase::Parking | Phase::Ending | Phase::Ended))
    }

    fn cwd(&self) -> Option<&str> {
        if let Some(chat) = self.chat() {
            chat.workspace.cwd().to_str()
        } else {
            self.node.worktree_path.as_deref()
        }
    }

    fn finishing(&self) -> bool {
        self.attempt().is_ok_and(|a| pi::released(&a.candidate))
            && (self.node.status.is_terminal()
                || crate::supervise::round_reported_by_current_attempt(&self.node))
    }

    fn attempt(&self) -> Result<&StructuredAttempt, CliError> {
        self.node
            .structured_attempt
            .as_deref()
            .ok_or_else(|| error("no prepared attempt"))
    }

    fn control(&self, paths: &RunPaths, w: &LockedRun<'_>, fact: Fact) -> Result<(), CliError> {
        let a = self.attempt()?;
        append(
            paths,
            w,
            ATTEMPT_CONTROL,
            json!(AttemptControl {
                epoch: a.epoch.clone(),
                invocation_id: a.claim.as_ref().map(|c| c.invocation_id),
                fact,
            }),
        )
    }
}

fn append(
    paths: &RunPaths,
    w: &LockedRun<'_>,
    kind: &str,
    data: serde_json::Value,
) -> Result<(), CliError> {
    taskfleet_core::append_and_apply_unlocked(w, paths, kind, Some(&node_id()), None, data)
        .map(|_| ())
        .map_err(from_core)
}

fn transition(
    paths: &RunPaths,
    w: &LockedRun<'_>,
    epoch: &AttemptEpoch,
    change: AttemptChange,
) -> Result<(), CliError> {
    append(
        paths,
        w,
        ATTEMPT_TRANSITION,
        json!(AttemptTransition {
            epoch: epoch.clone(),
            change
        }),
    )
}

fn locked<T>(
    paths: &RunPaths,
    f: impl FnOnce(&RunPaths, &LockedRun<'_>, State) -> Result<T, CliError>,
) -> Result<T, CliError> {
    locked_inner(paths, false, f)
}

fn locked_inner<T>(
    paths: &RunPaths,
    include_closed: bool,
    f: impl FnOnce(&RunPaths, &LockedRun<'_>, State) -> Result<T, CliError>,
) -> Result<T, CliError> {
    let root = published_root(paths)?;
    let guard = RunLock::acquire_existing(&paths.lock()).map_err(from_core)?;
    check_transport(paths)?;
    taskfleet_core::replay_unapplied_unlocked(&guard.witness(), paths).map_err(from_core)?;
    let state = read_state(paths, root, include_closed)?;
    f(paths, &guard.witness(), state)
}

fn published_root(paths: &RunPaths) -> Result<&Path, CliError> {
    writer_fence::open_directory(&paths.root, 3, false).map_err(error)?;
    let root = outbox::root(paths);
    if paths.root != taskfleet_core::run_dir(root, &paths.run_id) {
        return Err(error(
            "attempt is not in the canonical published state home",
        ));
    }
    Ok(root)
}

fn check_transport(paths: &RunPaths) -> Result<Manifest, CliError> {
    let m = taskfleet_core::read_manifest(paths).map_err(from_core)?;
    if m.kind == taskfleet_core::Kind::Conversation
        && !taskfleet_core::read_node_opt(paths, &node_id())
            .map_err(from_core)?
            .and_then(|n| n.structured_attempt)
            .is_some_and(|a| conversation::recorded(&a.candidate))
    {
        return Err(CliError::user(
            "conversation_inactive",
            "no conversation owner is qualified in this build",
        ));
    }
    if m.transport != WorkerTransport::Structured {
        return Err(CliError::user(
            "structured_controls_unsupported",
            "run does not use structured transport",
        ));
    }
    Ok(m)
}

// Called under a shared lock for read-only inspection or under the exclusive
// lock after replay for control commands and owner writes.
fn read_state(paths: &RunPaths, root: &Path, include_closed: bool) -> Result<State, CliError> {
    let manifest = check_transport(paths)?;
    let node = taskfleet_core::read_node(paths, &node_id()).map_err(from_core)?;
    if !include_closed && manifest.status.is_terminal() {
        return Err(error("not a live structured run"));
    }
    let mut state = State {
        manifest: manifest.clone(),
        node,
        status: manifest.status,
        cgroup: None,
        dispatch: Dispatch::Held,
        cancelled: false,
        lost: false,
        reconnect_unverified: false,
        auth_required: false,
        journal_complete: false,
        startup_refusal: None,
        cancel_note: None,
        ledger: Ledger::default(),
    };
    let a = state.attempt()?;
    if a.epoch.state_home_digest != home_digest(root)
        || !is_fixture(a)
        || ((codex::conversation(&a.candidate) || acp::recorded(&a.candidate))
            && state.chat().is_none())
    {
        return Err(error("no qualified fixture attempt for this state home"));
    }
    let epoch = a.epoch.clone();
    let events = taskfleet_core::read_all_events(&paths.events()).map_err(from_core)?;
    state.journal_complete =
        conversation::operation::complete_cut(paths, &events, manifest.applied_seq);
    for ev in events {
        if ev.seq > manifest.applied_seq {
            continue;
        }
        if ev.kind == "supervisor.exited" && ev.node_id.is_none() {
            if let Some(refusal) = ev
                .data
                .get("startup_refusal")
                .and_then(|v| {
                    serde_json::from_value::<conversation::StartupRefusal>(v.clone()).ok()
                })
                .filter(|r| r.epoch == epoch)
            {
                state.startup_refusal = Some(refusal.reason);
            }
        }
        if ev.node_id.as_ref() != Some(&epoch.node_id) {
            continue;
        }
        if ev.kind == "node.structured_auth_required"
            && ev.data["generation"] == json!(epoch.generation)
        {
            state.auth_required = true;
        }
        if ev.kind == "node.structured_cancel_note"
            && !state.cancelled
            && ev.data["generation"] == json!(epoch.generation)
        {
            state.cancel_note = ev.data["note"].as_str().map(str::to_owned);
        }
        if ev.kind == delivery::EVENT {
            state
                .ledger
                .apply(serde_json::from_value(ev.data).map_err(error)?, ev.ts)
                .map_err(error)?;
            continue;
        }
        if ev.kind != ATTEMPT_CONTROL {
            continue;
        }
        let control: AttemptControl = serde_json::from_value(ev.data).map_err(error)?;
        if control.epoch != epoch {
            continue;
        }
        match control.fact {
            Fact::Scope { cgroup } => state.cgroup = Some(cgroup),
            Fact::Authorize => state.dispatch = Dispatch::Authorized,
            Fact::Sending => state.dispatch = Dispatch::Claimed,
            Fact::Cancelled => state.cancelled = true,
            Fact::TransportLost => state.lost = true,
            Fact::ReconnectUnverified => state.reconnect_unverified = true,
            Fact::Reconnected => state.reconnect_unverified = false,
        }
    }
    Ok(state)
}

pub(crate) fn verify_fixture(paths: &RunPaths, manifest: &Manifest) -> Result<(), CliError> {
    if manifest.kind == taskfleet_core::Kind::Conversation {
        check_transport(paths)?;
        return Ok(());
    }
    // Older dormant structured records keep their read-only refusal. Check
    // without replay or writing any owner/supervisor state for such records.
    let known = RunLock::with_shared_lock(&paths.lock(), || {
        Ok(taskfleet_core::read_node_opt(paths, &node_id())?
            .and_then(|n| n.structured_attempt)
            .is_some_and(|a| is_fixture(&a)))
    })
    .is_ok_and(|known| known);
    if !known {
        return super::require_terminal_transport(manifest);
    }
    locked_inner(paths, true, |_, _, state| {
        if state.status.is_terminal()
            && !(pi::released(&state.attempt()?.candidate) && state.attempt()?.contained)
        {
            return Err(error("not a live structured run"));
        }
        Ok(())
    })
}

fn request_launch(paths: &RunPaths) -> Result<(), CliError> {
    let root = crate::home::root_dir()?;
    let _admission = admission::admit(&root)?;
    let pending = locked(paths, |_, _, s| {
        let a = s.attempt()?;
        Ok((a.unit.is_none() && !a.contained && !s.cancelled && !s.finishing()).then(|| a.clone()))
    })?;
    if let Some(a) = pending {
        // A missing user bus or unsupported client must not consume the one
        // start request. After intent is durable, any failed start is ambiguous.
        manager::preflight().map_err(|e| {
            conversation::with_startup_refusal(
                &a,
                e,
                conversation::StartupRefusalReason::NativeManagerUnavailable,
            )
        })?;
    }
    let launch = locked(paths, |paths, w, state| {
        let a = state.attempt()?;
        if a.unit.is_some() || a.contained {
            return Ok(None);
        }
        if state.cancelled || state.finishing() || state.chat_closing() {
            transition(
                paths,
                w,
                &a.epoch,
                AttemptChange::Contained {
                    invocation_id: None,
                },
            )?;
            return Ok(None);
        }
        if pi::released(&a.candidate)
            && (state.node.retry_attempts != a.epoch.attempt
                || !state.ledger.receipts.values().any(|r| {
                    r.epoch == a.epoch
                        && r.target == Target::Initial
                        && r.phase == delivery::Phase::Unsent
                }))
        {
            return Err(error(
                "no private initial input committed for the current Pi attempt",
            ));
        }
        if state.chat().is_some() {
            conversation::launch_checks(&state, a)?;
        }
        let unit = manager::unit(&a.epoch);
        transition(
            paths,
            w,
            &a.epoch,
            AttemptChange::LaunchRequested { unit: unit.clone() },
        )?;
        Ok(Some((unit, a.clone())))
    })?;
    if let Some((unit, attempt)) = launch {
        direct::crash_at("launch-intent");
        // Intent without proof of a claim is ambiguous, including when the
        // start client times out. Never issue StartTransientUnit twice.
        if let Err(e) = manager::start(&root, &unit, &attempt.epoch) {
            if !conversation::recorded(&attempt.candidate) && !pi::native(&attempt.candidate) {
                return Err(e);
            }
            // A client error is not proof the request failed. Surface the
            // blocked phase and keep observing the same unit, never retry it.
            record_reconnect_failure(paths, &attempt)?;
            return Ok(());
        }
        direct::crash_at("unit-requested");
    }
    Ok(())
}

pub(crate) fn supervise(
    paths: &RunPaths,
    stop: impl Fn() -> bool,
    limit: Option<u32>,
) -> Result<(), CliError> {
    if stop() {
        return Ok(());
    }
    if check_transport(paths)?.kind == taskfleet_core::Kind::Conversation {
        return conversation::supervise(paths, stop, limit);
    }
    let production = locked_inner(paths, true, |_, _, s| {
        Ok(pi::released(&s.attempt()?.candidate))
    })?;
    if !production {
        request_launch(paths)?;
    }
    let mut since = Instant::now();
    let mut round_notified = None;
    for _ in 0..limit.unwrap_or(u32::MAX) {
        if stop() {
            return Ok(());
        }
        if production {
            if worker::settle(paths)? {
                return Ok(());
            }
            let (pending, contained) = locked_inner(paths, true, |_, _, s| {
                let a = s.attempt()?;
                Ok((a.unit.is_none() && !a.contained, a.contained))
            })?;
            if pending {
                request_launch(paths)?;
                since = Instant::now();
            }
            if contained {
                crate::supervise::resident::tick(paths, paths.run_id.as_str(), &mut round_notified);
            } else {
                tick(paths, &mut since)?;
            }
        } else if tick(paths, &mut since)? {
            return Ok(());
        }
        std::thread::sleep(POLL);
    }
    Ok(())
}

fn maintain_outbox(paths: &RunPaths) -> Result<(), CliError> {
    locked(paths, |paths, w, state| outbox::maintain(paths, w, &state))
}

fn tick(paths: &RunPaths, since: &mut Instant) -> Result<bool, CliError> {
    // Payload-store trouble is not authority to leave a cancelled unit alive.
    let _ = maintain_outbox(paths);
    let (a, cgroup, worker_exited, cancelled) = locked(paths, |_, _, s| {
        let stop_requested = s.cancelled || s.finishing() || s.chat_closing();
        Ok((
            s.attempt()?.clone(),
            s.cgroup,
            s.node.worker_exit.is_some(),
            stop_requested,
        ))
    })?;
    if a.contained {
        return Ok(true);
    }
    let unit = manager::unit(&a.epoch);
    if a.unit.as_ref() != Some(&unit) {
        return Err(error("recorded unit is not the expected generation"));
    }
    let (Some(claim), Some(cgroup)) = (&a.claim, cgroup) else {
        if since.elapsed() >= Duration::from_secs(3) {
            record_reconnect_failure(paths, &a)?;
        }
        return Ok(false);
    };
    if let Ok(cursor) = owner::reconnect(&a) {
        *since = Instant::now();
        authorize_reconnect(paths, &a, cursor)?;
    } else if manager::contained(&unit, claim, a.child.as_ref(), &cgroup) {
        let contained = locked(paths, |paths, w, s| {
            let current = s.attempt()?;
            if current.epoch != a.epoch
                || current.claim != a.claim
                || current.child != a.child
                || current.contained
            {
                return Ok(false);
            }
            if current.child.is_some()
                && s.node.worker_exit.is_none()
                && !s.lost
                && !s.chat_closing()
            {
                s.control(paths, w, Fact::TransportLost)?;
            }
            transition(
                paths,
                w,
                &a.epoch,
                AttemptChange::Contained {
                    invocation_id: Some(claim.invocation_id),
                },
            )?;
            Ok(true)
        })?;
        if contained {
            let _ = maintain_outbox(paths);
        }
        return Ok(contained);
    } else if since.elapsed() >= Duration::from_secs(3) {
        record_reconnect_failure(paths, &a)?;
        if cancelled && !worker_exited {
            // Containment may finish between the query and pidfd acquisition.
            // No fallback signal on a stale or unverifiable observation.
            let _ = manager::stop_owner(&unit, claim, &cgroup);
        }
    }
    Ok(false)
}

fn authorize_reconnect(
    paths: &RunPaths,
    observed: &StructuredAttempt,
    cursor: u64,
) -> Result<(), CliError> {
    locked(paths, |paths, w, s| {
        let current = s.attempt()?;
        if current.epoch != observed.epoch || current.claim != observed.claim || current.contained {
            return Ok(());
        }
        if current.owner_seq < cursor {
            return Err(error(
                "owner advertised a cursor not present in the journal",
            ));
        }
        if s.reconnect_unverified {
            s.control(paths, w, Fact::Reconnected)?;
        }
        if current.session.is_some()
            && !s.fenced()
            && (!pi::released(&current.candidate)
                || s.ledger
                    .receipts
                    .values()
                    .any(|r| r.epoch == current.epoch && r.target == Target::Initial))
            && s.node.worker_exit.is_none()
            && s.dispatch == Dispatch::Held
            && !s.cancelled
            && !s.lost
        {
            if pi::released(&current.candidate) {
                if s.status == taskfleet_core::Status::Pending {
                    taskfleet_core::append_and_apply_unlocked(
                        w,
                        paths,
                        "run.status",
                        None,
                        None,
                        json!({"status":"running"}),
                    )
                    .map_err(from_core)?;
                }
                if s.node.status == taskfleet_core::Status::Pending {
                    append(paths, w, "node.status", json!({"status":"running"}))?;
                }
            }
            if s.chat().is_some() {
                if conversation::policy(&s.manifest, &current.candidate).is_err() {
                    return Ok(());
                }
                conversation::activate(paths, w, &s)?;
            }
            s.control(paths, w, Fact::Authorize)?;
            direct::crash_at("authorized");
        }
        Ok(())
    })
}

fn record_reconnect_failure(paths: &RunPaths, a: &StructuredAttempt) -> Result<(), CliError> {
    locked(paths, |paths, w, s| {
        let current = s.attempt()?;
        if current.epoch == a.epoch
            && current.claim == a.claim
            && !current.contained
            && !s.reconnect_unverified
        {
            s.control(paths, w, Fact::ReconnectUnverified)?;
        }
        Ok(())
    })
}
