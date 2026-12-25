//! `run create` — top-level + child-spawn run initialization.
//!
//! Top-level: materializes the worktree + tmux window + agent in an invisible
//! staging run dir, emits `node.created` with the discovered agent PID, then
//! atomically publishes the run and spawns its supervisor. A caller interrupted
//! while native materialization is under load can therefore never leave a
//! visible zero-node run behind.
//!
//! Child-spawn (`--parent-run-id` + `--parent-node-id`) follows the same staging
//! protocol, then emits `child.spawned` only after the child is published. This
//! keeps the parent's DAG bookkeeping transactional: a failed spawn emits NO
//! `child.spawned`, so it cannot leave a phantom 0-node child in `pending` on
//! the parent (issue: failed-spawn-leaves-phantom-child). The CLI does NOT spawn
//! a supervisor for the child — the parent's supervisor sees `child.spawned` in
//! its tail-follow loop and is the sole spawner of child supervisors
//! (single-arbiter invariant, design.md §7.2).

use std::fmt::Write as _;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use jiff::{SignedDuration, Timestamp};
use serde::Serialize;
use serde_json::{json, Value};

use taskfleet_core::schema::ModelRefusalLaunch;
use taskfleet_core::{
    ensure_root, new_run_id, AgentOwner, Kind, Lifecycle, Manifest, Node, NodeId, ResidentPolicy,
    RunId, RunPaths,
};

use crate::error::CliError;
use crate::idempotency;
use crate::output::{self, OutputFormat, OutputSpec};
use crate::run::worker::{classify_worker, WorkerState};
use crate::run::{
    from_core, kind_kebab, lifecycle_for, lifecycle_kebab, parse_node_id, parse_run_id,
    require_nonempty, run_paths_exact, spawn, supervisor_spawn,
};

/// Drop-releases an idempotency reservation unless disarmed.
///
/// Armed the moment `reserve` wins the key; disarmed only once the complete run
/// has been atomically published. Thus every ordinary error before publication
/// releases it on unwind instead of making a retry replay an invisible staging
/// directory. Release is ownership-checked, so this never clobbers another
/// run's key. NOTE: `Drop` does not run on a hard process kill — the staging
/// directory is deliberately invisible to normal run readers in that case.
struct ReservationGuard {
    repo: Option<String>,
    branch: Option<String>,
    key: String,
    run_id: String,
    armed: bool,
    preserve_cleanup_obligation: bool,
}

impl ReservationGuard {
    fn disarm(&mut self) {
        self.armed = false;
    }

    fn release(&mut self) -> Result<(), CliError> {
        idempotency::release(
            self.repo.as_deref(),
            self.branch.as_deref(),
            &self.key,
            &self.run_id,
        )?;
        self.disarm();
        Ok(())
    }
}

impl Drop for ReservationGuard {
    fn drop(&mut self) {
        if self.armed && !self.preserve_cleanup_obligation {
            let _ = idempotency::release(
                self.repo.as_deref(),
                self.branch.as_deref(),
                &self.key,
                &self.run_id,
            );
        }
    }
}

/// A flat 1:1 mirror of `run create`'s clap flags (skip-materialize,
/// no-hooks, headless, dry-run), so the pedantic `struct_excessive_bools`
/// lint is allowed here — same allowance as the help-module arg bags.
#[allow(clippy::struct_excessive_bools)]
pub struct Args<'a> {
    pub agent_owner: AgentOwner,
    pub skip_materialize: bool,
    pub kind: Option<Kind>,
    pub title: Option<String>,
    /// Predecessor run selector for a successor worker.
    pub continue_from: Option<String>,
    pub source_repo: Option<String>,
    pub source_branch: Option<String>,
    pub task: Option<String>,
    pub prompt_file: Option<String>,
    pub layout: Option<String>,
    pub worker_launch: Option<crate::config::WorkerLaunch>,
    pub no_hooks: bool,
    /// Place the worker's tmux window in a detached "headless" session.
    pub headless: bool,
    /// Explicit tmux session name; implies headless and overrides the
    /// `--headless` default name.
    pub tmux_session: Option<String>,
    /// Seconds native materializer waits for the agent to become discoverable,
    /// forwarded as `--agent-startup-timeout`. Validated to [1, 600] by
    /// clap; defaults to 90 (see the flag docs in `run/mod.rs`).
    pub agent_startup_timeout: u32,
    pub parent_run_id: Option<String>,
    pub parent_node_id: Option<String>,
    /// Raw legacy `--harness <name>` selector. In profile mode it aliases a
    /// same-named user profile whose candidates all use that harness; with no
    /// configured profiles it preserves the pre-profile harness resolver.
    pub harness: Option<String>,
    /// User-owned executable profile requested by `--profile`.
    pub profile: Option<String>,
    /// Workspace model default supplied explicitly by the creator.
    pub model_fallback: Option<String>,
    pub pi_trust_default: Option<taskfleet_core::schema::PiTrustDefault>,
    /// Mark the run **interactive** (`--interactive`). Sets the run's how-run
    /// [`Lifecycle`] to [`Lifecycle::Interactive`], recorded on `run.created`, so
    /// the supervisor waits for an explicit `run merge` / `run cancel` and never
    /// auto-terminalizes from a dead pid (design.md §6). `false` (the default) is
    /// the autonomous fire-and-forget worker. Orthogonal to `kind` — NOT derived
    /// from it.
    pub interactive: bool,
    /// Completion-notification command (`--notify`). Persisted into the
    /// `run.created` event as `notify_cmd` so the supervisor can run it once
    /// on the terminal transition. `None` for a run created without `--notify`.
    pub notify: Option<String>,
    /// `--resident`: a named resident worker that works in told rounds
    /// (ADR 0003). Requires `name`.
    pub resident: bool,
    /// `--name`: repository-scoped resident name.
    pub name: Option<String>,
    /// `--idle-expiry`: idle expiry after an open round report.
    pub idle_expiry: Option<std::time::Duration>,
    /// `--no-parent`: nobody answers this run's questions or pushes its
    /// landing. Told by the creator; shapes the worker context and `node ask`.
    pub no_parent: bool,
    pub idempotency_key: Option<String>,
    pub expected_launch: Option<String>,
    pub expected_checkout: Option<String>,
    pub recover_reservation: bool,
    pub dry_run: bool,
    pub spec: &'a OutputSpec,
    pub warnings: &'a [String],
}

#[derive(Serialize)]
struct CreatedPayload<'a> {
    attach: super::attach::Attachment,
    run_id: &'a str,
    dir: String,
    supervisor: SupervisorField,
    kind: KindStr,
    lifecycle: LifecycleStr,
    #[serde(skip_serializing_if = "Option::is_none")]
    parent_run_id: Option<&'a str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    parent_node_id: Option<&'a str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    predecessor_run_id: Option<&'a str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    node_id: Option<&'a str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    tmux_window: Option<&'a str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    worktree_path: Option<&'a str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    branch: Option<&'a str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    idempotent_replay: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    dry_run: Option<bool>,
    selection: SelectionView<'a>,
}

#[derive(Serialize)]
#[serde(untagged)]
enum SelectionView<'a> {
    Recorded(&'a taskfleet_core::AgentSelection),
    Legacy(&'static str),
}

#[derive(Serialize)]
#[serde(untagged)]
enum SupervisorField {
    Pid(u32),
    Note(&'static str),
}

#[derive(Serialize, Clone, Copy)]
#[serde(rename_all = "kebab-case")]
enum KindStr {
    Spinoff,
    Research,
    TechnicalDecision,
    FanOut,
    Conversation,
    Unknown,
}
impl From<Kind> for KindStr {
    fn from(k: Kind) -> Self {
        match k {
            Kind::Spinoff => KindStr::Spinoff,
            Kind::Research => KindStr::Research,
            Kind::TechnicalDecision => KindStr::TechnicalDecision,
            Kind::FanOut => KindStr::FanOut,
            Kind::Conversation => KindStr::Conversation,
            Kind::Unknown => KindStr::Unknown,
        }
    }
}

#[derive(Serialize, Clone, Copy)]
#[serde(rename_all = "kebab-case")]
enum LifecycleStr {
    Autonomous,
    Interactive,
}
impl From<Lifecycle> for LifecycleStr {
    fn from(l: Lifecycle) -> Self {
        match l {
            Lifecycle::Autonomous => LifecycleStr::Autonomous,
            Lifecycle::Interactive => LifecycleStr::Interactive,
        }
    }
}

/// Successful spawn details captured for both the node.created event
/// and the emit payload. Kept Option-free so callers handle the
/// "no spawn happened" (dry-run, idempotent replay) case explicitly.
struct SpawnResult {
    branch: String,
    worktree_path: String,
    tmux_window: String,
    agent_pid: i32,
}

pub(super) fn parse_model_pair<'a>(
    raw: &'a str,
    flag: &str,
    error_code: &'static str,
) -> Result<(&'a str, &'a str, &'a str), CliError> {
    if let Some((provider, model)) = raw.split_once('/').filter(|(provider, model)| {
        raw.len() <= 4096
            && !raw.chars().any(|c| c.is_whitespace() || c.is_control())
            && raw.split('/').all(|part| !part.is_empty())
            && !provider.starts_with('-')
            && !model.starts_with('-')
    }) {
        return Ok((raw, provider, model));
    }
    Err(CliError::user(
        error_code,
        format!("{flag} must be in provider/model form (at most 4096 bytes); got {raw:?}"),
    ))
}

pub fn run(mut args: Args<'_>) -> Result<(), CliError> {
    if args.continue_from.is_none() && args.kind == Some(Kind::Conversation) {
        #[cfg(target_os = "linux")]
        return super::structured_owner::conversation::create(&args);
        #[cfg(not(target_os = "linux"))]
        return Err(CliError::user(
            "conversation_unsupported",
            "Pi conversations require Linux",
        ));
    }
    if args.expected_launch.is_some()
        || args.expected_checkout.is_some()
        || args.recover_reservation
    {
        return Err(CliError::user(
            "expected_launch_unsupported",
            "--expected-launch requires a manual Pi conversation",
        ));
    }
    if args.pi_trust_default.is_none() {
        args.pi_trust_default = crate::home::pi_trust_default()?;
    }
    if args.agent_owner == AgentOwner::Caller {
        if args.continue_from.is_some() {
            return Err(CliError::user(
                "invalid_arguments",
                "--continue-from requires a Taskfleet-owned run",
            ));
        }
        return super::caller_create::run(&args);
    }
    let model_fallback = args
        .model_fallback
        .as_deref()
        .map(|raw| parse_model_pair(raw, "--model-fallback", "invalid_model_fallback"))
        .transpose()?;
    let root = crate::home::root_dir()?;
    let continuation = match args.continue_from.as_deref() {
        Some(raw) => Some(resolve_continuation(&root, raw)?),
        None => None,
    };
    let kind = match args.kind {
        Some(kind) => kind,
        None => continuation
            .as_ref()
            .map(|c| c.old_manifest.kind)
            .ok_or_else(|| CliError::user("missing_required_flag", "missing required --kind"))?,
    };
    if kind == Kind::Conversation {
        return Err(CliError::user(
            "invalid_arguments",
            "--continue-from cannot continue a conversation run",
        ));
    }
    let title = match args.title.as_deref() {
        Some(raw) => require_nonempty(raw, "title")?,
        None => continuation
            .as_ref()
            .map(|c| c.old_manifest.title.clone())
            .filter(|t| !t.trim().is_empty())
            .ok_or_else(|| CliError::user("missing_required_flag", "missing required --title"))?,
    };
    if let Some(c) = continuation.as_ref() {
        if let Some(repo) = args.source_repo.as_deref() {
            let same = Path::new(repo)
                .canonicalize()
                .ok()
                .zip(Path::new(&c.source_repo).canonicalize().ok())
                .is_some_and(|(a, b)| a == b)
                || repo == c.source_repo;
            if !same {
                return Err(CliError::user(
                    "invalid_arguments",
                    "--source-repo must name the predecessor's recorded source repository",
                ));
            }
        }
        if args
            .source_branch
            .as_deref()
            .is_some_and(|branch| branch != c.source_branch)
        {
            return Err(CliError::user(
                "invalid_arguments",
                "--source-branch must name the predecessor's recorded source branch",
            ));
        }
        args.source_repo = Some(c.source_repo.clone());
        args.source_branch = Some(c.source_branch.clone());
        if args.profile.is_none() && args.harness.is_none() {
            let selection = c.old_manifest.agent_selection.as_ref();
            match selection {
                Some(sel) if sel.profile != "builtin" && sel.profile != "legacy-unrecorded" => {
                    args.profile = Some(sel.profile.clone());
                }
                _ => {
                    if let Some(harness) = c.old_manifest.harness.clone() {
                        args.harness = Some(harness);
                    }
                }
            }
        }
        args.no_parent |= c.old_manifest.no_parent;
        if args.idempotency_key.is_some() {
            return Err(CliError::user(
                "invalid_arguments",
                "--idempotency-key cannot be combined with --continue-from; the successor key is derived from the predecessor run id",
            ));
        }
        args.idempotency_key = Some(format!("continue-from:{}", c.old_id));
    }
    args.kind = Some(kind);
    args.title = Some(title.clone());
    // Admission precedes all idempotency paths, including replay repair and
    // reclaim. Never wait for this gate while holding a per-run lock.
    let _admission = (!args.dry_run)
        .then(|| super::admission::admit(&root))
        .transpose()?;

    // How-run state is a TOLD fact from the explicit `--interactive` flag, not
    // inferred from `kind` (design.md §2/§6). `--interactive` → interactive; the
    // default falls back to the kind's autonomous seed (`lifecycle_for`), so a
    // plain `run create` is byte-identical to before this flag existed. A
    // successor keeps the predecessor's lifecycle unless `--interactive` is
    // given.
    let lifecycle = if args.interactive {
        Lifecycle::Interactive
    } else if let Some(c) = continuation.as_ref() {
        c.old_manifest.lifecycle
    } else {
        lifecycle_for(kind)
    };

    let resident_policy = resident_policy(&args, kind)?;

    // A predecessor already linked to its successor returns that same run even
    // when its caller used a different idempotency key on the repeat.
    if !args.dry_run {
        if let Some(c) = continuation.as_ref() {
            if let Some(successor) = c.old_manifest.successor_run_id.clone() {
                let logical = crate::home::logical_root()?;
                let succ_paths = super::resolve_exact_across_stores(&logical, &successor)?;
                let manifest =
                    taskfleet_core::RunLock::with_shared_lock(&succ_paths.lock(), || {
                        taskfleet_core::read_manifest_opt(&succ_paths)
                    })
                    .map_err(from_core)?
                    .ok_or_else(|| {
                        CliError::system(
                            "run_not_published",
                            format!("linked successor run {successor} has no manifest"),
                        )
                    })?;
                let parent_run_id = manifest.parent_run_id.as_ref().map(ToString::to_string);
                let parent_node_id = manifest.parent_node_id.as_ref().map(ToString::to_string);
                let predecessor_run_id = manifest
                    .predecessor_run_id
                    .as_ref()
                    .map(ToString::to_string);
                let successor_id = successor.to_string();
                return emit(EmitInput {
                    run_id: &successor_id,
                    dir: succ_paths.root.display().to_string(),
                    kind: manifest.kind,
                    lifecycle: manifest.lifecycle,
                    parent_run_id: parent_run_id.as_deref(),
                    parent_node_id: parent_node_id.as_deref(),
                    predecessor_run_id: predecessor_run_id.as_deref(),
                    node_id: None,
                    spawn: None,
                    supervisor_pid: None,
                    idempotent_replay: Some(true),
                    dry_run: None,
                    selection: manifest.agent_selection.as_ref(),
                    spec: args.spec,
                    warnings: args.warnings,
                });
            }
        }
    }

    // Idempotent replay is a read of an already-published resource, not a new
    // resolution. Short-circuit before loading config or probing PATH so config
    // drift cannot change or prevent the recorded answer.
    if !args.dry_run {
        if let Some(key) = args.idempotency_key.as_deref() {
            if let Some(existing) = idempotency::lookup(
                args.source_repo.as_deref(),
                args.source_branch.as_deref(),
                key,
            )? {
                existing.require_owner(&root, args.parent_run_id.is_none())?;
                if existing.caller_plan.is_some() {
                    return Err(CliError::user(
                        "idempotency_key_conflict",
                        format!(
                            "key belongs to caller-owned run {}; retry with --agent-owner caller",
                            existing.run_id
                        ),
                    ));
                }
                let root = crate::home::root_dir()?;
                if let ExistingReservation::Published(dir) =
                    classify_existing_reservation(&root, &existing, Timestamp::now())?
                {
                    repair_parent_child_publication(&root, &dir)?;
                    let existing_id = parse_run_id(&existing.run_id)?;
                    let paths = run_paths_exact(&root, &existing_id)?;
                    let manifest = taskfleet_core::RunLock::with_shared_lock(&paths.lock(), || {
                        taskfleet_core::read_manifest_opt(&paths)
                    })
                    .map_err(from_core)?
                    .ok_or_else(|| {
                        CliError::system(
                            "run_not_published",
                            format!("published run {} has no manifest", existing.run_id),
                        )
                    })?;
                    if manifest.agent_owner == AgentOwner::Caller {
                        return Err(CliError::user("idempotency_key_conflict", format!("key belongs to caller-owned run {}; retry with --agent-owner caller", existing.run_id)));
                    }
                    #[cfg(target_os = "linux")]
                    if !manifest.transport.is_terminal() {
                        return super::structured_owner::emit_create(
                            &paths,
                            true,
                            None,
                            args.spec,
                            args.warnings,
                        );
                    }
                    if let Some(c) = continuation.as_ref() {
                        if manifest.predecessor_run_id.as_ref() != Some(&c.old_id) {
                            return Err(CliError::user(
                                "idempotency_key_conflict",
                                format!(
                                    "key belongs to run {} which is not a successor of {}",
                                    existing.run_id, c.old_id
                                ),
                            ));
                        }
                        if manifest.node_count == 0 {
                            if let Some(refusal) = &manifest.model_launch.refusal {
                                return Err(super::model_resolver::replay_error(
                                    refusal,
                                    &existing.run_id,
                                ));
                            }
                            return Err(CliError::user(
                                "idempotency_key_conflict",
                                format!(
                                    "key belongs to run {} which has no worker node",
                                    existing.run_id
                                ),
                            ));
                        }
                        repair_successor_link(c, &existing_id)?;
                    }
                    let parent_run_id = manifest.parent_run_id.as_ref().map(ToString::to_string);
                    let parent_node_id = manifest.parent_node_id.as_ref().map(ToString::to_string);
                    let predecessor_run_id = manifest
                        .predecessor_run_id
                        .as_ref()
                        .map(ToString::to_string);
                    return emit(EmitInput {
                        run_id: &existing.run_id,
                        dir: dir.display().to_string(),
                        kind: manifest.kind,
                        lifecycle: manifest.lifecycle,
                        parent_run_id: parent_run_id.as_deref(),
                        parent_node_id: parent_node_id.as_deref(),
                        predecessor_run_id: predecessor_run_id.as_deref(),
                        node_id: None,
                        spawn: None,
                        supervisor_pid: None,
                        idempotent_replay: Some(true),
                        dry_run: None,
                        selection: manifest.agent_selection.as_ref(),
                        spec: args.spec,
                        warnings: args.warnings,
                    });
                }
            }
        }
    }

    // Resolve user-owned profiles and deterministic static fallback before any
    // mutation. With no configured profiles this deliberately returns the old
    // harness-only launcher for backward compatibility.
    let explicit_interaction = if lifecycle == Lifecycle::Interactive {
        Lifecycle::Interactive
    } else {
        Lifecycle::Autonomous
    };
    let resolution = crate::harness::profile::resolve(
        kind,
        explicit_interaction,
        args.profile.as_deref(),
        args.harness.as_deref(),
        args.source_repo.as_deref(),
    )?;
    let structured = !resolution.structured.is_empty();
    if structured && continuation.is_some() {
        return Err(CliError::user(
            "structured_placement_unsupported",
            "continuation supports terminal workers; choose a terminal profile for the successor",
        ));
    }
    if structured
        && (!kind.is_autonomous_single_node_worker()
            || args.tmux_session.is_some()
            || args.layout.is_some()
            || args.worker_launch == Some(crate::config::WorkerLaunch::Workmux)
            || args.pi_trust_default == Some(taskfleet_core::schema::PiTrustDefault::Approve)
            || model_fallback.is_some())
    {
        return Err(CliError::user("structured_placement_unsupported", "structured Pi requires an autonomous single worker, no tmux placement, no blanket trust and its own pinned model"));
    }
    let harness = &resolution.harness;
    // Native launch always has an exact candidate, including the built-in
    // no-profile compatibility path. Record it so retries never re-resolve from
    // current configuration or infer an executable from process names.
    let mut recorded_selection = resolution.selection.clone().unwrap_or_else(|| {
        spawn::builtin_agent_selection(&harness.name, explicit_interaction == Lifecycle::Autonomous)
    });
    if let Some((raw, provider, model)) = model_fallback {
        crate::harness::profile::apply_model_fallback(
            &mut recorded_selection,
            raw,
            provider,
            model,
        );
        // Adding argv must not exceed the durable selection's bounds. Reject
        // before any materialization, including in dry-run.
        recorded_selection.validate().map_err(|reason| {
            CliError::user(
                "invalid_model_fallback",
                format!(
                    "cannot record --model-fallback {raw:?} with the selected command: {reason}"
                ),
            )
        })?;
    }

    // Validate the optional completion hook up front (fail fast, before we
    // touch disk): an all-whitespace `--notify` is a caller mistake. `None`
    // (flag omitted) is the common case and leaves the run hook-less.
    let notify_cmd = match args.notify.as_deref() {
        Some(raw) => Some(require_nonempty(raw, "notify")?),
        None => None,
    };

    // Resolve autonomous session placement from explicit CLI first, then the
    // opt-in user config. Explicit interactive runs keep their current tmux
    // session unless the caller names one; compatibility defaults are unchanged.
    let tmux_config = crate::config::Config::load()?.tmux;
    let direct = !structured
        && args.worker_launch.unwrap_or(tmux_config.worker_launch)
            == crate::config::WorkerLaunch::Direct;
    let direct_launch = direct.then_some(taskfleet_core::schema::DirectLaunch {
        no_hooks: args.no_hooks,
    });
    if direct && args.layout.is_some() {
        return Err(CliError::user(
            "invalid_arguments",
            "--layout requires --worker-launch workmux",
        ));
    }
    let parent_session = if structured {
        None
    } else {
        resolve_parent_session(
            args.headless,
            args.tmux_session.as_deref(),
            lifecycle,
            tmux_config.default_session.as_deref(),
        )?
    };
    let uses_persistent_autonomous_session = !structured
        && lifecycle == Lifecycle::Autonomous
        && (args.tmux_session.is_some() || !args.headless)
        && parent_session.as_deref() == tmux_config.default_session.as_deref();
    let tmux_retention = if uses_persistent_autonomous_session {
        tmux_config.retention_policy()?
    } else {
        None
    };

    let is_child = args.parent_run_id.is_some();
    if args.parent_run_id.is_some() ^ args.parent_node_id.is_some() {
        return Err(CliError::user(
            "invalid_arguments",
            "--parent-run-id and --parent-node-id must be set together",
        ));
    }

    // Read the brief in the caller's namespace before materializing anything.
    // Neither the materializer nor the supervisor should need the original file.
    // Dry-run still requires it: rejecting late would let CI scripts
    // pass invalid configs as long as they always run --dry-run.
    // `--skip-materialize` is the test-only escape hatch that produces
    // only the run skeleton; there's no agent to prompt so neither
    // flag is required.
    // Test-only env override: integration tests use a bare run dir
    // without a real native materializer available. The env var implies
    // `--skip-materialize` and is set by the `bin()` helper in
    // `tests/`. Production callers never set it.
    let skip_materialize =
        args.skip_materialize || std::env::var("TASKFLEET_TEST_SKIP_MATERIALIZE").is_ok();
    let mut parent_addition = None;
    let prompt_source = if skip_materialize {
        None
    } else if continuation.is_some() {
        parent_addition =
            resolve_optional_prompt_source(args.task.as_deref(), args.prompt_file.as_deref())?;
        None
    } else {
        Some(resolve_prompt_source(
            args.task.as_deref(),
            args.prompt_file.as_deref(),
        )?)
    };

    if structured && skip_materialize {
        return Err(CliError::user(
            "structured_placement_unsupported",
            "structured Pi requires direct checkout preparation",
        ));
    }
    if (direct || structured)
        && (prompt_source
            .as_deref()
            .is_some_and(|prompt| prompt.contains('\0'))
            || parent_addition
                .as_deref()
                .is_some_and(|prompt| prompt.contains('\0')))
    {
        return Err(CliError::user(
            "invalid_value",
            "direct launch prompt cannot contain NUL",
        ));
    }

    // Linux foreground placement creates a session on our private server,
    // not in the caller's server. Record it as managed so both cleanup and
    // retries retain the exact placement even if the caller's server exits.
    #[cfg(target_os = "linux")]
    let parent_session =
        if !structured && !skip_materialize && !args.dry_run && parent_session.is_none() {
            Some(spawn::current_tmux_session_name()?)
        } else {
            parent_session
        };

    if is_child && args.dry_run {
        return Err(CliError::user(
            "dry_run_unsupported",
            "child-spawn create cannot be truthfully dry-run; use --idempotency-key for safe retry",
        ));
    }

    // Validate the parent pointers strictly (RunId / NodeId shapes) ONCE, keeping
    // the typed ids so the exact path helper (and the `child.spawned` append)
    // reuse them without a re-parse — a parent pointer is exact-only and must
    // never route through the fuzzy CLI resolver. The `String` forms are derived
    // from the typed ids purely for the event-data payload and downstream
    // `as_deref`.
    let parent_run_id_typed = match args.parent_run_id.as_deref() {
        Some(v) => Some(parse_run_id(v)?),
        None => None,
    };
    let parent_node_id_typed = match args.parent_node_id.as_deref() {
        Some(v) => Some(parse_node_id(v)?),
        None => None,
    };
    let parent_run_id = parent_run_id_typed.as_ref().map(|r| r.as_str().to_string());
    let parent_node_id = parent_node_id_typed
        .as_ref()
        .map(|n| n.as_str().to_string());

    // Resolve before writing the new run. Replay above keeps its original
    // attribution even if the caller has since changed worktrees.
    let mut created_by_run_id = None;
    for store in crate::store::roots(&root) {
        if let Some(id) = super::ownership::creator_in_cwd(store)? {
            if created_by_run_id.replace(id).is_some() {
                return Err(CliError::user(
                    "ambiguous_run_store",
                    "multiple stores claim the creating worktree",
                ));
            }
        }
    }
    let created_by_session = crate::home::creator_session()?;
    if structured && !args.dry_run {
        #[cfg(target_os = "linux")]
        super::structured_owner::preflight_worker(&root)?;
    }

    let run_id = new_run_id();
    // Validate the freshly generated id (infallible in practice) so run_dir
    // gets a typed RunId rather than a raw &str.
    let run_id_typed = parse_run_id(&run_id)?;
    let child_dir = taskfleet_core::run_dir(&root, &run_id_typed);

    if let Some(policy) = resident_policy.as_ref() {
        let repo = match args.source_repo.as_deref() {
            Some(repo) => PathBuf::from(repo),
            None => std::env::current_dir().map_err(|e| {
                CliError::system("io_error", format!("read current directory: {e}"))
            })?,
        };
        for root in crate::store::roots(&root) {
            super::resident::ensure_name_free(
                root,
                &policy.name,
                &repo,
                created_by_session.as_ref(),
            )?;
        }
    }

    if args.dry_run {
        let dry_predecessor = continuation.as_ref().map(|c| c.old_id.to_string());
        return emit(EmitInput {
            run_id: &run_id,
            dir: child_dir.display().to_string(),
            kind,
            lifecycle,
            parent_run_id: None,
            parent_node_id: None,
            predecessor_run_id: dry_predecessor.as_deref(),
            // Dry-run writes nothing to disk, so there is no node to report.
            node_id: None,
            spawn: None,
            supervisor_pid: None,
            idempotent_replay: None,
            dry_run: Some(true),
            selection: Some(&recorded_selection),
            spec: args.spec,
            warnings: args.warnings,
        });
    }

    // Atomically reserve the idempotency key BEFORE materializing the run.
    // The top-of-function `lookup` is only a fast path; THIS reservation is the
    // authoritative check-and-set that closes the duplicate-create race. The
    // key file becomes visible to other callers only here — the old code stored
    // it after full materialization (seconds later, once native materializer had spawned
    // the whole worktree), so two near-simultaneous same-key calls both missed
    // the lookup and both spawned. `reserve` is an atomic filesystem operation:
    // exactly one concurrent caller wins and materializes; the losers observe
    // the reservation and replay the winner's run instead of spawning a
    // duplicate. Skipped on dry-run (handled above — dry-run persists nothing).
    let mut reclaimed_staging_runs = Vec::new();
    let mut materializer_lease = None;
    let mut reservation: Option<ReservationGuard> = if let Some(key) =
        args.idempotency_key.as_deref()
    {
        let lease = idempotency::MaterializerLease::acquire(&root, &run_id)?;
        let creator = idempotency::CreatorLease {
            pid: std::process::id(),
            pid_start_secs: crate::supervise::watchdog::pid_start_time(std::process::id()),
            started_at: Timestamp::now(),
            materializer_lease_path: Some(lease.path().display().to_string()),
        };
        materializer_lease = Some(lease);
        let proposed = idempotency::ReservationRecord::new(&run_id, creator).in_store(&root);
        let mut observed = match idempotency::reserve(
            args.source_repo.as_deref(),
            args.source_branch.as_deref(),
            key,
            &proposed,
        )? {
            idempotency::Reservation::Reserved => None,
            idempotency::Reservation::AlreadyReserved(existing) => Some(existing),
        };
        for _ in 0..8 {
            let Some(existing) = observed.take() else {
                break;
            };
            if existing.schema_version != proposed.schema_version {
                if let Some(lease) = &materializer_lease {
                    lease.close_on_exec()?;
                }
            }
            existing.require_owner(&root, !is_child)?;
            if existing.caller_plan.is_some() {
                return Err(CliError::user(
                    "idempotency_key_conflict",
                    format!(
                        "key belongs to caller-owned run {}; retry with --agent-owner caller",
                        existing.run_id
                    ),
                ));
            }
            match classify_existing_reservation(&root, &existing, Timestamp::now())? {
                ExistingReservation::Published(dir) => {
                    repair_parent_child_publication(&root, &dir)?;
                    let existing_id = parse_run_id(&existing.run_id)?;
                    let existing_paths = run_paths_exact(&root, &existing_id)?;
                    let manifest =
                        taskfleet_core::RunLock::with_shared_lock(&existing_paths.lock(), || {
                            taskfleet_core::read_manifest_opt(&existing_paths)
                        })
                        .map_err(from_core)?
                        .ok_or_else(|| {
                            CliError::system(
                                "run_not_published",
                                format!("published run {} has no manifest", existing.run_id),
                            )
                        })?;
                    if manifest.agent_owner == AgentOwner::Caller {
                        return Err(CliError::user("idempotency_key_conflict", format!("key belongs to caller-owned run {}; retry with --agent-owner caller", existing.run_id)));
                    }
                    #[cfg(target_os = "linux")]
                    if !manifest.transport.is_terminal() {
                        return super::structured_owner::emit_create(
                            &existing_paths,
                            true,
                            None,
                            args.spec,
                            args.warnings,
                        );
                    }
                    if let Some(c) = continuation.as_ref() {
                        if manifest.predecessor_run_id.as_ref() != Some(&c.old_id) {
                            return Err(CliError::user(
                                "idempotency_key_conflict",
                                format!(
                                    "key belongs to run {} which is not a successor of {}",
                                    existing.run_id, c.old_id
                                ),
                            ));
                        }
                        if manifest.node_count == 0 {
                            if let Some(refusal) = &manifest.model_launch.refusal {
                                return Err(super::model_resolver::replay_error(
                                    refusal,
                                    &existing.run_id,
                                ));
                            }
                            return Err(CliError::user(
                                "idempotency_key_conflict",
                                format!(
                                    "key belongs to run {} which has no worker node",
                                    existing.run_id
                                ),
                            ));
                        }
                        repair_successor_link(c, &existing_id)?;
                    }
                    let predecessor_run_id = manifest
                        .predecessor_run_id
                        .as_ref()
                        .map(ToString::to_string);
                    return emit(EmitInput {
                        run_id: &existing.run_id,
                        dir: dir.display().to_string(),
                        kind: manifest.kind,
                        lifecycle: manifest.lifecycle,
                        parent_run_id: parent_run_id.as_deref(),
                        parent_node_id: parent_node_id.as_deref(),
                        predecessor_run_id: predecessor_run_id.as_deref(),
                        node_id: None,
                        spawn: None,
                        supervisor_pid: None,
                        idempotent_replay: Some(true),
                        dry_run: None,
                        selection: manifest.agent_selection.as_ref(),
                        spec: args.spec,
                        warnings: args.warnings,
                    });
                }
                ExistingReservation::CreatorLive => {
                    let wait_ms = std::env::var("TASKFLEET_IDEMPOTENCY_PUBLISH_WAIT_MS")
                        .ok()
                        .and_then(|v| v.trim().parse::<u64>().ok())
                        .unwrap_or(30_000);
                    let deadline =
                        std::time::Instant::now() + std::time::Duration::from_millis(wait_ms);
                    loop {
                        if std::time::Instant::now() >= deadline {
                            return Err(CliError::system(
                                "idempotency_creator_live",
                                format!(
                                    "idempotency key is still being materialized by live creator pid {} for run {} after {wait_ms}ms; retry later",
                                    existing.creator.as_ref().map_or(0, |c| c.pid), existing.run_id
                                ),
                            )
                            .with_invalid_value(existing.run_id));
                        }
                        std::thread::sleep(std::time::Duration::from_millis(10));
                        let Some(current) = idempotency::lookup(
                            args.source_repo.as_deref(),
                            args.source_branch.as_deref(),
                            key,
                        )?
                        else {
                            // The owner failed cleanly and released. Attempt our
                            // proposal again through the authoritative reserve.
                            observed = match idempotency::reserve(
                                args.source_repo.as_deref(),
                                args.source_branch.as_deref(),
                                key,
                                &proposed,
                            )? {
                                idempotency::Reservation::Reserved => None,
                                idempotency::Reservation::AlreadyReserved(value) => Some(value),
                            };
                            break;
                        };
                        if current.schema_version != proposed.schema_version {
                            observed = Some(current);
                            break;
                        }
                        if !matches!(
                            classify_existing_reservation(&root, &current, Timestamp::now())?,
                            ExistingReservation::CreatorLive
                        ) {
                            observed = Some(current);
                            break;
                        }
                    }
                }
                ExistingReservation::Unverifiable => {
                    return Err(CliError::system(
                            "idempotency_creator_unverifiable",
                            format!(
                                "idempotency key points to unpublished run {}, but its creator identity cannot be verified; inspect the reservation and staging run before retrying",
                                existing.run_id
                            ),
                        )
                        .with_invalid_value(existing.run_id));
                }
                ExistingReservation::CreatorDead => {
                    // A direct launcher can outlive its creator. Never replace a
                    // keyed attempt that reached the durable intent, even if an
                    // upgrade has already moved the staging directory aside.
                    for id in std::iter::once(&existing.run_id).chain(&existing.stale_run_ids) {
                        let id = parse_run_id(id)?;
                        let staged =
                            taskfleet_core::run_dir(&taskfleet_core::staging_dir(&root), &id);
                        let abandoned = super::upgrade_survey::abandoned_dir(&root)
                            .join(id.as_str())
                            .join("run");
                        for dir in [staged, abandoned] {
                            require_terminal_reclaim(&dir, &id)?;
                            let intent = super::direct::intent(&dir, 0);
                            if spawn::path_presence(&intent) != Some(false) {
                                return Err(CliError::user("direct_creation_retained", format!("run {id}: unresolved direct launch at {}; inspect the recorded checkout and pane before retrying", intent.display()))
                                    .with_details(json!({"run_id":id,"intent":intent,"retry_safe":false})));
                            }
                        }
                    }
                    let mut replacement = proposed.clone();
                    replacement
                        .stale_run_ids
                        .clone_from(&existing.stale_run_ids);
                    replacement.stale_run_ids.push(existing.run_id.clone());
                    replacement.stale_run_ids.sort();
                    replacement.stale_run_ids.dedup();
                    let existing_id = parse_run_id(&existing.run_id)?;
                    let published_manifest =
                        taskfleet_core::run_dir(&root, &existing_id).join("manifest.json");
                    match idempotency::reclaim(
                        args.source_repo.as_deref(),
                        args.source_branch.as_deref(),
                        key,
                        &existing,
                        &replacement,
                        &published_manifest,
                    )? {
                        idempotency::Reclaim::Reclaimed => {
                            reclaimed_staging_runs = replacement.stale_run_ids;
                            break;
                        }
                        idempotency::Reclaim::Published => observed = Some(existing),
                        idempotency::Reclaim::Changed(current) => observed = Some(current),
                    }
                }
            }
        }
        if observed.is_some() {
            return Err(CliError::system(
                "idempotency_reservation_contended",
                "idempotency reservation changed repeatedly while reclaiming; retry",
            ));
        }
        Some(ReservationGuard {
            repo: args.source_repo.clone(),
            branch: args.source_branch.clone(),
            key: key.to_string(),
            run_id: run_id.clone(),
            armed: true,
            preserve_cleanup_obligation: !reclaimed_staging_runs.is_empty(),
        })
    } else {
        None
    };

    // A run that is already terminal (including a cancelled run) is closed to
    // new runs. Fail before materializing anything; publication checks again
    // under the creator's shared lock so a cancel racing this create either
    // wins before publication (this create is refused) or serializes after it
    // (the published child is visible to the tree cancel).
    ensure_create_links_open(created_by_run_id.as_ref(), parent_run_id_typed.as_ref())?;

    // Keep the inheritable materializer lease alive through native materializer and the
    // publication rename. The binding is intentionally read here so lints and
    // future refactors cannot shorten its lifetime before publication.
    let _materializer_lease = materializer_lease.as_ref();
    ensure_root(&root).map_err(from_core)?;
    // A run becomes externally visible only when its fully materialized state
    // is renamed from this sibling root into `<root>/runs`. In particular, a
    // A harness/client timeout while native materialization is waiting for a
    // loaded headless tmux session leaves no manifest that `run list`/`run wait` could mistake
    // for an accepted run.
    let staging_root = taskfleet_core::staging_dir(&root);
    ensure_root(&staging_root).map_err(from_core)?;
    for stale_run_id in &reclaimed_staging_runs {
        let stale_id = parse_run_id(stale_run_id)?;
        let stale_dir = taskfleet_core::run_dir(&staging_root, &stale_id);
        rollback_reclaimed_materialization(&stale_dir, &stale_id);
        match std::fs::remove_dir_all(&stale_dir) {
            Ok(()) => {}
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => {
                // Keep the replacement reservation durable: its stale_run_ids
                // obligation lets the next retry resume cleanup. Releasing it
                // here would lose the only pointer to the inherited staging dir.
                if let Some(g) = reservation.as_mut() {
                    g.disarm();
                }
                return Err(CliError::system(
                    "stale_staging_cleanup_failed",
                    format!("remove reclaimed staging run {}: {e}", stale_dir.display()),
                ));
            }
        }
    }
    if !reclaimed_staging_runs.is_empty() {
        let key = args
            .idempotency_key
            .as_deref()
            .expect("reclaimed staging requires an idempotency key");
        idempotency::finish_stale_cleanup(
            args.source_repo.as_deref(),
            args.source_branch.as_deref(),
            key,
            &run_id,
        )?;
        if let Some(g) = reservation.as_mut() {
            g.preserve_cleanup_obligation = false;
        }
    }

    if is_child {
        // Validate the parent exists up front (fail fast before we create the
        // child run dir or shell out to native materializer). The `child.spawned` event
        // itself is emitted only AFTER native materializer succeeds — see below — so a
        // native materializer failure never pollutes the parent's DAG bookkeeping.
        let parent_run_id = parent_run_id.as_deref().unwrap();
        // `is_child` ⇒ the parent pointer was validated to a typed `RunId` above;
        // reuse it for the exact path — a parent pointer must never fuzzy-resolve.
        let parent_paths = run_paths_exact(&root, parent_run_id_typed.as_ref().expect("is_child"))?;
        if !parent_paths.manifest().exists() {
            return Err(CliError::user(
                "parent_not_found",
                format!("parent run {parent_run_id} does not exist"),
            )
            .with_invalid_value(parent_run_id));
        }
    }

    // Materialize in an invisible sibling root. Only after `node.created` is
    // durable do we rename this directory into the public `<root>/runs` tree.
    // `rename` is atomic because both roots live under the same state root.
    let resolver = if skip_materialize {
        None
    } else {
        super::model_resolver::for_create(&root, parent_run_id_typed.as_ref())?
    };
    if structured && resolver.is_some() {
        return Err(CliError::user(
            "structured_model_resolver_unsupported",
            "structured Pi uses the pinned native profile model, not an external resolver",
        ));
    }
    let staging_dir = taskfleet_core::run_dir(&staging_root, &run_id_typed);
    std::fs::create_dir_all(&staging_dir).map_err(|e| {
        CliError::system(
            "io_error",
            format!("mkdir {}: {}", staging_dir.display(), e),
        )
    })?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        std::fs::set_permissions(&staging_dir, std::fs::Permissions::from_mode(0o700)).map_err(
            |e| CliError::system("io_error", format!("chmod {}: {e}", staging_dir.display())),
        )?;
    }
    let paths = taskfleet_core::RunPaths::from_validated(&staging_dir, run_id_typed.clone())
        .map_err(from_core)?;

    // Materialize the prompt file under <run-dir>/prompt.md unless the
    // caller supplied one outside the run dir (in which case we use the
    // file as-is so they keep ownership over it). When
    // `--skip-materialize` is set there's no spawn, no prompt.
    // Add the exact run context and issue-filing boundary to every worker.
    // Harnesses that need translation (currently pi research) receive that note
    // in the same generated preamble.
    let branch_name = derive_branch_name(kind, &run_id_typed, &title);
    let mut private_prompt = None;
    let prompt_path = if skip_materialize {
        None
    } else {
        let src = match continuation.as_ref() {
            Some(c) => {
                compose_successor_brief(c, &run_id, &branch_name, parent_addition.as_deref())
            }
            None => prompt_source.expect("non-skip path resolves prompt source"),
        };
        if (direct || structured) && src.contains('\0') {
            return Err(CliError::user(
                "invalid_value",
                "direct launch prompt cannot contain NUL",
            ));
        }
        let decider = if args.no_parent {
            crate::harness::prompt::Decider::Nobody
        } else {
            crate::harness::prompt::Decider::Parent
        };
        let mut preamble =
            crate::harness::prompt::worker_prompt_preamble(&harness.name, kind, &run_id, decider);
        if let Some(policy) = resident_policy.as_ref() {
            preamble =
                crate::harness::prompt::with_resident_round_note(&preamble, &policy.name, &run_id);
        }
        if structured {
            let prompt = format!("{preamble}\n\n{src}");
            #[cfg(target_os = "linux")]
            if prompt.len() > taskfleet_core::structured::delivery::MAX_BODY {
                return Err(CliError::user(
                    "structured_input_too_large",
                    "worker brief and generated preamble exceed the structured input limit",
                ));
            }
            private_prompt = Some(prompt);
            None
        } else {
            let original_brief = continuation
                .as_ref()
                .map_or(src.as_str(), |c| c.original_brief.as_str());
            let mut parent_notes = continuation
                .as_ref()
                .and_then(|c| c.parent_notes.clone())
                .unwrap_or_default();
            if let Some(note) = parent_addition.as_deref().map(str::trim) {
                if !parent_notes.is_empty() {
                    parent_notes.push_str("\n\n");
                }
                parent_notes.push_str(note);
            }
            if !parent_notes.trim().is_empty() {
                spawn::write_run_file(&staging_dir, "parent-notes.md", &parent_notes)?;
            }
            Some(write_worker_prompt(
                &staging_dir,
                &src,
                original_brief,
                &preamble,
            )?)
        }
    };

    // Write run.created BEFORE shelling out so a native materializer crash leaves
    // a recoverable run on disk that `run show`/`run cancel` can see. For a
    // child spawn this run dir is instead removed wholesale on native materializer
    // failure (see the spawn-failure arms below) — nothing references it yet
    // because `child.spawned` is emitted only after success.
    let mut data = serde_json::Map::new();
    data.insert("kind".into(), Value::String(kind_kebab(kind).into()));
    data.insert(
        "lifecycle".into(),
        Value::String(lifecycle_kebab(lifecycle).into()),
    );
    data.insert("title".into(), Value::String(title.clone()));
    let mut materialization_repo = args.source_repo.clone().or_else(|| {
        (!skip_materialize)
            .then(std::env::current_dir)
            .transpose()
            .ok()
            .flatten()
            .and_then(|path| path.canonicalize().ok().or(Some(path)))
            .and_then(|path| path.to_str().map(str::to_owned))
    });
    if direct || structured {
        if let Some(repo) = materialization_repo.as_mut() {
            let canonical = Path::new(&repo).canonicalize().map_err(|e| {
                CliError::user("invalid_source_repo", format!("resolve {repo}: {e}"))
            })?;
            *repo = canonical.into_os_string().into_string().map_err(|_| {
                CliError::user("invalid_source_repo", "source repository path is not UTF-8")
            })?;
        }
    }
    if let Some(mode) = direct_launch {
        data.insert("direct_launch".into(), json!(mode));
    }
    if structured {
        data.insert("transport".into(), json!("structured"));
    }
    if let Some(v) = materialization_repo.as_deref() {
        data.insert("source_repo".into(), Value::String(v.into()));
    }
    if let Some(v) = args.source_branch.as_deref() {
        data.insert("source_branch".into(), Value::String(v.into()));
    }
    // Record the headless session Taskfleet is about to create via
    // the native materializer's `--parent-session` so the supervisor can tear it down once
    // its last managed window is gone. On non-Linux a foreground spawn stays
    // in the user's own session and is never a teardown target
    // (issue `headless-tmux-session-not-torn-down`).
    if let Some(v) = parent_session.as_deref() {
        data.insert("managed_tmux_session".into(), Value::String(v.into()));
    }
    if let Some(policy) = tmux_retention.as_ref() {
        data.insert(
            "tmux_retention".into(),
            serde_json::to_value(policy).expect("tmux retention policy serializes"),
        );
    }
    // Persist the terminal-completion hook so the supervisor can run it once
    // when this run settles (issue `no-completion-notification-to-parent`).
    // Trimmed and empty-rejected up front — an all-whitespace `--notify` is a
    // caller mistake, not a silent no-op hook.
    if let Some(cmd) = notify_cmd.as_deref() {
        data.insert("notify_cmd".into(), Value::String(cmd.into()));
    }
    if let Some(policy) = resident_policy.as_ref() {
        data.insert(
            "resident".into(),
            serde_json::to_value(policy).expect("resident policy serializes"),
        );
    }
    // Record the resolved harness (folded into `manifest.harness` by the reducer)
    // and, for provenance, which precedence layer chose it. `harness_source` is
    // event-log-only — it explains *why* this run got this harness without
    // bloating the manifest projection.
    data.insert("harness".into(), Value::String(harness.name.clone()));
    data.insert(
        "harness_source".into(),
        Value::String(harness.source.as_str().into()),
    );
    data.insert("agent_selection".into(), json!(recorded_selection));
    if let Some(resolver) = &resolver {
        data.insert("model_resolver".into(), json!(resolver));
    }
    let pi_trust_agent_dir = args.pi_trust_default.and_then(|_| {
        crate::harness::pi_trust::configured_agent_dir()?
            .to_str()
            .map(str::to_owned)
    });
    if let Some(value) = args.pi_trust_default {
        data.insert("pi_trust_default".into(), json!(value));
        data.insert("pi_trust_agent_dir".into(), json!(pi_trust_agent_dir));
    }
    if !structured {
        if let Some(v) = args.task.as_deref() {
            data.insert("task".into(), Value::String(v.into()));
        }
    }
    if let Some(creator) = created_by_run_id.as_ref() {
        data.insert(
            "created_by_run_id".into(),
            Value::String(creator.to_string()),
        );
    }
    if let Some(session) = created_by_session {
        data.insert(
            "created_by_session".into(),
            serde_json::to_value(session).expect("creator session serializes"),
        );
    }
    if args.no_parent {
        data.insert("no_parent".into(), Value::Bool(true));
    }
    if let Some(c) = continuation.as_ref() {
        data.insert(
            "predecessor_run_id".into(),
            Value::String(c.old_id.to_string()),
        );
    }
    if is_child {
        data.insert(
            "parent_run_id".into(),
            Value::String(parent_run_id.clone().unwrap()),
        );
        data.insert(
            "parent_node_id".into(),
            Value::String(parent_node_id.clone().unwrap()),
        );
    }
    // As with `child.spawned` above, `run create` dedups via the CLI-level
    // idempotency reservation (`reserve`, above), not the folded event-log
    // scan — so the append carries no idempotency key.
    taskfleet_core::append_and_apply_event(&paths, "run.created", None, None, Value::Object(data))
        .map_err(from_core)?;

    // The 0.2 cut removed the `orchestrate` DAG-driver kind — the only kind that
    // synthesized its own `n-0001` driver node here. Every surviving kind's node
    // is materialized by native materialization (a `fan-out` driver's included), so the
    // envelope carries no synthesized node id (`None`) on this path.

    // Emit `child.spawned` on the parent's log. This is what makes the parent
    // supervisor discover and adopt the child (§7.2). It is emitted only once
    // the child is known-live: for a materialized child that means AFTER
    // native materializer returns success (see the call site below the spawn); for a
    // `--skip-materialize` skeleton child there is no native materializer that can fail,
    // so the child is live the moment its run dir exists. Either way a failed
    // spawn emits no `child.spawned` and leaves no phantom child on the parent.
    let emit_child_spawned = || -> Result<(), CliError> {
        if !is_child {
            return Ok(());
        }
        let parent_paths = run_paths_exact(&root, parent_run_id_typed.as_ref().expect("is_child"))?;
        let child_data = json!({
            "child_run_id": run_id,
            "child_node_id": "n-0001",
            "child_kind": kind_kebab(kind),
            "child_title": title,
        });
        // The key is child-identity-specific, not the caller's create key. A
        // retry after child publication can therefore repair this exact parent
        // edge without deduping a distinct child or appending it twice.
        let edge_key = format!("child-spawned:{run_id}");
        append_child_spawned_if_missing(
            &parent_paths,
            parent_node_id_typed.as_ref().expect("is_child"),
            &run_id,
            &edge_key,
            child_data,
        )?;
        Ok(())
    };

    // `--skip-materialize` short-circuit: skeleton-only run, used by
    // tests that need a run dir without booting a real worktree/agent.
    if skip_materialize {
        if let Err(error) = publish_staging_run_if_open(
            &staging_dir,
            &child_dir,
            created_by_run_id.as_ref(),
            parent_run_id_typed.as_ref(),
        ) {
            if published_and_cancelled(&error) {
                if let Some(guard) = reservation.as_mut() {
                    guard.disarm();
                }
                return Err(error);
            }
            let _ = std::fs::remove_dir_all(&staging_dir);
            return Err(error);
        }
        // Publication is the idempotency commit point even for a skeleton; do
        // not release the key if the following parent append has an I/O error.
        if let Some(g) = reservation.as_mut() {
            g.disarm();
        }
        if let Some(c) = continuation.as_ref() {
            append_successor_link_if_missing(&c.old_paths, &run_id_typed)?;
        }
        // Deterministic integration-test seam for the cross-log crash window.
        // It is reachable only through the test-only skeleton path, never for a
        // production materialization.
        if cfg!(debug_assertions)
            && std::env::var("TASKFLEET_TEST_SKIP_MATERIALIZE").is_ok_and(|v| v == "1")
            && std::env::var("TASKFLEET_TEST_FAIL_AFTER_PUBLISH").is_ok_and(|v| v == "1")
        {
            return Err(CliError::system(
                "test_fail_after_publish",
                "injected failure after child publication",
            ));
        }
        // The skeleton child is live as soon as its run dir is published — emit
        // `child.spawned` here. The idempotency key was already reserved before
        // materialization (see `reserve` above), same as the materialized path.
        emit_child_spawned()?;
        // A `--skip-materialize` / `TASKFLEET_TEST_SKIP_MATERIALIZE` run is a pure
        // skeleton with NO supervisor (the only kind that needed a supervisor on
        // this path was the removed `orchestrate` driver).
        let predecessor = continuation.as_ref().map(|c| c.old_id.to_string());
        return emit(EmitInput {
            run_id: &run_id,
            dir: child_dir.display().to_string(),
            kind,
            lifecycle,
            parent_run_id: parent_run_id.as_deref(),
            parent_node_id: parent_node_id.as_deref(),
            predecessor_run_id: predecessor.as_deref(),
            node_id: None,
            spawn: None,
            supervisor_pid: None,
            idempotent_replay: None,
            dry_run: None,
            selection: Some(&recorded_selection),
            spec: args.spec,
            warnings: args.warnings,
        });
    }

    if let Some(prompt) = private_prompt {
        #[cfg(not(target_os = "linux"))]
        unreachable!(
            "non-Linux profile selection rejects structured transport: {} bytes",
            prompt.len()
        );
        #[cfg(target_os = "linux")]
        {
            let repo = materialization_repo
                .as_deref()
                .map(Path::new)
                .ok_or_else(|| {
                    CliError::user(
                        "invalid_source_repo",
                        "structured Pi requires a canonical source repo",
                    )
                })?;
            let branch = branch_name.clone();
            let candidate = resolution
                .structured
                .into_iter()
                .find(|c| c.candidate_index == recorded_selection.selected.candidate_index)
                .expect("selected structured candidate was qualified");
            if let Some(reservation) = reservation.as_mut() {
                // From here a failed preparation can have run a Git hook.
                reservation.disarm();
            }
            super::structured_owner::prepare_worker(
                &paths,
                repo,
                args.source_branch.as_deref(),
                &branch,
                candidate,
                args.no_hooks,
                prompt.as_bytes(),
            )
            .map_err(|error| {
                error.with_details(
                    json!({"run_id":run_id,"staging_dir":staging_dir,"retry_safe":false}),
                )
            })?;
            publish_staging_run_if_open(
                &staging_dir,
                &child_dir,
                created_by_run_id.as_ref(),
                parent_run_id_typed.as_ref(),
            )
            .map_err(|error| {
                if published_and_cancelled(&error) {
                    return error;
                }
                error.with_details(json!({
                    "run_id": run_id,
                    "staging_dir": staging_dir,
                    "published_run": false,
                    "retry_safe": false,
                    "prepared_checkout": "preserved",
                }))
            })?;
            emit_child_spawned()?;
            let paths = taskfleet_core::RunPaths::from_validated(&child_dir, run_id_typed)
                .map_err(from_core)?;
            let supervisor_pid = match supervisor_spawn::spawn_for_run(&paths, &run_id) {
                Ok(supervisor_spawn::SupervisorSpawn::Confirmed { pid }) => Some(pid),
                _ => None,
            };
            return super::structured_owner::emit_create(
                &paths,
                false,
                supervisor_pid,
                args.spec,
                args.warnings,
            );
        }
    }
    let prompt_path = prompt_path.expect("non-skip path resolves prompt source");
    let build_launcher = |selection: &taskfleet_core::AgentSelection, route, launch_generation| {
        spawn::write_agent_launcher_with(
            &staging_dir,
            &root,
            selection,
            &run_id,
            "n-0001",
            0,
            &spawn::LaunchOptions {
                resume: None,
                round_marker: (resident_policy.is_some() && selection.selected.harness == "pi")
                    .then(|| super::resident::round_marker_path(&root, &run_id, 0)),
                trust_source: materialization_repo.as_deref().map(PathBuf::from),
                pi_trust_default: args.pi_trust_default,
                pi_trust_agent_dir: pi_trust_agent_dir.clone(),
                model_resolver: resolver.clone(),
                route,
                launch_generation,
            },
        )
    };
    // Shell out to native materializer. A failure remains private and is removed: no
    // public manifest exists until a live worker node is durable. This holds for
    // top-level and child runs alike, so neither can strand a visible 0-node
    // `pending` run. The cleanup is helper-wrapped so both failure arms (the
    // native materializer non-zero exit and the PID-liveness re-check) share it.
    let spawn_req = spawn::SpawnRequest {
        kind: kind_kebab(kind),
        branch: &branch_name,
        prompt_file: &prompt_path,
        layout: args.layout.as_deref(),
        no_hooks: args.no_hooks,
        keep_tmux_on_error: false,
        parent_session: parent_session.as_deref(),
        agent_startup_timeout: args.agent_startup_timeout,
        // Fork the worktree's branch from the named source branch (e.g. an
        // orchestrate integration branch) rather than workmux's default base.
        // `None` for runs without --source-branch keeps the prior behaviour.
        source_branch: args.source_branch.as_deref(),
        // A successor forks from the predecessor's last commit while keeping
        // the predecessor's source branch as the recorded merge target.
        base_ref: continuation.as_ref().map(|c| c.base_commit.as_str()),
        // Pin the exact repository recorded in run.created so hard-kill
        // reconciliation and retries act on the same checkout.
        cwd: materialization_repo.as_deref().map(Path::new),
        require_server_identity: tmux_retention.is_some(),
        direct_attempt: direct.then_some(0),
        lost_launch_retry: spawn::LostLaunchRetry::Once,
    };
    // On any spawn failure for a child, drop the orphan run dir before
    // returning the error. Best-effort: a leftover dir is far less harmful
    // than a panic mid-error-handling, so a remove failure is swallowed.
    let materialized = spawn::materialize_native(
        &spawn_req,
        &staging_dir,
        resolver.as_deref(),
        &mut recorded_selection,
        build_launcher,
    );
    let cleanup_staging = |reservation: Option<&mut ReservationGuard>| {
        if direct && spawn::path_presence(&super::direct::intent(&staging_dir, 0)) != Some(false) {
            if let Some(guard) = reservation {
                guard.preserve_cleanup_obligation = true;
            }
            return;
        }
        let _ = std::fs::remove_dir_all(&staging_dir);
        // The reservation remains armed until publication, so an ordinary spawn
        // failure releases it on unwind and a keyed retry starts cleanly. A hard
        // client kill can leave staging state, but never a public run manifest.
    };
    let (mut outcome, agent_launcher, resolved_model) = match materialized {
        Ok(o) => o,
        Err(spawn::LaunchFailure::Model(rejected)) => {
            let launch = if parent_run_id_typed.is_some() {
                ModelRefusalLaunch::Child
            } else {
                ModelRefusalLaunch::Create {
                    round: resident_policy.as_ref().map(|_| 1),
                }
            };
            rejected.record(&paths, None, launch)?;
            if let Some(guard) = reservation.as_mut() {
                if continuation.is_some()
                    || matches!(rejected, super::model_resolver::Rejected::Unavailable(_))
                {
                    // A transient failure is not the answer to this key, and a
                    // continuation's derived key must stay retryable with
                    // another profile. Release before publication so a hard kill
                    // between the two cannot strand the reservation.
                    guard.release()?;
                }
            }
            if let Err(error) = publish_staging_run_if_open(
                &staging_dir,
                &child_dir,
                created_by_run_id.as_ref(),
                parent_run_id_typed.as_ref(),
            ) {
                if published_and_cancelled(&error) {
                    if let Some(guard) = reservation.as_mut() {
                        guard.disarm();
                    }
                    return Err(error);
                }
                cleanup_staging(reservation.as_mut());
                return Err(error);
            }
            if let Some(guard) = reservation.as_mut() {
                guard.disarm();
            }
            // No child edge: no worker started. The failed attempt stays
            // readable by id; only an explicit refusal is bound to the key.
            let mut error = rejected.into_error(&run_id);
            if direct {
                error = error.with_details(json!({"run_id": run_id, "intent": super::direct::intent(&child_dir, 0), "delivery": "unsent"}));
            }
            return Err(error);
        }
        Err(spawn::LaunchFailure::Launch(error)) => {
            cleanup_staging(reservation.as_mut());
            return Err(if !direct && error.code == "worker_handshake_timeout" {
                describe_create_timeout(error, &run_id, &staging_dir, reservation.as_mut())
            } else {
                error
            });
        }
    };
    let abort_unpublished = |mut outcome: spawn::SpawnOutcome, error, reservation| {
        if let Some(direct) = outcome.direct.as_mut() {
            cleanup_staging(reservation);
            return direct.failure(error);
        }
        drop(outcome);
        agent_launcher.cleanup_private_session();
        cleanup_staging(reservation);
        error
    };
    // Capture the branch's fork point — the tip the worktree was just created
    // from — as an immutable reference for the supervisor's later merge
    // reconciliation. Right after native materialization creates the worktree, the new
    // branch's HEAD *is* the fork base; recording it lets the supervisor
    // distinguish "did work that merged into source" from "never diverged"
    // (issues `false-failed-after-merge` /
    // `supervisor-stuck-pending-after-self-merge`). Best-effort: a git failure
    // leaves `base_sha` null and the reconcile fallback simply does not fire.
    let provenance = outcome
        .direct
        .as_ref()
        .map(super::direct::DirectOutcome::provenance);
    let base_sha = if let Some((_, base)) = provenance {
        Some(base.to_owned())
    } else {
        capture_base_sha(&outcome.worktree_path)
    };
    // An explicit source is authoritative. Otherwise read the branch-creation
    // provenance from the materialized worker branch itself. Unlike ambient
    // cwd, that reflog is anchored to the repo and base workmux actually used.
    let materialized_source_branch = provenance
        .map(|(source, _)| source.to_owned())
        .or_else(|| args.source_branch.clone())
        .or_else(|| capture_materialized_source_branch(&outcome.worktree_path, &outcome.branch));

    // Re-verify the exact handshaken identity at the last boundary before the
    // durable node append. A replacement process must never become a new
    // baseline merely because the original PID was reused.
    if let Err(e) = spawn::verify_agent_pid(
        outcome.agent_pid_hint,
        outcome.agent_start_time,
        &outcome.agent_start_identity,
    ) {
        return Err(abort_unpublished(outcome, e, reservation.as_mut()));
    }

    // Emit node.created with the discovered metadata. The reducer creates
    // nodes/n-0001.json and fills a previously-unknown manifest source branch
    // in the same locked append/apply transaction.
    let mut node_data = json!({
        "kind": kind_kebab(kind),
        "branch": outcome.branch,
        "source_branch": materialized_source_branch,
        "base_sha": base_sha,
        "worktree_path": outcome.worktree_path,
        "tmux_window": outcome.tmux_window,
        // Qualified tmux identity (null on a native materializer that predates the
        // fields); the reducer folds these into Node.tmux_identity.
        "tmux_socket": outcome.tmux_socket,
        "tmux_session": outcome.tmux_session,
        "tmux_window_id": outcome.tmux_window_id,
        "tmux_pane_id": outcome.tmux_pane_id,
        "tmux_server_pid": outcome.tmux_server_pid,
        "tmux_server_pid_start_secs": outcome.tmux_server_pid_start_secs,
        "tmux_server_pid_start_identity": outcome.tmux_server_pid_start_identity,
        "tmux_server_marker": outcome.tmux_server_marker,
        // Exact native Pi session identity was assigned and its header durably
        // created by the pre-exec handshake before the candidate started.
        "pi_session_id": outcome.pi_session_id,
        "pi_session_path": outcome.pi_session_path,
        "pi_session_cwd": outcome.pi_session_cwd,
        // The launcher-assigned Claude session, so a resident round can resume it.
        "claude_session_id": agent_launcher.claude_session_id(),
        "pi_trust": agent_launcher.pi_trust(),
        "attempt": 0,
        "agent_pid": outcome.agent_pid_hint,
        "agent_pid_start_time": jiff::Timestamp::new(
            i64::try_from(outcome.agent_start_time).unwrap_or(i64::MAX),
             0,
        )
        .ok(),
        "agent_pid_start_identity": outcome.agent_start_identity,
        "task": args.task,
        "parent_node_id": parent_node_id,
    });
    super::model_resolver::add_selection(
        &mut node_data,
        resolved_model.as_deref(),
        &recorded_selection,
    );
    if let Err(error) = taskfleet_core::append_and_apply_event(
        &paths,
        "node.created",
        Some(&parse_node_id("n-0001").expect("n-0001 is a valid node id")),
        None,
        node_data,
    ) {
        return Err(abort_unpublished(
            outcome,
            from_core(error),
            reservation.as_mut(),
        ));
    }

    // `node.created` is now durable in the staging directory. Publish it as a
    // single rename before telling a parent about it or launching a supervisor:
    // every successful `run create` therefore names an already-existing node.
    if direct {
        super::direct::crash_at("node-recorded");
    }
    if let Err(error) = publish_staging_run_if_open(
        &staging_dir,
        &child_dir,
        created_by_run_id.as_ref(),
        parent_run_id_typed.as_ref(),
    ) {
        if let Ok(pid) = u32::try_from(outcome.agent_pid_hint) {
            let _ = super::worker::stop_identified_worker(pid, &outcome.agent_start_identity);
        }
        if published_and_cancelled(&error) {
            // The child was published and immediately cancelled by the
            // secondary relation closing; keep its preserved work rather than
            // rolling back a public cancelled run.
            outcome.commit();
            agent_launcher.cleanup_private_session();
            if let Some(guard) = reservation.as_mut() {
                guard.disarm();
            }
            return Err(error);
        }
        return Err(abort_unpublished(outcome, error, reservation.as_mut()));
    }
    outcome.commit();
    if direct {
        super::direct::crash_at("published");
    }
    // Publication is the idempotency commit point. It precedes every fallible
    // operation: otherwise an error after the rename could release the key and
    // let a retry create a duplicate public child.
    if let Some(g) = reservation.as_mut() {
        g.disarm();
    }
    let paths = run_paths_exact(&root, &run_id_typed)?;

    // Emit-after-publication: only now that native materializer returned a live, verified
    // child does the parent learn about it. This preserves transactional parent
    // bookkeeping: a failed spawn emits no parent event and no public child.
    if let Some(c) = continuation.as_ref() {
        append_successor_link_if_missing(&c.old_paths, &run_id_typed)?;
    }
    emit_child_spawned()?;

    // For top-level runs, spawn the supervisor and wait for its PID
    // file. Child-spawn delegates supervisor creation to the parent
    // supervisor (design.md §7.2 step 6).
    let supervisor_pid = if is_child {
        None
    } else {
        Some(spawn_supervisor_or_fail(&paths, &run_id, &outcome)?)
    };

    let spawn_result = SpawnResult {
        branch: outcome.branch,
        worktree_path: outcome.worktree_path,
        tmux_window: outcome.tmux_window,
        agent_pid: outcome.agent_pid_hint as i32,
    };
    let _ = spawn_result.agent_pid; // recorded on the node via reducer; unused in payload

    let predecessor = continuation.as_ref().map(|c| c.old_id.to_string());
    emit(EmitInput {
        run_id: &run_id,
        dir: child_dir.display().to_string(),
        kind,
        lifecycle,
        parent_run_id: parent_run_id.as_deref(),
        parent_node_id: parent_node_id.as_deref(),
        predecessor_run_id: predecessor.as_deref(),
        node_id: Some("n-0001"),
        spawn: Some(&spawn_result),
        supervisor_pid,
        idempotent_replay: None,
        dry_run: None,
        selection: Some(&recorded_selection),
        spec: args.spec,
        warnings: args.warnings,
    })
}

const CREATOR_WITHOUT_IDENTITY_STALE_AFTER_MINS: i64 = 30;

#[derive(Debug, PartialEq, Eq)]
enum ExistingReservation {
    Published(PathBuf),
    CreatorLive,
    CreatorDead,
    Unverifiable,
}

/// Classify an existing reservation without guessing. Publication wins even if
/// the creator died immediately afterward. An unpublished creator with an
/// authoritative start-time identity is reclaimable only when that identity is
/// no longer live. A legacy/no-identity record fails closed after its bounded
/// trust window instead of treating a recycled PID as either live or dead.
fn classify_existing_reservation(
    root: &std::path::Path,
    record: &idempotency::ReservationRecord,
    now: jiff::Timestamp,
) -> Result<ExistingReservation, CliError> {
    classify_existing_reservation_with(root, record, now, |pid, start| {
        crate::supervise::pid_file::pid_live_with_identity(
            pid,
            &crate::supervise::watchdog::RecordedStart::new(start, None),
        )
    })
}

fn classify_existing_reservation_with(
    root: &std::path::Path,
    record: &idempotency::ReservationRecord,
    now: jiff::Timestamp,
    owner_live: impl FnOnce(u32, Option<u64>) -> bool,
) -> Result<ExistingReservation, CliError> {
    let run_id = parse_run_id(&record.run_id)?;
    let dir = taskfleet_core::run_dir(root, &run_id);
    match dir.join("manifest.json").try_exists() {
        Ok(true) => return Ok(ExistingReservation::Published(dir)),
        Ok(false) => {}
        Err(e) => {
            return Err(CliError::system(
                "io_error",
                format!("check {}/manifest.json: {e}", dir.display()),
            ))
        }
    }
    let Some(creator) = record.creator.as_ref() else {
        return Ok(ExistingReservation::Unverifiable);
    };
    if let Some(path) = creator.materializer_lease_path.as_deref() {
        return Ok(match idempotency::materializer_liveness(path) {
            idempotency::LeaseLiveness::Live => ExistingReservation::CreatorLive,
            idempotency::LeaseLiveness::Dead => ExistingReservation::CreatorDead,
            idempotency::LeaseLiveness::Unverifiable => ExistingReservation::Unverifiable,
        });
    }
    let live = owner_live(creator.pid, creator.pid_start_secs);
    match (live, creator.pid_start_secs) {
        (false, _) => Ok(ExistingReservation::CreatorDead),
        (true, Some(_)) => Ok(ExistingReservation::CreatorLive),
        (true, None)
            if now.duration_since(creator.started_at)
                < SignedDuration::from_mins(CREATOR_WITHOUT_IDENTITY_STALE_AFTER_MINS) =>
        {
            Ok(ExistingReservation::CreatorLive)
        }
        (true, None) => Ok(ExistingReservation::Unverifiable),
    }
}

/// Repair the child-publication/parent-edge crash window. The child's durable
/// manifest is the transaction record: once published, every keyed replay
/// appends the exact `child.spawned` edge idempotently to the recorded parent's
/// log before returning success.
fn repair_parent_child_publication(
    root: &std::path::Path,
    child_dir: &std::path::Path,
) -> Result<(), CliError> {
    let child_id = child_dir
        .file_name()
        .and_then(|v| v.to_str())
        .ok_or_else(|| CliError::system("invalid_run_id", "published child path has no run id"))?;
    let child_id_typed = parse_run_id(child_id)?;
    let child_paths = run_paths_exact(root, &child_id_typed)?;
    let manifest = taskfleet_core::RunLock::with_shared_lock(&child_paths.lock(), || {
        taskfleet_core::read_manifest_opt(&child_paths)
    })
    .map_err(from_core)?
    .ok_or_else(|| {
        CliError::system(
            "run_not_published",
            format!("published run {child_id} has no durable manifest"),
        )
    })?;
    if manifest.node_count == 0 {
        if let Some(refusal) = &manifest.model_launch.refusal {
            return Err(super::model_resolver::replay_error(refusal, child_id));
        }
    }
    let (Some(parent_run_id), Some(parent_node_id)) = (
        manifest.parent_run_id.as_ref(),
        manifest.parent_node_id.as_ref(),
    ) else {
        if manifest.parent_run_id.is_some() || manifest.parent_node_id.is_some() {
            return Err(CliError::system(
                "child_parent_link_invalid",
                format!("child run {child_id} has an incomplete parent identity"),
            ));
        }
        return Ok(());
    };
    let parent_paths = run_paths_exact(root, parent_run_id)?;
    let data = json!({
        "child_run_id": child_id,
        "child_node_id": "n-0001",
        "child_kind": kind_kebab(manifest.kind),
        "child_title": manifest.title,
    });
    let key = format!("child-spawned:{child_id}");
    append_child_spawned_if_missing(&parent_paths, parent_node_id, child_id, &key, data)
}

/// Append one parent edge while remaining compatible with pre-keyed logs. The
/// parent lock covers both the legacy child-id scan and the append, so a repair
/// cannot race another repair into writing a duplicate edge.
fn append_child_spawned_if_missing(
    parent_paths: &taskfleet_core::RunPaths,
    parent_node_id: &taskfleet_core::NodeId,
    child_run_id: &str,
    edge_key: &str,
    data: Value,
) -> Result<(), CliError> {
    taskfleet_core::RunLock::with_lock(parent_paths, |lock| {
        let events = taskfleet_core::read_all_events(&parent_paths.events())?;
        if events.iter().any(|event| {
            event.kind == "child.spawned"
                && event.data.get("child_run_id").and_then(Value::as_str) == Some(child_run_id)
        }) {
            return Ok(());
        }
        taskfleet_core::append_and_apply_unlocked(
            lock,
            parent_paths,
            "child.spawned",
            Some(parent_node_id),
            Some(edge_key),
            data,
        )?;
        Ok(())
    })
    .map_err(from_core)
}

/// Terminal same-key reclaim cannot take over a structured staging record, even
/// if the creator died after logging `run.created` but before folding it.
fn require_terminal_reclaim(dir: &Path, id: &RunId) -> Result<(), CliError> {
    let paths = taskfleet_core::RunPaths::from_validated(dir, id.clone()).map_err(from_core)?;
    let non_terminal_transport = taskfleet_core::RunLock::with_shared_lock(&paths.lock(), || {
        if let Some(manifest) = taskfleet_core::read_manifest_opt(&paths)? {
            return Ok(!manifest.transport.is_terminal());
        }
        super::upgrade_survey::has_nonterminal_bootstrap(&paths)
    })
    .map_err(from_core)?;
    if non_terminal_transport {
        return Err(CliError::user(
            "staging_state_unverifiable",
            format!("run {id} does not use terminal transport; staging preserved"),
        ));
    }
    Ok(())
}

/// Reconcile external resources left by a creator that was hard-killed after
/// `workmux add`. The inherited reservation lease prevents this from running
/// until the materializer subprocess has exited; the stale manifest supplies
/// the immutable repo/title/kind needed to reconstruct its unique branch.
fn rollback_reclaimed_materialization(stale_dir: &Path, stale_id: &RunId) {
    let Ok(paths) = taskfleet_core::RunPaths::from_validated(stale_dir, stale_id.clone()) else {
        return;
    };
    let Some(manifest) = taskfleet_core::read_manifest_opt(&paths).ok().flatten() else {
        return;
    };
    if !manifest.transport.is_terminal() || manifest.direct_launch.is_some() {
        return; // Neither path delegates reclamation to Workmux.
    }
    let Some(repo) = manifest.source_repo.as_deref() else {
        return;
    };
    let branch = derive_branch_name(manifest.kind, stale_id, &manifest.title);
    let workmux = std::env::var("WORKMUX_BIN").unwrap_or_else(|_| "workmux".into());
    let git = crate::git::repo::Git::with_bin(crate::supervise::cleanup::git_bin());
    let path = Command::new(&workmux)
        .args(["path", &branch])
        .current_dir(repo)
        .stdin(Stdio::null())
        .output()
        .ok()
        .filter(|o| o.status.success())
        .and_then(|o| String::from_utf8(o.stdout).ok())
        .map(|s| s.trim().to_owned())
        .filter(|s| !s.is_empty());
    // Close only this run's window. `workmux remove` would also run a
    // repository-wide `git worktree prune` that unregisters any foreign
    // worktree whose checkout this process cannot see.
    let _ = Command::new(&workmux)
        .args(["close", &branch])
        .current_dir(repo)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status();
    git.rollback_own_worktree(repo, &branch, path.as_deref());
}

fn describe_create_timeout(
    mut error: CliError,
    run_id: &str,
    staging_dir: &Path,
    reservation: Option<&mut ReservationGuard>,
) -> CliError {
    let staging = spawn::presence_label(spawn::path_presence(staging_dir));
    let key_state = match reservation {
        None => "not_used",
        Some(guard) if !guard.preserve_cleanup_obligation => {
            if guard.release().is_ok() {
                "released"
            } else {
                "unverified"
            }
        }
        Some(_) => "unverified",
    };
    let mut details = error.details.take().unwrap_or_else(|| Box::new(json!({})));
    let worktree = details["worktree"]["state"]
        .as_str()
        .unwrap_or("unverified");
    let branch = details["branch"]["state"].as_str().unwrap_or("unverified");
    let safe = staging == "absent"
        && worktree == "absent"
        && branch == "absent"
        && details["launcher_fenced"] == true
        && details["workmux_close_accepted"] == true
        && details["checkout_panes"] == "absent"
        && details["late_handshake"] == "absent"
        && details["private_launcher_remaining"]
            .as_array()
            .is_some_and(Vec::is_empty)
        && key_state != "unverified";
    let next = if safe {
        "No run was published or Taskfleet launch left behind; safe to retry the same create (including the same idempotency key)."
    } else {
        "No run was published; inspect the retained or unverified resources in the error details before retrying. Recover any retained checkout or branch using Git."
    };
    error.message = format!(
        "{} Staging: {staging}; worktree: {worktree}; branch: {branch}. {next}",
        error.message
    );
    details["run_id"] = json!(run_id);
    details["published_run"] = json!(false);
    details["staging"] = json!({"path": staging_dir.display().to_string(), "state": staging});
    details["idempotency_reservation"] = json!(key_state);
    details["retry_safe"] = json!(safe);
    error.with_details(*details)
}

/// Resolve an exact create relation (`created_by_run_id` or `parent_run_id`)
/// across every readable store, never by fuzzy prefix.
fn resolve_relation_paths(id: &RunId) -> Result<RunPaths, CliError> {
    let logical = crate::home::logical_root()?;
    super::resolve_exact_across_stores(&logical, id)
}

fn check_relation_open(id: &RunId, manifest: Option<Manifest>) -> Result<(), CliError> {
    let manifest = manifest.ok_or_else(|| {
        CliError::user("run_not_found", format!("run {id} not found in any store"))
    })?;
    if manifest.status == taskfleet_core::Status::Cancelled {
        return Err(CliError::user(
            "run_closed",
            format!("run {id} is cancelled; it is closed to new runs"),
        )
        .with_invalid_value(id.as_str())
        .with_expected(json!(["pending", "running", "blocked"])));
    }
    Ok(())
}

/// Fail fast when either recorded creator relation is cancelled.
/// Publication rechecks under the primary relation's shared lock.
fn ensure_create_links_open(
    created_by: Option<&RunId>,
    parent: Option<&RunId>,
) -> Result<(), CliError> {
    let mut seen: Vec<&RunId> = Vec::new();
    for id in [created_by, parent].into_iter().flatten() {
        if seen.contains(&id) {
            continue;
        }
        seen.push(id);
        let paths = match resolve_relation_paths(id) {
            Ok(paths) => paths,
            // A missing parent keeps the existing parent_not_found check below
            // in charge of its error code; other lookup failures stay loud.
            Err(error) if error.code == "run_not_found" => continue,
            Err(error) => return Err(error),
        };
        let manifest = taskfleet_core::RunLock::with_shared_lock(&paths.lock(), || {
            taskfleet_core::read_manifest_opt(&paths)
        })
        .map_err(from_core)?;
        check_relation_open(id, manifest)?;
    }
    Ok(())
}

/// Publish a staged run only while every recorded creator relation is not
/// cancelled, holding a shared lock on the primary relation across the rename.
/// Cancellation takes that run's exclusive lock to mark it cancelled, so a
/// child create and a tree cancel have exactly two orders: publish first (the
/// child is durable before the cancel scans children) or cancel first (this
/// check sees cancelled and refuses; no child is published).
fn publish_staging_run_if_open(
    staging_dir: &Path,
    child_dir: &Path,
    created_by: Option<&RunId>,
    parent: Option<&RunId>,
) -> Result<(), CliError> {
    let primary = parent.or(created_by);
    let Some(primary_id) = primary else {
        return publish_staging_run(staging_dir, child_dir);
    };
    let primary_paths = resolve_relation_paths(primary_id)?;
    let guard =
        taskfleet_core::RunLock::acquire_shared(&primary_paths.lock()).map_err(from_core)?;
    let manifest = taskfleet_core::read_manifest_opt(&primary_paths).map_err(from_core)?;
    check_relation_open(primary_id, manifest)?;
    // A second distinct relation is read as one atomic manifest file while the
    // primary shared lock is held; never take a second run lock at once.
    let secondary = [created_by, parent]
        .into_iter()
        .flatten()
        .find(|other| *other != primary_id);
    if let Some(other) = secondary {
        let paths = resolve_relation_paths(other)?;
        let manifest = taskfleet_core::read_manifest_opt(&paths).map_err(from_core)?;
        check_relation_open(other, manifest)?;
    }
    publish_staging_run(staging_dir, child_dir)?;
    drop(guard);
    // When the two recorded relations differ, the secondary was checked
    // without holding its lock. Recheck it under its own shared lock now that
    // the child is public: a cancel of the secondary that closed it before its
    // child scan reaches this child either sees it (published before the scan)
    // or left it Cancelled for this recheck to stop here.
    if let Some(other) = secondary {
        let paths = resolve_relation_paths(other)?;
        let guard = taskfleet_core::RunLock::acquire_shared(&paths.lock()).map_err(from_core)?;
        let manifest = taskfleet_core::read_manifest_opt(&paths).map_err(from_core)?;
        let closed = check_relation_open(other, manifest).is_err();
        drop(guard);
        if closed {
            if let Some(child_id) = child_dir
                .file_name()
                .and_then(|name| name.to_str())
                .and_then(|name| RunId::parse_str(name).ok())
            {
                let child_paths = taskfleet_core::RunPaths::from_validated(
                    child_dir.to_path_buf(),
                    child_id.clone(),
                )
                .map_err(from_core)?;
                let _ =
                    taskfleet_core::cancel_run(&child_paths, Some("creator closed during create"));
                return Err(CliError::user(
                    "run_closed",
                    format!("run {other} is cancelled; it is closed to new runs"),
                )
                .with_invalid_value(other.as_str())
                .with_expected(json!(["pending", "running", "blocked"]))
                .with_details(json!({
                    "run_id": child_id,
                    "published_and_cancelled": true,
                })));
            }
            return Err(CliError::user(
                "run_closed",
                format!("run {other} is cancelled; it is closed to new runs"),
            )
            .with_invalid_value(other.as_str())
            .with_expected(json!(["pending", "running", "blocked"])));
        }
    }
    Ok(())
}

fn published_and_cancelled(error: &CliError) -> bool {
    error
        .details
        .as_deref()
        .and_then(|details| details.get("published_and_cancelled"))
        .and_then(Value::as_bool)
        .unwrap_or(false)
}

/// Atomically publish a fully materialized staging run into the public run
/// tree. Both paths are siblings under the same filesystem in the normal state
/// root layout, so a successful rename cannot expose a partially-written
/// manifest or node projection.
fn publish_staging_run(
    staging_dir: &std::path::Path,
    child_dir: &std::path::Path,
) -> Result<(), CliError> {
    std::fs::rename(staging_dir, child_dir).map_err(|e| {
        CliError::system(
            "run_publish_failed",
            format!(
                "publish staged run {} to {}: {e}",
                staging_dir.display(),
                child_dir.display()
            ),
        )
    })
}

/// Spawn the run's supervisor and require it to confirm start, turning a
/// silent boot failure into a loud, actionable error.
///
/// [`supervisor_spawn::spawn_for_run`] returns
/// [`SupervisorSpawn::Unconfirmed`](crate::run::supervisor_spawn::SupervisorSpawn::Unconfirmed)
/// when the detached supervisor never confirms boot over its readiness pipe —
/// it died during init, reported a structured boot error, or the fork/exec
/// failed — the run would otherwise be left in `pending` with a dead/absent
/// supervisor and its envelope would misreport a bogus success (issue
/// `supervisor-spawn-fails-silently-at-run-create`, suggested-fix #1; the
/// timeout ambiguity itself is retired by `supervisor-confirm-readiness-pipe`).
/// Publication already made the exact worker and worktree durable. Preserve
/// both records, but settle the run and stop the worker even if no supervisor
/// ever gets far enough to consume a report.
fn spawn_supervisor_or_fail(
    paths: &taskfleet_core::RunPaths,
    run_id: &str,
    outcome: &spawn::SpawnOutcome,
) -> Result<u32, CliError> {
    use std::fmt::Write as _;
    let reason = match supervisor_spawn::spawn_for_run(paths, run_id) {
        Ok(supervisor_spawn::SupervisorSpawn::Confirmed { pid }) => return Ok(pid),
        Ok(supervisor_spawn::SupervisorSpawn::Unconfirmed { reason }) => reason,
        Err(error) => error.message,
    };
    // Stop first using the verified launch receipt. A stuck run lock can be
    // the reason boot failed, and interruption must not leave a terminal run
    // with a live worker that `run cancel` would now refuse to stop.
    let stop = super::worker::stop_identified_worker(
        u32::try_from(outcome.agent_pid_hint).expect("materializer returned a verified pid"),
        &outcome.agent_start_identity,
    );
    let mut message = format!(
        "supervisor for run {run_id} did not confirm boot ({reason}). Inspect '{}/supervisor.stderr.log'; the worktree was not discarded.",
        paths.root.display()
    );
    match stop {
        Ok(()) => match record_supervisor_boot_failure(paths, &reason) {
            Ok(status) => {
                let status = super::status_kebab(status);
                let _ = write!(message, " Worker stopped; run status is {status}. A create with the same idempotency key finds this run, not a new one.");
            }
            Err(error) => {
                let _ = write!(message, " Worker stopped, but could not record terminal state: {}. Inspect `taskfleet run show {run_id}`.", error.message);
            }
        },
        Err(error) => {
            let _ = write!(message, " Shutdown not confirmed: {}. Use `taskfleet run cancel {run_id}` to retry stopping the worker.", error.message);
        }
    }
    Err(CliError::system("supervisor_spawn_failed", message).with_invalid_value(run_id))
}

fn record_supervisor_boot_failure(
    paths: &taskfleet_core::RunPaths,
    reason: &str,
) -> Result<taskfleet_core::Status, CliError> {
    use std::time::{Duration, Instant};
    use taskfleet_core::{
        append_and_apply_unlocked, read_manifest, read_node_opt, ReportOrigin, RunLock, Status,
    };
    let deadline = Instant::now() + Duration::from_secs(2);
    let guard = loop {
        if let Some(guard) = RunLock::try_acquire_existing(&paths.lock()).map_err(from_core)? {
            break guard;
        }
        if Instant::now() >= deadline {
            return Err(CliError::system("run_lock_busy", "run lock is still held"));
        }
        std::thread::sleep(Duration::from_millis(20));
    };
    let nid = parse_node_id("n-0001").expect("n-0001 is valid");
    let lock = &guard.witness();
    taskfleet_core::replay_unapplied_unlocked(lock, paths).map_err(from_core)?;
    let manifest = read_manifest(paths).map_err(from_core)?;
    if manifest.status.is_terminal() {
        return Ok(manifest.status);
    }
    let node = read_node_opt(paths, &nid)
        .map_err(from_core)?
        .ok_or_else(|| CliError::system("node_not_found", "published worker record is missing"))?;
    // The agent could have started a merge during the boot wait. A synthetic
    // report would clear the OID transaction even if its driver died mid-merge.
    if node.pending_merge.is_some() {
        return Err(CliError::system(
            "merge_in_progress",
            "a merge transaction is recorded; let it finish or use run reattach to recover it before cancelling",
        ));
    }
    let status = if node.status.is_terminal() {
        node.status
    } else {
        let mut report = json!({
            "success": false,
            "failed": true,
            "reason": "supervisor-spawn-failed",
            "summary": format!("Supervisor did not confirm boot: {reason}"),
            "discussion_items": [],
            "spinoff_proposals": [],
            "wrap_up_recommendations": []
        });
        ReportOrigin::Supervisor.stamp(&mut report);
        append_and_apply_unlocked(lock, paths, "node.report", Some(&nid), None, report)
            .map_err(from_core)?;
        Status::Failed
    };
    append_and_apply_unlocked(
        lock,
        paths,
        "run.status",
        None,
        None,
        json!({"status": status, "reason": "supervisor-spawn-failed"}),
    )
    .map_err(from_core)?;
    Ok(status)
}

/// Default detached session name used when `--headless` is set without an
/// explicit `--tmux-session`. The user attaches with `tmux attach -t headless`.
const DEFAULT_HEADLESS_SESSION: &str = "headless";

/// Resolve the optional `--parent-session` value forwarded to native materializer from
/// the `--headless` / `--tmux-session` pair:
///
/// - `--tmux-session <name>` always wins (it also implies headless placement),
/// - `--headless` alone yields the [`DEFAULT_HEADLESS_SESSION`] name,
/// - neither yields `None` — the existing foreground spawn (opt-in only).
///
/// An explicit name is validated strictly: a tmux session name must be
/// non-empty and may not contain whitespace or tmux's `:`/`.` target
/// separators, which would otherwise be silently mis-parsed by tmux as a
/// `session:window.pane` target. The default `headless` name trivially passes.
/// Read the current `HEAD` commit SHA of the freshly-created worktree — the
/// branch's fork point — for [`Node::base_sha`](taskfleet_core::Node). Best-effort:
/// returns `None` if git is unavailable, the path is not a worktree, or the
/// output is not a clean SHA, in which case the supervisor's merge-reconcile
/// fallback simply does not fire for this node. Honors the `GIT_BIN` override so
/// tests can stub (or disable) git the same way the supervisor's teardown does.
pub(crate) fn capture_base_sha(worktree_path: &str) -> Option<String> {
    let git = std::env::var("GIT_BIN").unwrap_or_else(|_| "git".to_string());
    let out = std::process::Command::new(git)
        .arg("-C")
        .arg(worktree_path)
        .args(["rev-parse", "HEAD"])
        .stderr(std::process::Stdio::null())
        .output()
        .ok()?;
    if !out.status.success() {
        return None;
    }
    let sha = String::from_utf8_lossy(&out.stdout).trim().to_string();
    // A full `rev-parse HEAD` yields exactly a 40-char (SHA-1) or 64-char
    // (SHA-256) hex object id. Require that exact shape — an abbreviated or
    // malformed value would persist a base that silently disables or misfires the
    // reconcile check.
    let ok = matches!(sha.len(), 40 | 64) && sha.chars().all(|c| c.is_ascii_hexdigit());
    ok.then_some(sha)
}

/// Read the base named by git when the materializer created `branch`.
///
/// This is anchored to the new worktree rather than ambient cwd, so it cannot
/// accidentally persist a branch from another repository or race a later
/// checkout in the source worktree. Best-effort: custom reflog formats,
/// disabled reflogs, and unnamed sources such as `HEAD` remain unknown.
fn capture_materialized_source_branch(worktree_path: &str, branch: &str) -> Option<String> {
    let git = std::env::var("GIT_BIN").unwrap_or_else(|_| "git".to_string());
    let out = std::process::Command::new(git)
        .arg("-C")
        .arg(worktree_path)
        .args(["reflog", "show", "--format=%gs", "-1", branch])
        .stderr(std::process::Stdio::null())
        .output()
        .ok()?;
    if !out.status.success() {
        return None;
    }
    String::from_utf8_lossy(&out.stdout)
        .trim()
        .strip_prefix("branch: Created from ")
        .map(str::to_string)
        .filter(|base| !base.is_empty() && base != "HEAD")
}

fn resolve_parent_session(
    headless: bool,
    tmux_session: Option<&str>,
    lifecycle: Lifecycle,
    configured_default: Option<&str>,
) -> Result<Option<String>, CliError> {
    match tmux_session {
        Some(raw) => {
            let name = raw.trim();
            if name.is_empty() {
                return Err(CliError::user(
                    "invalid_value",
                    "--tmux-session must not be empty or whitespace-only",
                )
                .with_invalid_value(raw));
            }
            if name
                .chars()
                .any(|c| c.is_whitespace() || c == ':' || c == '.')
            {
                return Err(CliError::user(
                    "invalid_value",
                    "--tmux-session must not contain whitespace or the ':'/'.' tmux target separators",
                )
                .with_invalid_value(raw));
            }
            Ok(Some(name.to_string()))
        }
        None if headless => Ok(Some(DEFAULT_HEADLESS_SESSION.to_string())),
        None if lifecycle == Lifecycle::Autonomous => {
            if let Some(name) = configured_default {
                crate::config::validate_tmux_session_name(name)?;
                Ok(Some(name.to_string()))
            } else {
                Ok(None)
            }
        }
        None => Ok(None),
    }
}

struct Continuation {
    old_id: RunId,
    old_paths: RunPaths,
    old_manifest: Manifest,
    source_repo: String,
    source_branch: String,
    base_commit: String,
    predecessor_status: &'static str,
    original_brief: String,
    handoff_message: Option<String>,
    branch_summary: String,
    leftover_summary: String,
    session_summary: String,
    parent_notes: Option<String>,
}

fn resolve_predecessor_paths(root: &Path, arg: &str) -> Result<RunPaths, CliError> {
    if let Some(stores) = crate::store::active() {
        let (owner, id) = stores.selector(arg, false)?;
        if owner != crate::store::Owner::Native {
            return Err(CliError::user(
                "foreign_run_store",
                format!(
                    "run {id} lives in a retained predecessor store; continuing it with this binary would write that store through the wrong writer"
                ),
            )
            .with_invalid_value(id.to_string()));
        }
        run_paths_exact(stores.root(owner), &id)
    } else {
        super::run_paths_from_cli_arg(root, arg)
    }
}

fn resolve_continuation(root: &Path, arg: &str) -> Result<Continuation, CliError> {
    let old_paths = resolve_predecessor_paths(root, arg)?;
    let node_id = NodeId::parse_str("n-0001").expect("constant node id");
    let (old_manifest, old_node) =
        taskfleet_core::RunLock::with_shared_lock(&old_paths.lock(), || {
            let manifest = taskfleet_core::read_manifest_opt(&old_paths)?;
            let node = taskfleet_core::read_node_opt(&old_paths, &node_id)?;
            Ok((manifest, node))
        })
        .map_err(from_core)?;
    let old_manifest = old_manifest.ok_or_else(|| {
        CliError::user(
            "run_not_found",
            format!("no run with id {}", old_paths.run_id),
        )
        .with_invalid_value(old_paths.run_id.to_string())
    })?;
    let old_node = old_node.ok_or_else(|| {
        CliError::user(
            "predecessor_not_worker",
            format!(
                "run {} has no n-0001 worker node to continue",
                old_paths.run_id
            ),
        )
        .with_invalid_value(old_paths.run_id.to_string())
    })?;
    if old_manifest.agent_owner != AgentOwner::Taskfleet {
        return Err(CliError::user(
            "predecessor_caller_owned",
            format!(
                "run {} is caller-owned; only a Taskfleet worker run can be continued",
                old_paths.run_id
            ),
        ));
    }
    if !old_manifest.kind.is_autonomous_single_node_worker() {
        return Err(CliError::user(
            "predecessor_not_worker",
            format!(
                "run {} is a {} run, not a single-worker run that can have a successor",
                old_paths.run_id,
                kind_kebab(old_manifest.kind)
            ),
        ));
    }
    if !old_manifest.transport.is_terminal() {
        return Err(CliError::user(
            "predecessor_structured_unsupported",
            format!(
                "run {} uses structured transport; continuation supports terminal workers",
                old_paths.run_id
            ),
        ));
    }
    match classify_worker(&old_node) {
        WorkerState::Live { pid } => {
            return Err(CliError::user(
                "predecessor_alive",
                format!(
                    "the old worker of run {} is still alive (pid {pid}); end it before creating a successor",
                    old_paths.run_id
                ),
            ))
        }
        WorkerState::Unverifiable { pid } => {
            return Err(CliError::system(
                "predecessor_unverifiable",
                format!(
                    "the old worker of run {} may still be alive (pid {pid}); its identity cannot be verified, so no successor was created",
                    old_paths.run_id
                ),
            ))
        }
        WorkerState::Exited | WorkerState::NoPid | WorkerState::Gone => {}
    }
    let supervisor_live = matches!(
        super::dto::SupervisorView::probe(&old_paths).state,
        super::dto::SupervisorState::Alive
    );
    if supervisor_live && !old_node.status.is_terminal() && old_node.worker_exit.is_none() {
        return Err(CliError::user(
            "predecessor_supervisor_live",
            format!(
                "run {} is still supervised and its worker may be retried; wait for it to settle or `run cancel` it before creating a successor",
                old_paths.run_id
            ),
        ));
    }
    let source_repo = old_manifest.source_repo.clone().ok_or_else(|| {
        CliError::user(
            "predecessor_source_missing",
            format!("run {} has no recorded source repository", old_paths.run_id),
        )
    })?;
    let source_branch = old_manifest.source_branch.clone().ok_or_else(|| {
        CliError::user(
            "predecessor_source_missing",
            format!("run {} has no recorded source branch", old_paths.run_id),
        )
    })?;
    let git = crate::git::repo::Git::with_bin(crate::supervise::cleanup::git_bin());
    let old_branch = old_node.branch.clone().filter(|branch| !branch.is_empty());
    let old_worktree = old_node
        .worktree_path
        .clone()
        .filter(|path| !path.is_empty());
    let branch_tip = old_branch
        .as_deref()
        .and_then(|branch| git.ref_oid(&source_repo, branch));
    let base_commit = branch_tip
        .clone()
        .or_else(|| {
            old_worktree
                .as_deref()
                .filter(|path| Path::new(path).is_dir())
                .and_then(|path| git.head_oid(path))
        })
        .or_else(|| git.ref_oid(&source_repo, &source_branch))
        .ok_or_else(|| {
            CliError::user(
                "predecessor_commit_missing",
                format!(
                    "run {} has no reachable last commit (branch, worktree and base are unavailable)",
                    old_paths.run_id
                ),
            )
        })?;
    if git_commit_exists(&source_repo, &base_commit).is_none() {
        return Err(CliError::user(
            "predecessor_commit_missing",
            format!(
                "the predecessor commit {base_commit} of run {} is not readable in {source_repo}",
                old_paths.run_id
            ),
        ));
    }
    let predecessor_status =
        super::effective_status_kebab(old_manifest.status, old_node.last_report.as_ref());
    let original_brief = predecessor_brief(&old_paths, &old_node)?;
    let handoff_message = old_node
        .last_report
        .as_ref()
        .and_then(taskfleet_core::report_handoff_message)
        .map(str::to_string);
    let branch_summary = describe_predecessor_branch(
        &source_repo,
        &source_branch,
        old_branch.as_deref(),
        branch_tip.as_deref(),
        &base_commit,
        old_node.base_sha.as_deref(),
    );
    let leftover_summary = describe_predecessor_worktree(old_worktree.as_deref());
    let session_summary = describe_predecessor_session(&old_paths, &old_manifest, &old_node);
    let parent_notes = std::fs::read_to_string(old_paths.root.join("parent-notes.md"))
        .ok()
        .filter(|notes| !notes.trim().is_empty());
    Ok(Continuation {
        old_id: old_paths.run_id.clone(),
        old_paths,
        old_manifest,
        source_repo,
        source_branch,
        base_commit,
        predecessor_status,
        original_brief,
        handoff_message,
        branch_summary,
        leftover_summary,
        session_summary,
        parent_notes,
    })
}

fn predecessor_brief(old_paths: &RunPaths, old_node: &Node) -> Result<String, CliError> {
    for name in ["original-brief.md", "brief.md"] {
        if let Ok(brief) = std::fs::read_to_string(old_paths.root.join(name)) {
            if !brief.trim().is_empty() {
                return Ok(brief);
            }
        }
    }
    if let Some(task) = old_node
        .task
        .as_deref()
        .filter(|task| !task.trim().is_empty())
    {
        return Ok(task.to_string());
    }
    if let Ok(prompt) = std::fs::read_to_string(old_paths.root.join("prompt.md")) {
        let after_marker = prompt
            .split_once("The original task brief follows.")
            .map(|(_, rest)| rest.trim_start_matches('\n'));
        let brief = after_marker.unwrap_or_else(|| {
            prompt
                .split_once("\n---\n")
                .map_or(prompt.as_str(), |(_, rest)| rest)
                .trim_start_matches('\n')
        });
        if !brief.trim().is_empty() {
            return Ok(brief.to_string());
        }
    }
    Err(CliError::user(
        "predecessor_brief_missing",
        format!(
            "run {} has no readable original brief (original-brief.md, brief.md, task or prompt.md)",
            old_paths.run_id
        ),
    ))
}

fn git_command(dir: &str, args: &[&str]) -> Option<std::process::Output> {
    Command::new(crate::supervise::cleanup::git_bin())
        .arg("-C")
        .arg(dir)
        .args(args)
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .output()
        .ok()
}

fn git_commit_exists(repo: &str, commit: &str) -> Option<String> {
    let out = Command::new(crate::supervise::cleanup::git_bin())
        .arg("-C")
        .arg(repo)
        .args([
            "rev-parse",
            "--verify",
            "--end-of-options",
            &format!("{commit}^{{commit}}"),
        ])
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .output()
        .ok()?;
    if !out.status.success() {
        return None;
    }
    let oid = String::from_utf8_lossy(&out.stdout).trim().to_string();
    (!oid.is_empty()).then_some(oid)
}

fn describe_predecessor_branch(
    repo: &str,
    source_branch: &str,
    branch: Option<&str>,
    branch_tip: Option<&str>,
    base_commit: &str,
    recorded_base: Option<&str>,
) -> String {
    let mut out = String::new();
    match branch {
        Some(branch) => {
            let _ = write!(out, "- Old branch: `{branch}`");
        }
        None => out.push_str("- Old branch: not recorded"),
    }
    if let Some(tip) = branch_tip {
        let _ = write!(out, " at commit `{tip}`");
    } else {
        out.push_str(
            " (the branch ref is no longer present; the successor starts from the recorded commit)",
        );
    }
    out.push('\n');
    let _ = writeln!(out, "- Successor fork commit: `{base_commit}`");
    let log_base = recorded_base
        .filter(|base| git_commit_exists(repo, base).is_some())
        .unwrap_or(source_branch);
    let log = match branch_tip {
        Some(tip) if tip != log_base => {
            let log_range = format!("{log_base}..{tip}");
            match git_command(
                repo,
                &[
                    "log",
                    "--reverse",
                    "--format=%h %s",
                    &log_range,
                    "--",
                ],
            ) {
                Some(out) if out.status.success() => {
                    let text = String::from_utf8_lossy(&out.stdout).trim_end().to_string();
                    if text.is_empty() {
                        "- Commits on the old branch: none listed.\n".to_string()
                    } else {
                        format!("- Commits on the old branch (oldest first):\n```\n{text}\n```\n")
                    }
                }
                _ => "- Commits on the old branch: git could not list them; inspect the branch directly.\n".to_string(),
            }
        }
        Some(_) => "- Commits on the old branch: none ahead of its recorded base.\n".to_string(),
        None => "- Commits on the old branch: the branch ref is gone; inspect the recorded fork commit directly.\n".to_string(),
    };
    out.push_str(&log);
    if let Some(recorded) = recorded_base {
        if recorded != base_commit {
            let _ = writeln!(
                out,
                "- Old run recorded fork base `{recorded}`; the successor forked from `{base_commit}`."
            );
        }
    }
    out
}

fn describe_predecessor_worktree(worktree: Option<&str>) -> String {
    let Some(path) = worktree else {
        return "- Old worktree: not recorded; uncommitted leftovers cannot be inspected.\n".into();
    };
    if !Path::new(path).is_dir() {
        return format!(
            "- Old worktree `{path}` is gone; no uncommitted leftovers can be read from it.\n"
        );
    }
    let Some(out) = git_command(path, &["status", "--porcelain", "--untracked-files=all"]) else {
        return format!(
            "- Old worktree `{path}` was kept, but `git status` could not inspect its uncommitted leftovers. Inspect it yourself with `git -C {} status --short`.\n",
            shell_quote(path)
        );
    };
    if !out.status.success() {
        return format!(
            "- Old worktree `{path}` was kept, but `git status` could not inspect its uncommitted leftovers. Inspect it yourself with `git -C {} status --short`.\n",
            shell_quote(path)
        );
    }
    let status = String::from_utf8_lossy(&out.stdout);
    if status.trim().is_empty() {
        format!("- Old worktree `{path}` was kept and is clean; it has no uncommitted leftovers.\n")
    } else {
        format!(
            "- Old worktree `{path}` was kept and still has these uncommitted leftovers. Nothing was copied into your worktree; read them there if they matter:\n```\n{}\n```\n",
            status.trim_end()
        )
    }
}

fn shell_quote(raw: &str) -> String {
    format!("'{}'", raw.replace('\'', "'\\''"))
}

fn describe_predecessor_session(
    old_paths: &RunPaths,
    old_manifest: &Manifest,
    old_node: &Node,
) -> String {
    let harness = old_node
        .evidence
        .as_ref()
        .map(|_| "pi".to_string())
        .or_else(|| {
            old_manifest
                .agent_selection
                .as_ref()
                .map(|selection| selection.selected.harness.clone())
        })
        .or_else(|| old_manifest.harness.clone());
    if let Some(evidence) = old_node.evidence.as_ref() {
        if let Some(relative) = evidence.transcript_path.as_deref() {
            let path = old_paths.root.join(relative);
            if path.is_file() {
                return session_available("Pi archived transcript", &path);
            }
        }
        let live_root = old_paths.root.parent().and_then(Path::parent);
        if let Some(live) = live_root
            .map(|root| root.join(&evidence.live_session_path))
            .filter(|path| path.is_file())
        {
            return session_available("Pi live transcript, not yet archived", &live);
        }
        if let Some(relative) = evidence.transcript_path.as_deref() {
            return format!(
                "Session file: unknown (recorded Pi transcript `{}` does not exist)\n",
                old_paths.root.join(relative).display()
            );
        }
        return "Session file: unknown (no Pi transcript file was found at the archived or live path)\n".into();
    }
    match harness.as_deref() {
        Some("pi") => "Session file: unknown (no Pi session evidence was recorded)\n".into(),
        Some("claude") => match old_node.claude_session_id.as_deref() {
            Some(session_id) => {
                let found = find_claude_session_file(session_id);
                match found.as_slice() {
                    [path] => session_available("Claude conversation", path),
                    [] => format!(
                        "Session file: unknown (no Claude session file named `{session_id}.jsonl` was found under the Claude projects directory)\n"
                    ),
                    _ => format!(
                        "Session file: unknown (more than one Claude session file named `{session_id}.jsonl` was found)\n"
                    ),
                }
            }
            None => "Session file: unknown (no Claude session id was recorded)\n".into(),
        },
        Some(other) => format!(
            "Session file: unknown (harness `{other}` has no known session-file location)\n"
        ),
        None => "Session file: unknown (the harness was not recorded)\n".into(),
    }
}

fn find_claude_session_file(session_id: &str) -> Vec<std::path::PathBuf> {
    let config = std::env::var_os("CLAUDE_CONFIG_DIR")
        .filter(|value| !value.is_empty())
        .map(std::path::PathBuf::from)
        .or_else(|| {
            std::env::var_os("HOME")
                .filter(|value| !value.is_empty())
                .map(|home| std::path::PathBuf::from(home).join(".claude"))
        });
    let Some(config) = config else {
        return Vec::new();
    };
    let projects = config.join("projects");
    let filename = format!("{session_id}.jsonl");
    let mut found = Vec::new();
    let direct = projects.join(&filename);
    if direct.is_file() {
        found.push(direct);
    }
    if let Ok(entries) = std::fs::read_dir(&projects) {
        for entry in entries.flatten() {
            let path = entry.path();
            if path.is_dir() {
                let candidate = path.join(&filename);
                if candidate.is_file() && !found.contains(&candidate) {
                    found.push(candidate);
                }
            }
        }
    }
    found.sort();
    found
}

fn session_available(label: &str, path: &Path) -> String {
    let quoted = shell_quote(&path.display().to_string());
    format!(
        "Session file: `{}` ({label}; checked and exists)\nThis file holds the old conversation, not the Taskfleet event log. Never read it whole: its lines can be tens of thousands of characters long. Cut every line, for example:\n  tail -n 50 -- {quoted} | cut -c1-300\n  grep -n -i -- '<word>' {quoted} | cut -c1-300\n",
        path.display()
    )
}

fn compose_successor_brief(
    c: &Continuation,
    new_run_id: &str,
    new_branch: &str,
    parent_text: Option<&str>,
) -> String {
    let mut out = String::new();
    let _ = write!(out, "# Successor of run {}\n\n", c.old_id);
    let _ = write!(
        out,
        "You are continuing the work of run `{}` as run `{}`. The facts win over the handoff message: the branch and its commits, the repository state, the tests you run, and your own run id `{}` are authoritative. The old worker's message below is help, not proof; verify its claims before relying on them.\n\n",
        c.old_id, new_run_id, new_run_id
    );
    out.push_str("## Original brief (as it was given to the old worker)\n\n");
    out.push_str(c.original_brief.trim_end());
    out.push_str("\n\n## Old worker's handoff message\n\n");
    match c.handoff_message.as_deref() {
        Some(message) => out.push_str(message.trim_end()),
        None => out.push_str(
            "No handoff message was recorded; the old worker ended without one. Work out the state from the branch, the old worktree, and the end of the old session.",
        ),
    }
    out.push_str("\n\n## Where the work stands\n\n");
    let _ = write!(
        out,
        "- Predecessor run: `{}` (recorded status: {})\n- Source repository: `{}`\n- Merge target (source branch): `{}`\n- Your branch: `{}` (started from the predecessor's last commit; merge into `{}`)\n",
        c.old_id,
        c.predecessor_status,
        c.source_repo,
        c.source_branch,
        new_branch,
        c.source_branch
    );
    out.push_str(&c.branch_summary);
    out.push_str(&c.leftover_summary);
    out.push_str("\n## Old worker's session\n\n");
    out.push_str(&c.session_summary);
    if let Some(notes) = c.parent_notes.as_deref() {
        out.push_str("\n## Earlier parent notes\n\n");
        out.push_str(notes.trim_end());
        out.push('\n');
    }
    if let Some(parent_text) = parent_text {
        out.push_str("\n## Additional note from the parent\n\n");
        out.push_str(parent_text.trim_end());
        out.push('\n');
    }
    out
}

fn append_successor_link_if_missing(
    predecessor: &RunPaths,
    successor_id: &RunId,
) -> Result<(), CliError> {
    let key = format!("successor-linked:{successor_id}");
    let outcome = taskfleet_core::RunLock::with_lock(predecessor, |lock| {
        taskfleet_core::replay_unapplied_unlocked(lock, predecessor)?;
        let manifest = taskfleet_core::read_manifest_opt(predecessor)?;
        match manifest.and_then(|m| m.successor_run_id) {
            Some(existing) if &existing == successor_id => return Ok(Ok(())),
            Some(existing) => {
                return Ok(Err(CliError::user(
                    "successor_conflict",
                    format!(
                        "run {} is already linked to successor {existing}, not {successor_id}",
                        predecessor.run_id
                    ),
                )))
            }
            None => {}
        }
        taskfleet_core::append_and_apply_unlocked(
            lock,
            predecessor,
            "run.successor_linked",
            None,
            Some(&key),
            json!({"successor_run_id": successor_id.as_str()}),
        )?;
        Ok(Ok(()))
    })
    .map_err(from_core)?;
    outcome
}

fn repair_successor_link(c: &Continuation, successor_id: &RunId) -> Result<(), CliError> {
    append_successor_link_if_missing(&c.old_paths, successor_id)
}

fn resolve_optional_prompt_source(
    task: Option<&str>,
    prompt_file: Option<&str>,
) -> Result<Option<String>, CliError> {
    match (task, prompt_file) {
        (None, None) => Ok(None),
        (task, prompt_file) => resolve_prompt_source(task, prompt_file).map(Some),
    }
}

fn resolve_prompt_source(
    task: Option<&str>,
    prompt_file: Option<&str>,
) -> Result<String, CliError> {
    match (task, prompt_file) {
        (Some(t), None) => {
            let t = t.trim();
            if t.is_empty() {
                return Err(CliError::user(
                    "invalid_value",
                    "--task must not be empty or whitespace-only",
                ));
            }
            Ok(t.to_string())
        }
        (None, Some(p)) => std::fs::read_to_string(p).map_err(|e| {
            let code = if e.kind() == std::io::ErrorKind::NotFound {
                "prompt_file_not_found"
            } else {
                "prompt_file_not_readable"
            };
            CliError::user(code, format!("could not read --prompt-file {p}: {e}"))
                .with_invalid_value(p)
        }),
        (Some(_), Some(_)) => Err(CliError::user(
            "invalid_arguments",
            "--task and --prompt-file are mutually exclusive",
        )),
        (None, None) => Err(CliError::user(
            "missing-task-or-prompt-file",
            "either --task <text> or --prompt-file <path> is required",
        )),
    }
}

/// Materialize the worker's prompt with generated run context (and any harness
/// translation; see [`crate::harness::prompt`]).
///
/// The derived prompt (`preamble + "\n\n" + brief`) is always written into the
/// run dir. A caller-owned `--prompt-file` is read but never mutated.
fn write_worker_prompt(
    run_dir: &std::path::Path,
    brief: &str,
    original_brief: &str,
    preamble: &str,
) -> Result<PathBuf, CliError> {
    spawn::write_run_file(run_dir, "brief.md", brief)?;
    spawn::write_run_file(run_dir, "original-brief.md", original_brief)?;
    spawn::write_prompt_file(run_dir, &format!("{preamble}\n\n{brief}"))
}

/// Longest ASCII workmux handle that survives its tmux-window naming path.
///
/// `workmux` flattens the slash in `wt/<id>-<slug>` before creating its window.
/// Above this bound its created name is truncated, while native materializer correctly
/// looks up the untruncated branch-derived name. Keep the *input* to both sides
/// within the bound instead of loosening the native materializer's authoritative lookup.
const MAX_WORKMUX_WINDOW_NAME_BYTES: usize = 50;
const BRANCH_DISPLAY_ID_CHARS: usize = 10;
const BRANCH_PREFIX_BYTES: usize = "wt/".len() + BRANCH_DISPLAY_ID_CHARS + "-".len();
const MIN_BRANCH_SLUG_BYTES: usize = 16;
const _: () = assert!(BRANCH_DISPLAY_ID_CHARS <= RunId::LEN);
const _: () = assert!(BRANCH_PREFIX_BYTES + MIN_BRANCH_SLUG_BYTES <= MAX_WORKMUX_WINDOW_NAME_BYTES);

/// Build the bounded branch name handed to native materializer.
///
/// The display identifier uses the last ten ULID characters: 50 bits from the
/// randomness field. Taking the old first ten characters encoded only the
/// millisecond timestamp and let same-millisecond runs with the same retained
/// slug collide. The identifier is display metadata, not run identity;
/// ownership discovery uses the recorded worktree path and branch.
fn derive_branch_name(kind: Kind, run_id: &RunId, title: &str) -> String {
    // RunId guarantees a canonical 26-byte lowercase Crockford ULID, so this
    // fixed byte slice cannot underflow or split a character boundary.
    let entropy_start = RunId::LEN - BRANCH_DISPLAY_ID_CHARS;
    let display_id = &run_id.as_str()[entropy_start..];
    let prefix = format!("wt/{display_id}-");
    let slug: String = title
        .to_ascii_lowercase()
        .chars()
        .map(|c| if c.is_ascii_alphanumeric() { c } else { '-' })
        .collect::<String>()
        .split('-')
        .filter(|s| !s.is_empty())
        .collect::<Vec<_>>()
        .join("-");
    let slug = if slug.is_empty() {
        kind_kebab(kind).to_string()
    } else {
        slug
    };
    // `slug` is ASCII-only, so char and byte lengths agree. Do not grow this
    // independently of the workmux window-name bound above.
    let max_slug_len = MAX_WORKMUX_WINDOW_NAME_BYTES.saturating_sub(prefix.len());
    let slug: String = slug
        .chars()
        .take(max_slug_len)
        .collect::<String>()
        .trim_end_matches('-')
        .to_string();
    format!("{prefix}{slug}")
}

struct EmitInput<'a> {
    run_id: &'a str,
    dir: String,
    kind: Kind,
    lifecycle: Lifecycle,
    parent_run_id: Option<&'a str>,
    parent_node_id: Option<&'a str>,
    predecessor_run_id: Option<&'a str>,
    /// The id of this run's own primary node, surfaced as the envelope's
    /// `node_id` so callers can discover it without guessing. `Some("n-0001")`
    /// once the node exists on disk (materialized worker, or the synthetic
    /// orchestrate driver node); `None` for dry-run / test-skip skeletons.
    node_id: Option<&'a str>,
    spawn: Option<&'a SpawnResult>,
    supervisor_pid: Option<u32>,
    idempotent_replay: Option<bool>,
    dry_run: Option<bool>,
    selection: Option<&'a taskfleet_core::AgentSelection>,
    spec: &'a OutputSpec,
    warnings: &'a [String],
}

/// Validate `--resident --name [--idle-expiry]` (ADR 0003). A resident is an
/// autonomous, top-level, single-node, Taskfleet-owned worker.
fn resident_policy(args: &Args<'_>, kind: Kind) -> Result<Option<ResidentPolicy>, CliError> {
    if !args.resident {
        if args.name.is_some() || args.idle_expiry.is_some() {
            return Err(CliError::user(
                "invalid_arguments",
                "--name and --idle-expiry require --resident",
            ));
        }
        return Ok(None);
    }
    let name = args
        .name
        .as_deref()
        .ok_or_else(|| CliError::user("invalid_arguments", "--resident requires --name <name>"))?;
    ResidentPolicy::validate_name(name).map_err(|reason| {
        CliError::user("invalid_resident_name", reason).with_invalid_value(name)
    })?;
    if args.interactive {
        return Err(CliError::user(
            "invalid_arguments",
            "--resident cannot be combined with --interactive: a resident worker is autonomous and works in told rounds",
        ));
    }
    if !kind.is_autonomous_single_node_worker() {
        return Err(CliError::user(
            "invalid_arguments",
            format!(
                "--resident requires a single-worker kind (spinoff, research, technical-decision), not {}",
                kind_kebab(kind)
            ),
        ));
    }
    if args.parent_run_id.is_some() || args.parent_node_id.is_some() {
        return Err(CliError::user(
            "invalid_arguments",
            "--resident cannot be combined with --parent-run-id/--parent-node-id",
        ));
    }
    let idle_expiry_secs = match args.idle_expiry {
        None => super::resident::DEFAULT_IDLE_EXPIRY_SECS,
        Some(d) if d.as_secs() == 0 => {
            return Err(CliError::user(
                "invalid_arguments",
                "--idle-expiry must be at least one second",
            ))
        }
        Some(d) => d.as_secs(),
    };
    Ok(Some(ResidentPolicy {
        name: name.to_string(),
        idle_expiry_secs,
    }))
}

fn emit(i: EmitInput<'_>) -> Result<(), CliError> {
    let supervisor = match (i.supervisor_pid, i.dry_run, i.idempotent_replay) {
        (Some(pid), _, _) => SupervisorField::Pid(pid),
        (None, Some(true), _) => SupervisorField::Note("not-spawned-dry-run"),
        (None, _, Some(true)) => SupervisorField::Note("recorded-on-prior-run"),
        // Child-spawn: parent supervisor handles supervisor creation.
        (None, _, _) => SupervisorField::Note("delegated-to-parent-supervisor"),
    };
    let attach = if i.dry_run == Some(true) {
        super::attach::Attachment::not_created()
    } else {
        let paths = taskfleet_core::RunPaths::new(&i.dir, i.run_id).map_err(from_core)?;
        super::attach::read(&paths)?
    };
    let payload = CreatedPayload {
        attach,
        run_id: i.run_id,
        dir: i.dir,
        supervisor,
        kind: i.kind.into(),
        lifecycle: i.lifecycle.into(),
        parent_run_id: i.parent_run_id,
        parent_node_id: i.parent_node_id,
        predecessor_run_id: i.predecessor_run_id,
        node_id: i.node_id,
        tmux_window: i.spawn.map(|s| s.tmux_window.as_str()),
        worktree_path: i.spawn.map(|s| s.worktree_path.as_str()),
        branch: i.spawn.map(|s| s.branch.as_str()),
        idempotent_replay: i.idempotent_replay,
        dry_run: i.dry_run,
        selection: i.selection.map_or(
            SelectionView::Legacy("legacy-unrecorded"),
            SelectionView::Recorded,
        ),
    };
    match i.spec.format {
        OutputFormat::Json | OutputFormat::Jsonl => {
            output::emit_envelope(&payload, i.spec, i.warnings)?;
        }
        OutputFormat::Text => {
            println!("run-id: {}", payload.run_id);
            if let Some(command) = &payload.attach.command {
                println!("attach: {command} (recorded; run outside tmux)");
            } else {
                println!(
                    "attach: unavailable ({})",
                    payload.attach.reason.unwrap_or("unknown")
                );
            }
            println!("dir:    {}", payload.dir);
            println!("kind:   {}", kind_kebab(i.kind));
            if let Some(predecessor) = payload.predecessor_run_id {
                println!("predecessor: {predecessor}");
            }
            match &payload.selection {
                SelectionView::Recorded(selection) => {
                    println!(
                        "profile: {} (source {}, {})",
                        selection.profile, selection.selection_source, selection.interaction
                    );
                    if let Some(requested) = selection.requested_harness.as_deref() {
                        println!("requested-harness: {requested}");
                    }
                    println!(
                        "agent:   candidate {} / {}",
                        selection.selected.candidate_index, selection.selected.harness
                    );
                    for skipped in &selection.fallback {
                        println!(
                            "skipped: candidate {} / {} — {}",
                            skipped.candidate_index, skipped.harness, skipped.reason
                        );
                    }
                }
                SelectionView::Legacy(value) => println!("profile: {value}"),
            }
            match &payload.supervisor {
                SupervisorField::Pid(p) => println!("status: running  (supervisor pid {p})"),
                SupervisorField::Note(n) => println!("status: pending  (supervisor: {n})"),
            }
            if let Some(b) = payload.branch {
                println!("branch: {b}");
            }
            if let Some(w) = payload.worktree_path {
                println!("path:   {w}");
            }
            if let Some(t) = payload.tmux_window {
                println!("tmux:   {t}");
            }
            if let (Some(p), Some(n)) = (payload.parent_run_id, payload.parent_node_id) {
                println!("parent: {p}/{n}");
            }
            if payload.idempotent_replay == Some(true) {
                println!("note:   returned from idempotency-key cache");
            }
            if payload.dry_run == Some(true) {
                println!("note:   --dry-run (no filesystem changes)");
            }
            output::emit_text_warnings(i.warnings);
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn branch_name(kind: Kind, run_id: &str, title: &str) -> String {
        derive_branch_name(kind, &parse_run_id(run_id).unwrap(), title)
    }

    #[test]
    fn supervisor_boot_failure_leaves_pending_merge_for_recovery() {
        use taskfleet_core::{
            append_and_apply_event, read_manifest, read_node_opt, ReportOrigin, Status,
        };

        let tmp = tempfile::TempDir::new().unwrap();
        let paths =
            taskfleet_core::RunPaths::new(tmp.path().to_path_buf(), "01jxsnap000000000000000000")
                .unwrap();
        let nid = parse_node_id("n-0001").unwrap();
        append_and_apply_event(
            &paths,
            "run.created",
            None,
            None,
            json!({"kind":"spinoff","lifecycle":"autonomous","title":"boot failed"}),
        )
        .unwrap();
        append_and_apply_event(
            &paths,
            "node.created",
            Some(&nid),
            None,
            json!({"kind":"spinoff","branch":"wt/example"}),
        )
        .unwrap();
        append_and_apply_event(&paths, "merge.started", Some(&nid), None,
            json!({"op_id":"fixture","source_branch":"main","worker_branch":"wt/example",
                "expected_source_oid":"a".repeat(40),"worker_oid":"b".repeat(40),"started_at":Timestamp::now()})).unwrap();

        assert_eq!(
            record_supervisor_boot_failure(&paths, "fixture")
                .unwrap_err()
                .code,
            "merge_in_progress"
        );
        assert_eq!(
            read_node_opt(&paths, &nid)
                .unwrap()
                .unwrap()
                .pending_merge
                .unwrap()
                .op_id,
            "fixture"
        );
        assert!(!read_manifest(&paths).unwrap().status.is_terminal());

        append_and_apply_event(
            &paths,
            "merge.aborted",
            Some(&nid),
            None,
            json!({"op_id":"fixture"}),
        )
        .unwrap();
        assert_eq!(
            record_supervisor_boot_failure(&paths, "fixture").unwrap(),
            Status::Failed
        );
        let node = read_node_opt(&paths, &nid).unwrap().unwrap();
        assert_eq!(node.status, Status::Failed);
        assert_eq!(
            ReportOrigin::from_report(&node.last_report.unwrap()),
            Some(ReportOrigin::Supervisor)
        );
    }

    #[test]
    fn dead_creator_reservation_is_reclaimable_without_waiting() {
        let root = tempfile::TempDir::new().unwrap();
        let started = Timestamp::now();
        let record = idempotency::ReservationRecord::new(
            "01jxsnap000000000000000000",
            idempotency::CreatorLease {
                pid: 42,
                pid_start_secs: Some(100),
                started_at: started,
                materializer_lease_path: None,
            },
        );
        assert_eq!(
            classify_existing_reservation_with(root.path(), &record, started, |pid, start| {
                assert_eq!((pid, start), (42, Some(100)));
                false
            })
            .unwrap(),
            ExistingReservation::CreatorDead
        );
    }

    #[test]
    fn live_creator_reservation_is_never_reclaimed() {
        let root = tempfile::TempDir::new().unwrap();
        let started = Timestamp::now();
        let record = idempotency::ReservationRecord::new(
            "01jxsnap000000000000000000",
            idempotency::CreatorLease {
                pid: 42,
                pid_start_secs: Some(100),
                started_at: started,
                materializer_lease_path: None,
            },
        );
        assert_eq!(
            classify_existing_reservation_with(root.path(), &record, started, |_, _| true).unwrap(),
            ExistingReservation::CreatorLive
        );
    }

    #[test]
    fn stale_live_pid_without_start_identity_fails_closed() {
        let root = tempfile::TempDir::new().unwrap();
        let started = Timestamp::now() - SignedDuration::from_mins(31);
        let record = idempotency::ReservationRecord::new(
            "01jxsnap000000000000000000",
            idempotency::CreatorLease {
                pid: 42,
                pid_start_secs: None,
                started_at: started,
                materializer_lease_path: None,
            },
        );
        assert_eq!(
            classify_existing_reservation_with(root.path(), &record, Timestamp::now(), |_, _| true)
                .unwrap(),
            ExistingReservation::Unverifiable
        );
    }

    #[test]
    fn published_reservation_replays_even_when_creator_is_dead() {
        let root = tempfile::TempDir::new().unwrap();
        let started = Timestamp::now();
        let record = idempotency::ReservationRecord::new(
            "01jxsnap000000000000000000",
            idempotency::CreatorLease {
                pid: 42,
                pid_start_secs: Some(100),
                started_at: started,
                materializer_lease_path: None,
            },
        );
        let dir = root.path().join("runs").join(&record.run_id);
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("manifest.json"), "published").unwrap();
        assert_eq!(
            classify_existing_reservation_with(root.path(), &record, started, |_, _| {
                panic!("published state must win before liveness probe")
            })
            .unwrap(),
            ExistingReservation::Published(dir)
        );
    }

    #[test]
    fn child_edge_repair_recognizes_legacy_unkeyed_event() {
        let tmp = tempfile::TempDir::new().unwrap();
        let run_id = "01jxsnap000000000000000000";
        let dir = tmp.path().join(run_id);
        std::fs::create_dir_all(&dir).unwrap();
        let paths = taskfleet_core::RunPaths::new(dir, run_id).unwrap();
        let node = parse_node_id("n-0001").unwrap();
        taskfleet_core::append_and_apply_event(
            &paths,
            "run.created",
            None,
            None,
            json!({"kind":"spinoff","lifecycle":"autonomous","title":"parent"}),
        )
        .unwrap();
        taskfleet_core::append_and_apply_event(
            &paths,
            "node.created",
            Some(&node),
            None,
            json!({"kind":"spinoff"}),
        )
        .unwrap();
        let child_id = "01jxsnap000000000000000001";
        let data = json!({
            "child_run_id": child_id,
            "child_node_id": "n-0001",
            "child_kind": "spinoff",
            "child_title": "child"
        });
        taskfleet_core::append_and_apply_event(
            &paths,
            "child.spawned",
            Some(&node),
            None,
            data.clone(),
        )
        .unwrap();

        append_child_spawned_if_missing(
            &paths,
            &node,
            child_id,
            &format!("child-spawned:{child_id}"),
            data,
        )
        .unwrap();
        let events = taskfleet_core::read_all_events(&paths.events()).unwrap();
        assert_eq!(
            events.iter().filter(|e| e.kind == "child.spawned").count(),
            1
        );
    }

    #[test]
    fn derive_branch_basic() {
        let b = branch_name(
            Kind::Spinoff,
            "01jx1ns7h8aaaaa9bbbbbbbbbb",
            "Login redirect bug",
        );
        assert_eq!(b, "wt/bbbbbbbbbb-login-redirect-bug");
    }

    #[test]
    fn derive_branch_uses_entropy_for_same_millisecond_and_retained_slug() {
        let timestamp = "01jx1ns7h8";
        let first = format!("{timestamp}0000000000000000");
        let second = format!("{timestamp}0000000000000001");
        let shared_prefix = "same normalized title ".repeat(4);
        let first_title = format!("{shared_prefix}first tail");
        let second_title = format!("{shared_prefix}second tail");

        let first_branch = branch_name(Kind::Spinoff, &first, &first_title);
        let second_branch = branch_name(Kind::Spinoff, &second, &second_title);

        assert_ne!(first_branch, second_branch);
        assert_eq!(first_branch.len(), MAX_WORKMUX_WINDOW_NAME_BYTES);
        assert_eq!(second_branch.len(), MAX_WORKMUX_WINDOW_NAME_BYTES);
        assert_eq!(
            first_branch,
            "wt/0000000000-same-normalized-title-same-normalize"
        );
        assert_eq!(
            second_branch,
            "wt/0000000001-same-normalized-title-same-normalize"
        );
    }

    #[test]
    fn derive_branch_uses_the_ulid_randomness_suffix_not_a_resolvable_prefix() {
        let run_id = "01jx1ns7h8aaaaa9bbbbbbbbbb";
        let branch = branch_name(Kind::Spinoff, run_id, "t");
        let display_id = branch
            .strip_prefix("wt/")
            .unwrap()
            .split('-')
            .next()
            .unwrap();

        assert_eq!(display_id, &run_id[RunId::LEN - BRANCH_DISPLAY_ID_CHARS..]);
        assert!(!run_id.starts_with(display_id));
    }

    #[test]
    fn derive_branch_empty_title_uses_kind() {
        let b = branch_name(Kind::Research, "01jx1234567890abcde1234567", "   !!!  ");
        assert!(b.ends_with("research"));
    }

    #[test]
    fn derive_branch_caps_the_flat_workmux_window_name_at_exact_boundary() {
        let run_id = "01jx1ns7h8aaaaa9bbbbbbbbbb";
        let at_limit = "x".repeat(36);
        let over_limit = format!("{at_limit}y");
        let expected = format!("wt/bbbbbbbbbb-{at_limit}");

        assert_eq!(branch_name(Kind::Spinoff, run_id, &at_limit), expected);
        assert_eq!(expected.len(), MAX_WORKMUX_WINDOW_NAME_BYTES);
        assert_eq!(
            branch_name(Kind::Spinoff, run_id, &over_limit),
            expected,
            "one byte over the workmux limit must derive the same bounded name"
        );
    }

    #[test]
    fn derive_branch_normalizes_unicode_whitespace_and_quotes_before_bounding() {
        let b = branch_name(
            Kind::Spinoff,
            "01jx1ns7h8aaaaa9bbbbbbbbbb",
            "  Café \"quoted\"  and ‘spaced’  ",
        );
        assert_eq!(b, "wt/bbbbbbbbbb-caf-quoted-and-spaced");
        assert!(b.is_ascii());
        assert!(!b.contains(char::is_whitespace));
        assert!(!b.contains(['\'', '\"']));
    }

    #[test]
    fn derive_branch_drops_a_separator_at_the_truncation_boundary() {
        let title = format!("{} y", "x".repeat(35));
        let branch = branch_name(Kind::Spinoff, "01jx1ns7h8aaaaa9bbbbbbbbbb", &title);

        assert_eq!(branch, format!("wt/bbbbbbbbbb-{}", "x".repeat(35)));
        assert_eq!(branch.len(), MAX_WORKMUX_WINDOW_NAME_BYTES - 1);
        assert!(!branch.ends_with('-'));
    }

    #[test]
    fn missing_task_and_prompt_file_errors() {
        let e = resolve_prompt_source(None, None).unwrap_err();
        assert_eq!(e.code, "missing-task-or-prompt-file");
    }

    #[test]
    fn task_and_prompt_file_conflict() {
        let e = resolve_prompt_source(Some("x"), Some("/tmp/p.md")).unwrap_err();
        assert_eq!(e.code, "invalid_arguments");
    }

    #[test]
    fn empty_task_rejected() {
        let e = resolve_prompt_source(Some("   "), None).unwrap_err();
        assert_eq!(e.code, "invalid_value");
    }

    #[test]
    fn resolve_prompt_file_task_with_preamble_prepends() {
        let dir = tempfile::TempDir::new().unwrap();
        let preamble = crate::harness::prompt::worker_prompt_preamble(
            "pi",
            Kind::Research,
            "01JXRUNID000",
            crate::harness::prompt::Decider::Parent,
        );
        let p = write_worker_prompt(
            dir.path(),
            "research WAL implementations",
            "research WAL implementations",
            &preamble,
        )
        .unwrap();
        let body = std::fs::read_to_string(p).unwrap();
        // Common run context leads, then the harness shim, then the brief.
        assert!(body.starts_with("# Taskfleet run context"));
        assert!(body.contains("# Operating note — pi research worker"));
        assert!(body.contains("taskfleet run merge 01JXRUNID000"));
        assert!(body.trim_end().ends_with("research WAL implementations"));
    }

    #[test]
    fn resolve_prompt_file_with_preamble_never_mutates_caller_file() {
        // With a preamble, a --prompt-file is read and the derived prompt is
        // written into the run dir — the caller's file stays untouched.
        let dir = tempfile::TempDir::new().unwrap();
        let caller = dir.path().join("caller-prompt.md");
        std::fs::write(&caller, "caller-owned brief").unwrap();
        let preamble = crate::harness::prompt::worker_prompt_preamble(
            "pi",
            Kind::Research,
            "01JXRUNID000",
            crate::harness::prompt::Decider::Parent,
        );
        let brief = resolve_prompt_source(None, caller.to_str()).unwrap();
        std::fs::rename(&caller, caller.with_extension("moved")).unwrap();
        let p = write_worker_prompt(dir.path(), &brief, &brief, &preamble).unwrap();
        assert_ne!(
            p, caller,
            "derived prompt must be a new file in the run dir"
        );
        assert_eq!(
            std::fs::read_to_string(caller.with_extension("moved")).unwrap(),
            "caller-owned brief"
        );
        let body = std::fs::read_to_string(p).unwrap();
        assert!(body.starts_with("# Taskfleet run context"));
        assert!(body.contains("# Operating note — pi research worker"));
        assert!(body.trim_end().ends_with("caller-owned brief"));
    }

    #[test]
    fn parent_session_defaults_and_precedence() {
        assert_eq!(
            resolve_parent_session(false, None, Lifecycle::Interactive, Some("agents")).unwrap(),
            None
        );
        assert_eq!(
            resolve_parent_session(false, None, Lifecycle::Autonomous, Some("agents"))
                .unwrap()
                .as_deref(),
            Some("agents")
        );
        assert_eq!(
            resolve_parent_session(true, None, Lifecycle::Autonomous, Some("agents"))
                .unwrap()
                .as_deref(),
            Some(DEFAULT_HEADLESS_SESSION)
        );
        assert_eq!(
            resolve_parent_session(
                false,
                Some("explicit"),
                Lifecycle::Autonomous,
                Some("agents")
            )
            .unwrap()
            .as_deref(),
            Some("explicit")
        );
    }

    #[test]
    fn headless_yields_default_session() {
        assert_eq!(
            resolve_parent_session(true, None, Lifecycle::Interactive, None)
                .unwrap()
                .as_deref(),
            Some("headless")
        );
    }

    #[test]
    fn explicit_tmux_session_wins_and_implies_headless() {
        // Explicit name overrides the default even with --headless unset.
        assert_eq!(
            resolve_parent_session(false, Some("campaign"), Lifecycle::Interactive, None)
                .unwrap()
                .as_deref(),
            Some("campaign")
        );
        assert_eq!(
            resolve_parent_session(true, Some("campaign"), Lifecycle::Interactive, None)
                .unwrap()
                .as_deref(),
            Some("campaign")
        );
    }

    #[test]
    fn tmux_session_trimmed() {
        assert_eq!(
            resolve_parent_session(false, Some("  bg  "), Lifecycle::Interactive, None)
                .unwrap()
                .as_deref(),
            Some("bg")
        );
    }

    #[test]
    fn empty_tmux_session_rejected() {
        let e =
            resolve_parent_session(false, Some("   "), Lifecycle::Interactive, None).unwrap_err();
        assert_eq!(e.code, "invalid_value");
    }

    #[test]
    fn tmux_session_with_separator_rejected() {
        for bad in ["a:b", "a.b", "a b"] {
            let e =
                resolve_parent_session(false, Some(bad), Lifecycle::Interactive, None).unwrap_err();
            assert_eq!(e.code, "invalid_value", "expected reject for {bad:?}");
        }
    }
}
