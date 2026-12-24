//! Person-owned native sessions use the attempt owner, never the worker's Git or
//! completion path. All control comparisons and intent writes share the run lock.

use std::fs::File;
use std::os::fd::AsRawFd;
use std::path::Path;
use std::time::{Duration, Instant};

use serde_json::json;
use uuid::Uuid;

use taskfleet_core::conversation::{
    BorrowedWorkspace, Change, Conversation, NativeBinding, Phase, Target as Revision, Transition,
};
use taskfleet_core::structured::delivery::Phase as DeliveryPhase;
use taskfleet_core::structured::delivery::Target;
use taskfleet_core::structured::{
    AttemptCandidate, AttemptChange, AttemptEpoch, AttemptTransition, StructuredAttempt,
    WorkerTransport, ATTEMPT_TRANSITION,
};
use taskfleet_core::{
    AgentSelection, LockedRun, Manifest, RunLock, RunPaths, SelectedAgentCandidate,
};

use super::expected_launch::{require_match, ExpectedLaunch};
use super::{
    acp, admission, append, codex, error, exact, from_core, home_digest, locked, locked_inner,
    manager, node_id, outbox, pi, read_state, request_launch, supervisor_spawn, tick, transition,
    writer_fence, State, POLL,
};
use crate::config::{Config, ConversationPolicy, ProfileResidency};
use crate::error::CliError;
use crate::idempotency::{self, CreatorLease, MaterializerLease, Reservation, ReservationRecord};
use crate::output::{self, OutputFormat, OutputSpec};

fn emit(value: &serde_json::Value, spec: &OutputSpec, warnings: &[String]) -> Result<(), CliError> {
    if spec.format == OutputFormat::Text {
        println!("{}", serde_json::to_string_pretty(value).map_err(error)?);
        output::emit_text_warnings(warnings);
        Ok(())
    } else {
        output::emit_envelope(value, spec, warnings)
    }
}

const CONTRACT_VERSION: u32 = 2;

fn require_private_stdout(spec: &OutputSpec) -> Result<(), CliError> {
    if spec.file.is_some() {
        return Err(CliError::user(
            "private_conversation_stdout_only",
            "read the private conversation response on stdout",
        ));
    }
    Ok(())
}

fn checkout_mismatch() -> CliError {
    CliError::user(
        "expected_checkout_mismatch",
        "the captured launch directory is not the independently approved checkout",
    )
}

fn denied(reason: &'static str) -> CliError {
    CliError::user("conversation_policy_denied", reason)
}

fn profile<'a>(
    config: &'a Config,
    name: &str,
) -> Result<(AgentSelection, &'a ConversationPolicy), CliError> {
    let (Some(p), Some(policy)) = (config.profiles.get(name), config.conversation.get(name)) else {
        return Err(denied("profile has no approved manual conversation route"));
    };
    if !(1..=86400).contains(&policy.idle_seconds) {
        return Err(denied("conversation idle_seconds must be in 1..=86400"));
    }
    let [candidate] = p.agents.as_slice() else {
        return Err(denied(
            "conversation profile must have exactly one native candidate",
        ));
    };
    let route = match candidate.harness.as_str() {
        "pi" => {
            policy.codex_home.is_none()
                && policy.agy_home.is_none()
                && candidate.command.get(4) == Some(&policy.manual_model)
        }
        "codex" => {
            policy.agy_home.is_none()
                && policy
                    .codex_home
                    .as_deref()
                    .is_some_and(|s| Path::new(s).is_absolute())
                && candidate.command.len() == 1
                && Path::new(&candidate.command[0]).is_absolute()
                && candidate.telemetry.is_none()
                && codex::model_name(&policy.manual_model)
        }
        "agy" => {
            policy.private_owner_only
                && policy.codex_home.is_none()
                && policy
                    .agy_home
                    .as_deref()
                    .is_some_and(|s| Path::new(s).is_absolute())
                && policy.manual_model == "native-default"
                && candidate.command.len() == 1
                && Path::new(&candidate.command[0]).is_absolute()
                && candidate.telemetry.is_none()
        }
        _ => false,
    };
    if p.residency != ProfileResidency::Local
        || p.transport != WorkerTransport::Structured
        || !route
    {
        return Err(denied(
            "profile must explicitly authorize the selected local structured native model",
        ));
    }
    Ok((
        AgentSelection {
            schema_version: 1,
            profile: name.into(),
            selection_source: "cli".into(),
            interaction: "explicit-interactive".into(),
            capability: p.capability.as_str().into(),
            residency: p.residency.as_str().into(),
            requested_harness: None,
            model_fallback: None,
            selected: SelectedAgentCandidate {
                candidate_index: 0,
                harness: candidate.harness.clone(),
                command: candidate.command.clone(),
                telemetry: None,
            },
            fallback: vec![],
        },
        policy,
    ))
}

pub(super) fn policy(m: &Manifest, c: &AttemptCandidate) -> Result<Duration, CliError> {
    let selection = m
        .agent_selection
        .as_ref()
        .ok_or_else(|| denied("missing recorded conversation profile"))?;
    let config = Config::load()?;
    let (current, policy) = profile(&config, &selection.profile)?;
    if pi::expected(c) {
        if current.selected.harness != c.harness {
            require_match(vec!["harness"])?;
        }
        let proposed = pi::describe_conversation(&config.profiles[&selection.profile].agents[0])?;
        require_match(
            ExpectedLaunch::from_pi(&selection.profile, c)
                .differences(&ExpectedLaunch::from_pi(&current.profile, &proposed)),
        )?;
    }
    if current != *selection {
        return Err(denied("recorded conversation profile changed"));
    }
    if codex::conversation(c) {
        if policy.manual_model != c.model
            || policy.codex_home.as_deref() != Some(&c.settings_sources[0])
            || !codex::input_qualified(c)
        {
            return Err(denied(
                "recorded Codex conversation route is unavailable or changed",
            ));
        }
        codex::native_home(c)?;
    } else if acp::recorded(c) {
        if !acp::allowed(c)
            || policy.agy_home.as_deref() != Some(&c.settings_sources[0])
            || current.selected.command.first() != Some(&c.executable)
        {
            return Err(denied(
                "recorded ACP conversation route is unavailable or changed",
            ));
        }
        acp::native_home(c)?;
    }
    Ok(Duration::from_secs(u64::from(policy.idle_seconds)))
}

pub(super) fn recorded(c: &AttemptCandidate) -> bool {
    pi::conversation(c) || codex::conversation(c) || acp::recorded(c)
}

/// Sanitized supervisor-exit evidence, scoped to the epoch it tried to
/// launch. It diagnoses refusal, never authorizes or replaces the invocation.
#[derive(serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct StartupRefusal {
    pub(super) epoch: AttemptEpoch,
    pub(super) reason: StartupRefusalReason,
}

#[derive(Clone, Copy, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub(super) enum StartupRefusalReason {
    ConversationPolicyDenied,
    NativeLaunchPinUnverified,
    ExpectedCheckoutMismatch,
    NativeManagerUnavailable,
}

impl StartupRefusalReason {
    fn code(self) -> &'static str {
        match self {
            Self::ConversationPolicyDenied => "conversation_policy_denied",
            Self::NativeLaunchPinUnverified => "native_launch_pin_unverified",
            Self::ExpectedCheckoutMismatch => "expected_checkout_mismatch",
            Self::NativeManagerUnavailable => "native_manager_unavailable",
        }
    }
}

pub(super) fn with_startup_refusal(
    a: &StructuredAttempt,
    mut err: CliError,
    reason: StartupRefusalReason,
) -> CliError {
    if pi::checkout_reviewed(&a.candidate) {
        let mut details = err
            .details
            .take()
            .map_or_else(|| json!({}), |details| *details);
        details["startup_refusal"] = json!(StartupRefusal {
            epoch: a.epoch.clone(),
            reason
        });
        err = err.with_details(details);
    }
    err
}

pub(super) fn launch_checks(s: &State, a: &StructuredAttempt) -> Result<(), CliError> {
    use StartupRefusalReason::{
        ConversationPolicyDenied, ExpectedCheckoutMismatch, NativeLaunchPinUnverified,
    };
    policy(&s.manifest, &a.candidate)
        .map_err(|e| with_startup_refusal(a, e, ConversationPolicyDenied))?;
    if pi::checkout_reviewed(&a.candidate) {
        s.chat()
            .ok_or_else(|| error("no borrowed checkout"))?
            .workspace
            .verify()
            .map_err(|_| with_startup_refusal(a, checkout_mismatch(), ExpectedCheckoutMismatch))?;
    }
    verify_release(&a.candidate).map_err(|e| with_startup_refusal(a, e, NativeLaunchPinUnverified))
}

pub(super) fn verify_release(c: &AttemptCandidate) -> Result<(), CliError> {
    if codex::conversation(c) {
        codex::verify_conversation(c)
    } else if acp::recorded(c) {
        acp::verify_release(c)
    } else {
        pi::verify_release(c)
    }
}

fn candidate(config: &Config, name: &str) -> Result<AttemptCandidate, CliError> {
    let (selection, policy) = profile(config, name)?;
    if let Some(home) = policy.codex_home.as_deref() {
        let c = codex::conversation_candidate(
            &selection.selected.command[0],
            home,
            &policy.manual_model,
        )?;
        codex::qualify_conversation(c)
    } else if let Some(home) = policy.agy_home.as_deref() {
        require_person(Some("person"))?;
        acp::qualify(acp::candidate(&selection.selected.command[0], home)?)
    } else {
        pi::qualify_conversation(&config.profiles[name].agents[0])
    }
}

pub(crate) fn create(args: &crate::run::create::Args<'_>) -> Result<(), CliError> {
    if !args.interactive
        || args.agent_owner != taskfleet_core::schema::AgentOwner::Taskfleet
        || args.skip_materialize
        || args.source_repo.is_some()
        || args.source_branch.is_some()
        || args.task.is_some()
        || args.prompt_file.is_some()
        || args.layout.is_some()
        || args.worker_launch.is_some()
        || args.no_hooks
        || args.headless
        || args.tmux_session.is_some()
        || args.parent_run_id.is_some()
        || args.parent_node_id.is_some()
        || args.harness.is_some()
        || args.model_fallback.is_some()
        || args.pi_trust_default.is_some()
        || args.notify.is_some()
        || args.resident
        || args.name.is_some()
        || args.idle_expiry.is_some()
    {
        return Err(CliError::user("invalid_conversation_create", "conversation requires --interactive and an explicit profile, without worker, Git, parent, resident or placement options"));
    }
    let name = args
        .profile
        .as_deref()
        .ok_or_else(|| denied("specify --profile explicitly"))?;
    let key = args
        .idempotency_key
        .as_deref()
        .filter(|s| !s.trim().is_empty() && s.len() <= 256 && !s.chars().any(char::is_control))
        .ok_or_else(|| {
            CliError::user(
                "invalid_delivery_key",
                "conversation create requires a nonblank --idempotency-key of at most 256 bytes",
            )
        })?;
    let raw_title = args
        .title
        .as_deref()
        .ok_or_else(|| CliError::user("missing_required_flag", "missing required --title"))?;
    let title = crate::run::require_nonempty(raw_title, "title")?;
    let expected = args
        .expected_launch
        .as_deref()
        .map(ExpectedLaunch::parse)
        .transpose()?;
    let checkout = args
        .expected_checkout
        .as_deref()
        .map(|raw| {
            require_private_stdout(args.spec)?;
            serde_json::from_str::<BorrowedWorkspace>(raw).map_err(|_| {
                CliError::user(
                    "invalid_expected_checkout",
                    "expected the complete canonical checkout identity",
                )
            })
        })
        .transpose()?;
    let route = if let Some(checkout) = checkout.as_ref() {
        CreateRoute::Reviewed {
            launch: expected
                .as_ref()
                .ok_or_else(|| denied("expected checkout requires a reviewed Pi launch"))?,
            checkout,
            recover: args.recover_reservation,
        }
    } else {
        CreateRoute::Manual(expected.as_ref())
    };
    create_run(
        name,
        key,
        &title,
        route,
        args.dry_run,
        args.spec,
        args.warnings,
    )
}

#[derive(serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct Import {
    schema_version: u32,
    conversation_id: String,
    owner_uid: u32,
    native_session_id: String,
    drained: bool,
}

pub(crate) fn adopt(
    profile: &str,
    file: &Path,
    origin: &str,
    spec: &OutputSpec,
    warnings: &[String],
) -> Result<(), CliError> {
    require_person(Some(origin))?;
    let bytes = super::parent::read_private_input(file, 4096)?;
    let invalid = || {
        CliError::user("invalid_conversation_import", "expected a v1 private binding with owner UID, drained writer, conversation ID and native session ID")
    };
    let import: Import = serde_json::from_slice(&bytes).map_err(|_| invalid())?;
    let label =
        |s: &str| !s.trim().is_empty() && s.len() <= 256 && !s.chars().any(char::is_control);
    if import.schema_version != 1
        || import.owner_uid != unsafe { libc::geteuid() }
        || !import.drained
        || !label(&import.conversation_id)
        || !label(&import.native_session_id)
    {
        return Err(invalid());
    }
    create_run(
        profile,
        &import.conversation_id,
        "Imported Antigravity conversation",
        CreateRoute::Import(&import.native_session_id),
        false,
        spec,
        warnings,
    )
}

#[derive(Clone, Copy)]
enum CreateRoute<'a> {
    Manual(Option<&'a ExpectedLaunch>),
    Reviewed {
        launch: &'a ExpectedLaunch,
        checkout: &'a BorrowedWorkspace,
        recover: bool,
    },
    Import(&'a str),
}

fn prepare_candidate(
    config: &Config,
    name: &str,
    route: CreateRoute<'_>,
) -> Result<(AgentSelection, AttemptCandidate), CliError> {
    let (selection, _) = profile(config, name)?;
    let selected = match route {
        CreateRoute::Import(_) if selection.selected.harness != "agy" => {
            return Err(denied(
                "only a private Antigravity profile can adopt a drained ACP binding",
            ));
        }
        CreateRoute::Manual(Some(expected))
        | CreateRoute::Reviewed {
            launch: expected, ..
        } => {
            if selection.selected.harness != "pi" {
                return Err(CliError::user(
                    "expected_launch_unsupported",
                    "--expected-launch requires a manual Pi conversation",
                ));
            }
            let mut selected = pi::describe_conversation(&config.profiles[name].agents[0])?;
            require_match(expected.differences(&ExpectedLaunch::from_pi(name, &selected)))?;
            pi::bind_expected(&mut selected, matches!(route, CreateRoute::Reviewed { .. }));
            pi::verify_release(&selected)?;
            selected
        }
        _ => candidate(config, name)?,
    };
    Ok((selection, selected))
}

fn create_run(
    name: &str,
    key: &str,
    title: &str,
    route: CreateRoute<'_>,
    dry_run: bool,
    spec: &OutputSpec,
    warnings: &[String],
) -> Result<(), CliError> {
    let capture = || {
        let opened = File::open(".").map_err(error)?;
        let workspace = BorrowedWorkspace::capture(&std::env::current_dir().map_err(error)?)
            .map_err(from_core)?;
        workspace.verify_opened(&opened).map_err(from_core)?;
        Ok::<_, CliError>(workspace)
    };
    let workspace = if let CreateRoute::Reviewed { checkout, .. } = route {
        capture()
            .ok()
            .filter(|actual| actual == checkout)
            .ok_or_else(checkout_mismatch)?
    } else {
        capture()?
    };
    let root = crate::home::root_dir()?;
    if !(dry_run
        || crate::store::active().is_some_and(|stores| {
            stores.native_selected() && stores.root(crate::store::Owner::Native) == root
        }))
    {
        return Err(CliError::user(
            "conversation_requires_isolated_store",
            "activate the isolated format-5 writer before creating a conversation",
        ));
    }
    let view = |paths: &RunPaths, phase, replay| {
        let mut data = json!({"run_id": paths.run_id, "dir": paths.root, "kind": "conversation", "lifecycle": "interactive", "transport": "structured", "node_id": node_id(), "phase": phase, "idempotent_replay": replay});
        if matches!(route, CreateRoute::Reviewed { .. }) {
            data["conversation_contract_version"] = json!(CONTRACT_VERSION);
            data["startup"] =
                super::parent::inspect(paths, |s| Ok(browser_view(paths, &s)["startup"].clone()))
                    .unwrap_or_else(
                        |_| json!({"phase":"uncertain","reason":"startup_status_unavailable"}),
                    );
        }
        emit(&data, spec, warnings)
    };
    if dry_run {
        let config = Config::load()?;
        prepare_candidate(&config, name, route)?;
        return emit(
            &json!({"kind":"conversation","profile":name,"workspace":workspace.cwd(),"dry_run":true}),
            spec,
            warnings,
        );
    }
    let admission = admission::admit(&root)?;
    writer_fence::preflight(&root)?;
    let (public, replay) = materialize(&root, name, key, title, route, &workspace, || {
        let selected = prepare_candidate(&Config::load()?, name, route)?;
        if !matches!(route, CreateRoute::Import(_)) {
            manager::preflight()?;
        }
        Ok(selected)
    })?;
    drop(admission);
    if !replay && matches!(route, CreateRoute::Reviewed { .. }) {
        super::direct::crash_at("conversation-published");
    }
    let phase = if !replay
        && matches!(
            supervisor_spawn::spawn_for_run(&public, public.run_id.as_str()),
            Ok(supervisor_spawn::SupervisorSpawn::Confirmed { .. })
        ) {
        "supervisor-confirmed"
    } else {
        "published"
    };
    view(&public, phase, replay)
}

// Claim before publication; only published records may launch a supervisor.
// A same-key retry returns that record, not another native load or writer.
fn materialize(
    root: &Path,
    name: &str,
    key: &str,
    title: &str,
    route: CreateRoute<'_>,
    workspace: &BorrowedWorkspace,
    prepare: impl FnOnce() -> Result<(AgentSelection, AttemptCandidate), CliError>,
) -> Result<(RunPaths, bool), CliError> {
    let import = match route {
        CreateRoute::Import(session) => Some(session),
        _ => None,
    };
    let paths = |id: &str| crate::run::run_paths_exact(root, &id.parse().map_err(error)?);
    let mut prepare = Some(prepare);
    let mut prepare = || prepare.take().expect("prepare called once")();
    let prepared = import.map(|_| prepare()).transpose()?;
    let imported_binding = import
        .zip(prepared.as_ref())
        .map(|(session, (_, candidate))| acp::binding(candidate, session))
        .transpose()?;
    let keys = root.join(if import.is_some() {
        ".conversation-import-keys"
    } else {
        ".conversation-keys"
    });
    writer_fence::open_directory(&keys, 2, true).map_err(error)?;
    let secret = outbox::create_shared_secret(&keys)?;
    let sig = if let (Some(binding), Some(route)) = (&imported_binding, &prepared) {
        outbox::mac(
            &secret,
            &("conversation-import-v1", name, binding, route, workspace),
        )?
    } else if let CreateRoute::Reviewed { launch, .. } = route {
        outbox::mac(
            &secret,
            &(
                "conversation-create-reviewed-v2",
                name,
                title,
                workspace,
                launch,
            ),
        )?
    } else if let CreateRoute::Manual(Some(expected)) = route {
        outbox::mac(
            &secret,
            &(
                "conversation-create-expected-v1",
                name,
                title,
                workspace,
                expected,
            ),
        )?
    } else {
        outbox::mac(
            &secret,
            &("conversation-create-v1", name, &title, &workspace),
        )?
    };
    let validate = |prior: &ReservationRecord| -> Result<RunPaths, CliError> {
        if prior.structured_request.as_ref() != Some(&sig) {
            return Err(CliError::user(
                "idempotency_key_conflict",
                "conversation key already identifies another operation",
            ));
        }
        paths(&prior.run_id)
    };
    let pending = |paths: &RunPaths| {
        CliError::user(
            "conversation_reserved",
            format!(
                "conversation {} is reserved but unpublished; retry the same {} key",
                paths.run_id,
                if import.is_some() { "import" } else { "create" }
            ),
        )
        .with_details(json!({"phase":"reserved","run_id":paths.run_id}))
    };
    let recover = matches!(route, CreateRoute::Reviewed { recover: true, .. });
    if let Some(prior) = idempotency::lookup_in(&keys, None, None, key)? {
        let public = validate(&prior)?;
        if public.manifest().is_file() {
            return Ok((public, true));
        }
        let Some(recorded) = prior
            .creator
            .as_ref()
            .and_then(|c| c.materializer_lease_path.as_deref())
            .filter(|_| import.is_some() || recover)
        else {
            return Err(pending(&public));
        };
        let Some(_lease) = MaterializerLease::try_existing(root, &public.run_id, recorded)? else {
            return Err(pending(&public));
        };
        if public.manifest().is_file() {
            return Ok((public, true));
        }
        let prepared = prepared.map_or_else(prepare, Ok)?;
        if recover {
            workspace.verify().map_err(|_| checkout_mismatch())?;
        }
        return publish_record(
            root,
            public,
            title,
            workspace,
            prepared,
            imported_binding,
            true,
        );
    }
    if recover {
        return Err(CliError::user(
            "conversation_reservation_not_found",
            "no existing reservation matches this key",
        ));
    }
    let prepared = prepared.map_or_else(prepare, Ok)?;
    if matches!(route, CreateRoute::Reviewed { .. }) {
        workspace.verify().map_err(|_| checkout_mismatch())?;
    }
    prepared
        .0
        .validate_for(taskfleet_core::Kind::Conversation)
        .map_err(error)?;
    let proposed = taskfleet_core::new_run_id();
    let lease = MaterializerLease::acquire(root, &proposed)?;
    let mut record = ReservationRecord::new(
        &proposed,
        CreatorLease {
            pid: std::process::id(),
            pid_start_secs: crate::supervise::watchdog::pid_start_time(std::process::id()),
            started_at: jiff::Timestamp::now(),
            materializer_lease_path: Some(lease.path().display().to_string()),
        },
    );
    record.structured_request = Some(sig.clone());
    // A normal create must still validate before reserving its key.
    if let Reservation::AlreadyReserved(prior) =
        idempotency::reserve_in(&keys, None, None, key, &record)?
    {
        let public = validate(&prior)?;
        return if public.manifest().is_file() {
            Ok((public, true))
        } else {
            Err(pending(&public))
        };
    }
    if matches!(route, CreateRoute::Reviewed { .. }) {
        super::direct::crash_at("conversation-reserved");
    }
    publish_record(
        root,
        paths(&proposed)?,
        title,
        workspace,
        prepared,
        imported_binding,
        false,
    )
}

fn publish_record(
    root: &Path,
    public: RunPaths,
    title: &str,
    workspace: &BorrowedWorkspace,
    (selection, mut candidate): (AgentSelection, AttemptCandidate),
    imported_binding: Option<NativeBinding>,
    recover: bool,
) -> Result<(RunPaths, bool), CliError> {
    selection
        .validate_for(taskfleet_core::Kind::Conversation)
        .map_err(error)?;
    if let Some(binding) = &imported_binding {
        candidate
            .settings_sources
            .push(binding.session.session_id.clone());
    }
    let dir =
        taskfleet_core::runs_dir(&taskfleet_core::staging_dir(root)).join(public.run_id.as_str());
    if recover {
        // Under the original creator lease, an unpublished directory is
        // only disposable staging: it never hosted a child, native history
        // or prompt. Keep the reservation and native claim, not a new ID.
        if !public
            .root
            .symlink_metadata()
            .is_err_and(|e| e.kind() == std::io::ErrorKind::NotFound)
        {
            return Err(error(
                "cannot recover over a published conversation directory",
            ));
        }
        match dir.symlink_metadata() {
            Ok(_) => {
                writer_fence::open_directory(&dir, 4, false).map_err(error)?;
                std::fs::remove_dir_all(&dir).map_err(error)?;
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => (),
            Err(e) => return Err(error(e)),
        }
    }
    writer_fence::open_directory(&dir, 4, true).map_err(error)?;
    let stage = RunPaths::from_validated(&dir, public.run_id.clone()).map_err(from_core)?;
    if let Some(binding) = imported_binding {
        taskfleet_core::conversation::reserve_import(&stage, &binding).map_err(from_core)?;
    }
    let epoch = AttemptEpoch {
        state_home_digest: home_digest(root),
        run_id: public.run_id.clone(),
        node_id: node_id(),
        attempt: 0,
        generation: Uuid::new_v4(),
    };
    RunLock::with_lock(&stage, |w| {
        let append = |kind, node, data| taskfleet_core::append_and_apply_unlocked(w, &stage, kind, node, None, data);
        append("run.created", None, json!({"kind":"conversation","title":title,"transport":"structured","lifecycle":"interactive","no_parent":true,"borrowed_workspace":workspace,"agent_selection":selection,"harness":candidate.harness}))?;
        append("node.created", Some(&epoch.node_id), json!({"kind":"conversation"}))?;
        append(ATTEMPT_TRANSITION, Some(&epoch.node_id), json!(AttemptTransition { epoch: epoch.clone(), change: AttemptChange::Prepared { candidate } }))?;
        Ok(())
    }).map_err(from_core)?;
    outbox::initialize_empty(&stage)?;
    std::fs::rename(&dir, &public.root).map_err(error)?;
    for path in [&dir, &public.root] {
        File::open(path.parent().expect("run parent"))
            .and_then(|f| f.sync_all())
            .map_err(error)?;
    }
    Ok((public, false))
}

pub(super) fn state_change(
    paths: &RunPaths,
    w: &LockedRun<'_>,
    s: &State,
    change: Change,
) -> Result<(), CliError> {
    append(
        paths,
        w,
        taskfleet_core::conversation::EVENT,
        json!(Transition {
            target: revision(s)?,
            change
        }),
    )
}

pub(super) fn revision(s: &State) -> Result<Revision, CliError> {
    Ok(Revision {
        epoch: s.attempt()?.epoch.clone(),
        revision: s
            .chat()
            .ok_or_else(|| error("not a conversation"))?
            .revision,
    })
}

pub(super) fn compare(s: &State, expected: &Revision) -> Result<(), CliError> {
    if revision(s)? != *expected {
        return Err(CliError::user(
            "conversation_target_stale",
            "conversation changed; read run show again",
        ));
    }
    Ok(())
}

pub(crate) fn parse_target(raw: &str) -> Result<Revision, CliError> {
    serde_json::from_str(raw).map_err(|_| {
        CliError::user(
            "invalid_conversation_target",
            "pass the complete conversation target object from run show",
        )
    })
}

pub(super) fn activate(paths: &RunPaths, w: &LockedRun<'_>, s: &State) -> Result<(), CliError> {
    let a = s.attempt()?;
    let c = s.chat().ok_or_else(|| error("not a conversation"))?;
    let store = if codex::conversation(&a.candidate) {
        codex::native_home(&a.candidate)?
    } else {
        // Pi owns a distinct native file in this canonical state store.
        outbox::root(paths)
    };
    let session = a
        .session
        .as_ref()
        .ok_or_else(|| error("missing native session"))?;
    let binding = if acp::recorded(&a.candidate) {
        acp::binding(&a.candidate, &session.session_id)?
    } else {
        NativeBinding {
            harness: a.candidate.harness.clone(),
            store: store
                .to_str()
                .ok_or_else(|| error("invalid native store"))?
                .into(),
            session: session.clone(),
        }
    };
    match c.phase {
        Phase::Starting => state_change(paths, w, s, Change::Bind { binding }),
        Phase::Resuming { .. } => state_change(paths, w, s, Change::Ready { binding }),
        Phase::Idle => Ok(()), // a reattached supervisor can finish a missing authorization
        _ => Err(error("conversation cannot become ready in this phase")),
    }
}

pub(super) fn checked_cwd(c: &Conversation) -> Result<(), CliError> {
    let dir = writer_fence::open_directory(c.workspace.cwd(), 0, false).map_err(error)?;
    c.workspace.verify_opened(&dir).map_err(from_core)?;
    // held-exec is single threaded. Exec inherits the checked directory even
    // if the stored name is replaced between here and exec.
    if unsafe { libc::fchdir(dir.as_raw_fd()) } != 0 {
        return Err(error(std::io::Error::last_os_error()));
    }
    Ok(())
}

fn prepare_resume(paths: &RunPaths, w: &LockedRun<'_>, s: &State) -> Result<(), CliError> {
    let a = s.attempt()?;
    let Some(Phase::Resuming { generation }) = s.chat().map(|c| &c.phase) else {
        return Ok(());
    };
    if !a.contained || *generation == a.epoch.generation {
        return Ok(());
    }
    launch_checks(s, a)?;
    let mut epoch = a.epoch.clone();
    epoch.generation = *generation;
    epoch.attempt = epoch
        .attempt
        .checked_add(1)
        .ok_or_else(|| error("attempt limit reached"))?;
    transition(
        paths,
        w,
        &epoch,
        AttemptChange::Prepared {
            candidate: a.candidate.clone(),
        },
    )
}

fn prepare_resume_owned(paths: &RunPaths, w: &LockedRun<'_>, s: State) -> Result<(), CliError> {
    prepare_resume(paths, w, &s)
}

pub(crate) fn resume(
    run: &str,
    target: &str,
    spec: &OutputSpec,
    warnings: &[String],
) -> Result<(), CliError> {
    let paths = exact(run)?;
    let expected = parse_target(target)?;
    let admission = admission::admit(outbox::root(&paths))?;
    let (generation, checkout) = locked(&paths, |paths, w, s| {
        compare(&s, &expected)?;
        let a = s.attempt()?;
        let is_pi = pi::conversation(&a.candidate);
        let chat = s
            .chat()
            .filter(|c| matches!(c.phase, Phase::Parked))
            .filter(|_| {
                a.contained && !s.ledger.has_uncertain(&a.epoch) && (!is_pi || s.journal_complete)
            })
            .ok_or_else(|| {
                CliError::user(
                    "conversation_not_parked",
                    "only a contained parked conversation with known delivery can resume",
                )
            })?;
        policy(&s.manifest, &a.candidate)?;
        verify_release(&a.candidate)?;
        if is_pi {
            require_private_stdout(spec)?;
            check_pi_binding(paths, &s)?;
        }
        manager::preflight()?;
        let generation = Uuid::new_v4();
        state_change(paths, w, &s, Change::Resume { generation })?;
        prepare_resume(paths, w, &read_state(paths, outbox::root(paths), false)?)?;
        Ok((
            generation,
            pi::checkout_reviewed(&a.candidate).then(|| chat.workspace.clone()),
        ))
    })?;
    drop(admission);
    let mut view = json!({"run_id":paths.run_id,"phase":"resuming"});
    if let Some(checkout) = checkout {
        if supervisor_spawn::read_live_recorded_pid(&paths).is_none() {
            // This is not a replacement of an existing invocation. The
            // durable Resume/Prepared pair already authorizes exactly one
            // fresh native generation on the bound session.
            let _ = supervisor_spawn::spawn_for_run(&paths, paths.run_id.as_str());
        }
        view["resume_generation"] = json!(generation);
        view["checkout"] = json!(checkout);
    }
    emit(&view, spec, warnings)
}

pub(super) fn prior_control(
    paths: &RunPaths,
    w: &LockedRun<'_>,
    key: &str,
) -> Result<Option<taskfleet_core::PriorEvent>, CliError> {
    taskfleet_core::find_prior_with_key(w, paths, taskfleet_core::conversation::EVENT, key)
        .map_err(from_core)
}

// The event that fences dispatch is also the receipt. No second write can
// strand a committed Stop or End without its key after a lost response.
fn control(
    paths: &RunPaths,
    expected: Revision,
    key: Option<&str>,
    end: bool,
) -> Result<serde_json::Value, CliError> {
    let (change, phase) = if end {
        (Change::EndRequested, "ending")
    } else {
        (Change::StopRequested, "stopping")
    };
    locked_inner(paths, true, |paths, w, s| {
        let c = s.chat().ok_or_else(|| denied("not a conversation"))?;
        let hashed = key
            .map(|key| outbox::client_key(paths, &s.attempt()?.epoch, key))
            .transpose()?;
        let request = Transition {
            target: expected,
            change,
        };
        let data = json!(&request);
        let receipt = |seq| json!({"run_id":paths.run_id,"phase":phase,"receipt_seq":seq});
        if let Some(key) = &hashed {
            if let Some(prior) = prior_control(paths, w, key)? {
                if prior.seq > s.manifest.applied_seq
                    || prior.node_id.as_deref() != Some(node_id().as_str())
                    || prior.data != data
                {
                    return Err(outbox::key_conflict());
                }
                outbox::sync_journal(paths)?;
                return Ok(receipt(prior.seq));
            }
            if s.ledger.lookup(key).is_some()
                || operation::prior_replacement(paths, w, key)?.is_some()
            {
                return Err(outbox::key_conflict());
            }
        }
        compare(&s, &request.target)?;
        if end && matches!(c.phase, Phase::Ended | Phase::Ending) {
            if hashed.is_some() {
                return Err(CliError::user(
                    "conversation_already_ending",
                    "retry End with its original key and target to recover the receipt",
                ));
            }
            let phase = if c.phase == Phase::Ended {
                "ended"
            } else {
                "ending"
            };
            return Ok(json!({"run_id":paths.run_id,"phase":phase}));
        }
        if !end && (s.fenced() || !matches!(c.phase, Phase::Busy { .. })) {
            return Err(CliError::user(
                "conversation_not_busy",
                "no live turn matches this target",
            ));
        }
        let seq = taskfleet_core::append_and_apply_unlocked(
            w,
            paths,
            taskfleet_core::conversation::EVENT,
            Some(&node_id()),
            hashed.as_deref(),
            data,
        )
        .map_err(from_core)?;
        Ok(if hashed.is_some() {
            receipt(seq)
        } else {
            json!({"run_id":paths.run_id,"phase":phase})
        })
    })
}

pub(crate) fn stop(
    run: &str,
    target: &str,
    key: Option<&str>,
    end: bool,
    spec: &OutputSpec,
    warnings: &[String],
) -> Result<(), CliError> {
    let paths = exact(run)?;
    emit(
        &control(&paths, parse_target(target)?, key, end)?,
        spec,
        warnings,
    )
}

pub(super) fn supervise(
    paths: &RunPaths,
    stop: impl Fn() -> bool,
    limit: Option<u32>,
) -> Result<(), CliError> {
    let mut reconnect = Instant::now();
    for _ in 0..limit.unwrap_or(u32::MAX) {
        if stop() {
            break;
        }
        let resume_pending = locked_inner(paths, true, |_, _, s| {
            Ok(s.attempt()?.contained
                && matches!(s.chat().map(|c| &c.phase), Some(Phase::Resuming { .. }))
                && policy(&s.manifest, &s.attempt()?.candidate).is_ok())
        })?;
        if resume_pending {
            let _admission = admission::admit(outbox::root(paths))?;
            locked_inner(paths, true, prepare_resume_owned)?;
        }
        let (launch, observe, ended) = locked_inner(paths, true, |paths, w, s| {
            let chat = s
                .chat()
                .ok_or_else(|| error("missing conversation state"))?;
            let a = s.attempt()?;
            match chat.phase {
                Phase::Ended => return Ok((false, false, true)),
                Phase::Ending if a.contained || a.unit.is_none() => {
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
                    outbox::maintain(paths, w, &s)?;
                    state_change(paths, w, &s, Change::End)?;
                    return Ok((false, false, true));
                }
                Phase::Parking if a.contained => state_change(paths, w, &s, Change::Park)?,
                _ => (),
            }
            Ok((
                a.unit.is_none()
                    && !a.contained
                    && (pi::checkout_reviewed(&a.candidate)
                        || policy(&s.manifest, &a.candidate).is_ok()),
                a.unit.is_some() && !a.contained,
                false,
            ))
        })?;
        if ended {
            break;
        }
        if launch {
            request_launch(paths)?;
            reconnect = Instant::now();
        }
        if observe {
            tick(paths, &mut reconnect)?;
        }
        std::thread::sleep(POLL);
    }
    Ok(())
}

pub(super) fn queue_gate(
    paths: &RunPaths,
    s: &State,
    target: Target,
    body: &[u8],
) -> Result<(), CliError> {
    let Some(c) = s.chat() else { return Ok(()) };
    let allowed = match target {
        Target::ConversationPrompt { revision } => revision == c.revision && c.phase == Phase::Idle,
        Target::ConversationReply { dialog, revision } => {
            revision == c.revision
                && matches!(&c.phase, Phase::Busy { dialog: Some(d), .. } if d.request == dialog.to_string())
        }
        _ => false,
    };
    if !allowed {
        return Err(CliError::user("conversation_target_stale", "message requires the observed idle revision, and reply requires the observed open dialog"));
    }
    let a = s.attempt()?;
    let denial = target.dialog().is_some()
        && serde_json::from_slice::<serde_json::Value>(body).is_ok_and(|v| v == false);
    if pi::conversation(&a.candidate) {
        // Both admission and the one-use owner claim use this gate under
        // the run lock. A dead/recycled identity cannot accept a new intent.
        if !denial {
            policy(&s.manifest, &a.candidate)?;
            check_pi_binding(paths, s)?;
        }
        if !dispatch_live(s) {
            return Err(CliError::user(
                "conversation_invocation_unavailable",
                "the observed native invocation cannot dispatch input",
            ));
        }
        return Ok(()); // an exact typed denial need not trust a revoked policy
    }
    if denial {
        return Ok(());
    }
    policy(&s.manifest, &a.candidate)?;
    c.workspace.verify().map_err(from_core)?;
    let binding = c
        .binding
        .as_ref()
        .ok_or_else(|| error("no bound native session"))?;
    taskfleet_core::conversation::verify_binding(paths, binding).map_err(from_core)?;
    let valid = if codex::conversation(&a.candidate) {
        verify_codex_binding(&a.candidate, binding)?;
        a.session.as_ref() == Some(&binding.session)
    } else if acp::recorded(&a.candidate) {
        *binding == acp::binding(&a.candidate, &binding.session.session_id)?
            && a.session.as_ref() == Some(&binding.session)
    } else {
        let cwd = s.cwd().ok_or_else(|| error("no bound workspace"))?;
        pi::verify_session(paths, cwd)? == binding.session
    };
    if !valid {
        return Err(error("native session no longer matches the conversation"));
    }
    Ok(())
}

pub(super) fn verify_codex_binding(
    c: &AttemptCandidate,
    binding: &NativeBinding,
) -> Result<(), CliError> {
    if binding.harness != "codex" || codex::native_home(c)? != Path::new(&binding.store) {
        return Err(error(
            "Codex native binding does not match the recorded profile directory",
        ));
    }
    Ok(())
}

pub(super) fn outstanding(s: &State, phase: DeliveryPhase) -> bool {
    s.attempt().is_ok_and(|a| {
        s.ledger
            .receipts
            .values()
            .any(|r| r.epoch == a.epoch && r.phase == phase)
    })
}

fn same_live_invocation(
    claim: &taskfleet_core::structured::AttemptClaim,
    child: &taskfleet_core::structured::ProcessBirth,
) -> bool {
    claim.uid == super::uid()
        && manager::boot_id().is_ok_and(|boot| boot == claim.boot_id)
        && manager::birth(claim.owner.pid).is_ok_and(|birth| birth == claim.owner)
        && manager::birth(child.pid).is_ok_and(|birth| birth == *child)
}

fn live_invocation(s: &State) -> bool {
    s.attempt().is_ok_and(|a| {
        !a.contained
            && s.node.worker_exit.is_none()
            && a.claim
                .as_ref()
                .zip(a.child.as_ref())
                .is_some_and(|(claim, child)| same_live_invocation(claim, child))
    })
}

fn dispatch_live(s: &State) -> bool {
    s.journal_complete && s.can_deliver() && !s.reconnect_unverified && live_invocation(s)
}

fn check_pi_binding(paths: &RunPaths, s: &State) -> Result<(), CliError> {
    let chat = s.chat().ok_or_else(|| error("not a conversation"))?;
    chat.workspace.verify().map_err(|_| checkout_mismatch())?;
    let unavailable = || {
        CliError::user(
            "conversation_binding_unavailable",
            "the exact native conversation binding could not be verified",
        )
    };
    let binding = chat.binding.as_ref().ok_or_else(unavailable)?;
    if binding.harness != "pi"
        || binding.store != outbox::root(paths).to_str().unwrap_or_default()
        || s.attempt()?.session.as_ref() != Some(&binding.session)
    {
        return Err(unavailable());
    }
    taskfleet_core::conversation::verify_binding(paths, binding).map_err(|_| unavailable())?;
    let cwd = chat
        .workspace
        .cwd()
        .to_str()
        .ok_or_else(checkout_mismatch)?;
    if pi::verify_session(paths, cwd).map_err(|_| unavailable())? != binding.session {
        return Err(unavailable());
    }
    Ok(())
}

pub(super) fn check_private_dialog(paths: &RunPaths, s: &State) -> Result<(), CliError> {
    if !dispatch_live(s) {
        return Err(CliError::user(
            "dialog_closed",
            "dialog invocation cannot be verified",
        ));
    }
    check_pi_binding(paths, s)
}

fn browser_view(paths: &RunPaths, s: &State) -> serde_json::Value {
    let Ok(a) = s.attempt() else {
        return json!(null);
    };
    browser_view_with_policy(paths, s, &policy(&s.manifest, &a.candidate))
}

fn browser_view_with_policy(
    paths: &RunPaths,
    s: &State,
    policy: &Result<Duration, CliError>,
) -> serde_json::Value {
    let (Some(chat), Ok(a)) = (s.chat(), s.attempt()) else {
        return json!(null);
    };
    let clean = s.journal_complete;
    let invocation = clean && live_invocation(s);
    let binding = chat.binding.is_some() && check_pi_binding(paths, s).is_ok();
    let ready = policy.is_ok()
        && binding
        && clean
        && matches!(chat.phase, Phase::Idle)
        && !outstanding(s, DeliveryPhase::Unsent)
        && !outstanding(s, DeliveryPhase::Sending)
        && dispatch_live(s);
    let startup = if !clean {
        ("uncertain", Some("journal_not_projected"))
    } else if matches!(chat.phase, Phase::Ending | Phase::Ended) {
        ("retired", Some("conversation_ended"))
    } else if ready {
        ("ready", None)
    } else if let Err(e) = policy.as_ref() {
        ("refused", Some(e.code.as_str()))
    } else if s.auth_required {
        ("refused", Some("native_sign_in_required"))
    } else if let Some(reason) = s.startup_refusal.filter(|_| {
        matches!(chat.phase, Phase::Starting | Phase::Resuming { .. })
            && (a.unit.is_none() || a.contained)
    }) {
        ("refused", Some(reason.code()))
    } else if chat.workspace.verify().is_err() {
        ("refused", Some("expected_checkout_mismatch"))
    } else if chat.binding.is_some() && !binding && !matches!(chat.phase, Phase::Resuming { .. }) {
        ("refused", Some("native_binding_unavailable"))
    } else if matches!(chat.phase, Phase::Parked) {
        ("parked", None)
    } else if matches!(chat.phase, Phase::Parking) {
        if s.reconnect_unverified {
            ("uncertain", Some("native_invocation_unverified"))
        } else {
            ("parking", None)
        }
    } else if s.lost
        || s.node.worker_exit.is_some()
        || (a.contained && matches!(chat.phase, Phase::Starting | Phase::Resuming { .. }))
    {
        ("refused", Some("native_owner_start_or_transport_failed"))
    } else if s.reconnect_unverified || !invocation && a.child.is_some() && !a.contained {
        ("uncertain", Some("native_invocation_unverified"))
    } else if matches!(
        chat.phase,
        Phase::Busy { .. } | Phase::Stopping { .. } | Phase::Idle
    ) {
        ("active", None)
    } else if a.unit.is_none() {
        ("published", None)
    } else {
        ("starting", None)
    };
    let recover = if !clean {
        "invocation_uncertain"
    } else if matches!(chat.phase, Phase::Ending | Phase::Ended) {
        "retired"
    } else if matches!(chat.phase, Phase::Parked)
        && a.contained
        && binding
        && policy.is_ok()
        && !s.ledger.has_uncertain(&a.epoch)
    {
        "parked_resume"
    } else if matches!(chat.phase, Phase::Parked) {
        "parked_refused"
    } else if matches!(chat.phase, Phase::Parking) && a.unit.is_some() && a.claim.is_some() {
        "parking_reconcile"
    } else if invocation
        && !s.lost
        && !s.ledger.has_uncertain(&a.epoch)
        && binding
        && matches!(
            chat.phase,
            Phase::Idle | Phase::Busy { .. } | Phase::Stopping { .. }
        )
    {
        "same_live_invocation"
    } else if a.contained {
        "invocation_dead"
    } else {
        "invocation_uncertain"
    };
    json!({"target": revision(s).ok(), "ready_for_input": ready,
    "startup":{"phase":startup.0,"reason":startup.1},
    "recovery":{"kind":recover, "resume_generation":match chat.phase {
        Phase::Resuming { generation } => Some(generation), _ => None,
    }}})
}

pub(crate) fn effective(
    m: &Manifest,
    paths: &RunPaths,
    a: &StructuredAttempt,
) -> taskfleet_core::Result<Option<serde_json::Value>> {
    let chat = m.conversation.as_deref();
    if !(pi::released(&a.candidate) && chat.is_none() || recorded(&a.candidate) && chat.is_some()) {
        return Ok(None);
    }
    let mut sign_in = if a.session.is_some() {
        "present"
    } else {
        "unknown"
    };
    for ev in taskfleet_core::read_all_events(&paths.events())? {
        if ev.seq <= m.applied_seq
            && ev.kind == "node.structured_auth_required"
            && ev.data["generation"] == json!(a.epoch.generation)
        {
            sign_in = "required";
        }
    }
    let policy_check = chat.map(|_| policy(m, &a.candidate));
    let allowed = policy_check.as_ref().is_none_or(Result::is_ok);
    let mut view = json!({"schema_version":1,"profile":m.agent_selection.as_ref().map(|s| &s.profile),"native_sign_in":sign_in,
        "policy": if allowed { "permitted" } else { "revoked" },
        "features": features(&a.candidate, allowed, a.session.is_some()), "model": a.candidate.model});
    if let Some(chat) = chat {
        view["expected_launch"] = json!(m
            .agent_selection
            .as_ref()
            .filter(|_| pi::expected(&a.candidate))
            .map(|s| ExpectedLaunch::from_pi(&s.profile, &a.candidate)));
        if pi::conversation(&a.candidate) {
            view["pinned_extensions"] = pi::extension_inventory(&a.candidate);
        }
        if pi::checkout_reviewed(&a.candidate) {
            view["conversation_contract_version"] = json!(CONTRACT_VERSION);
            let private = super::published_root(paths)
                .and_then(|root| read_state(paths, root, true))
                .ok()
                .zip(policy_check.as_ref())
                .map(|(s, policy)| browser_view_with_policy(paths, &s, policy));
            view["ready_for_input"] = json!(private
                .as_ref()
                .is_some_and(|v| v["ready_for_input"] == true));
            view["startup"] = json!(private.as_ref().map(|v| &v["startup"]));
            view["recovery"] = json!(private.as_ref().map(|v| &v["recovery"]));
        }
        if acp::recorded(&a.candidate) {
            // An Idle projection survives an owner crash, and Bind precedes
            // Authorize. Neither proves that a cutover can dispatch input.
            view["ready_for_input"] = json!(
                allowed
                    && matches!(chat.phase, Phase::Idle)
                    && a.claim
                        .as_ref()
                        .zip(a.child.as_ref())
                        .is_some_and(|(claim, child)| same_live_invocation(claim, child))
                    && read_state(paths, outbox::root(paths), false).is_ok_and(|s| {
                        s.can_deliver()
                            && !s.reconnect_unverified
                            && s.node.worker_exit.is_none()
                            && !outstanding(&s, DeliveryPhase::Unsent)
                            && !outstanding(&s, DeliveryPhase::Sending)
                            && chat.binding.as_ref().is_some_and(|binding| {
                                taskfleet_core::conversation::verify_binding(paths, binding).is_ok()
                                    && a.session.as_ref() == Some(&binding.session)
                            })
                    })
                    && chat.workspace.verify().is_ok()
            );
        }
        view["target"] = json!(Revision {
            epoch: a.epoch.clone(),
            revision: chat.revision
        });
        view["state"] = json!(chat.phase);
        view["last_outcome"] = json!(chat.last_outcome);
    }
    Ok(Some(view))
}

fn features(a: &AttemptCandidate, allowed: bool, negotiated: bool) -> serde_json::Value {
    let chat = recorded(a);
    let mut view = json!({"interactive": chat && allowed && negotiated, "worker": !chat && negotiated,
        "automated_input": !chat && negotiated, "resume": chat && allowed && negotiated,
        "history": negotiated, "tools": negotiated, "questions": negotiated && allowed,
        "interrupt": negotiated, "steer": !chat && negotiated, "follow_up": !chat && negotiated});
    if codex::conversation(a) || acp::recorded(a) {
        view["approve_once"] = json!(allowed && negotiated);
    }
    if acp::recorded(a) {
        view["questions"] = json!(false);
        view["thinking"] = json!(negotiated);
    }
    view
}

pub(crate) fn preview(name: &str, spec: &OutputSpec, warnings: &[String]) -> Result<(), CliError> {
    let config = Config::load()?;
    let p = config
        .profiles
        .get(name)
        .ok_or_else(|| CliError::user("profile_not_found", "no such explicit profile"))?;
    let chat = profile(&config, name)
        .and_then(|_| candidate(&config, name))
        .ok();
    let codex_route = profile(&config, name).ok().and_then(|(selection, policy)| {
        let home = policy.codex_home.as_deref()?;
        codex::conversation_candidate(&selection.selected.command[0], home, &policy.manual_model)
            .ok()
    });
    let acp_route = profile(&config, name).ok().and_then(|(selection, policy)| {
        acp::candidate(&selection.selected.command[0], policy.agy_home.as_deref()?).ok()
    });
    let worker = (p.transport == WorkerTransport::Structured && !p.agents.is_empty())
        .then(|| {
            p.agents
                .iter()
                .enumerate()
                .map(|(i, a)| pi::qualify_pi(i, a))
                .collect::<Result<Vec<_>, _>>()
        })
        .and_then(Result::ok);
    let worker = worker.as_ref().and_then(|list| list.first());
    let selected = chat
        .as_ref()
        .or(worker)
        .or(codex_route.as_ref())
        .or(acp_route.as_ref());
    let probe = if let Some(c) = codex_route.as_ref() {
        codex::probe_sign_in(c)
    } else if let Some(c) = acp_route.as_ref() {
        acp::probe_sign_in(c)
    } else {
        selected.map_or(super::native_sign_in::Probe::Unqualified, pi::probe_sign_in)
    };
    let configured = p
        .agents
        .first()
        .filter(|first| p.agents.iter().all(|a| a.harness == first.harness));
    let harness = match selected
        .map(|c| c.harness.as_str())
        .or_else(|| configured.map(|a| a.harness.as_str()))
    {
        Some(name @ ("pi" | "codex" | "claude")) => Some(name),
        Some("agy") => Some("acp"),
        _ => None,
    };
    emit(
        &json!({"schema_version":1,"profile":name,"harness":harness,
        "native_sign_in":probe.status(),"native_sign_in_probe":probe.attestation(),"interactive":chat.is_some(),
        "worker":worker.is_some(),"automated_input":worker.is_some(),
        "conversation_policy": if chat.is_some() { "manual_only" } else { "unavailable" },
        "expected_launch_supported":true,
        "conversation_contract_version":chat.as_ref().filter(|c| pi::conversation(c) && pi::canonical_executable(c)).map(|_| CONTRACT_VERSION),
        "expected_launch":chat.as_ref().filter(|c| pi::conversation(c) && pi::canonical_executable(c))
            .map(|c| ExpectedLaunch::from_pi(name, c)),
        "interactive_features":chat.as_ref().map(|a| features(a,true,true)),
        "worker_features":worker.map(|a| features(a,true,true)),
        "model":selected.map(|a| &a.model)}),
        spec,
        warnings,
    )
}

mod history;
#[cfg(test)]
mod import_tests;
mod live;
pub(super) mod operation;
pub(crate) use history::history;
pub(super) use live::Live;
pub(crate) use operation::{boot_replacement, lookup as operation, replace_supervisor};

pub(crate) fn require_person(origin: Option<&str>) -> Result<(), CliError> {
    if origin == Some("person")
        && std::env::var_os("TASKFLEET_RUN_ID").is_none()
        && std::env::var_os("TASKFLEET_STRUCTURED_WORKER").is_none()
        && std::env::var_os("TASKFLEET_INTERNAL_WORKER_STATE_ROOT").is_none()
    {
        Ok(())
    } else {
        Err(denied(
            "this route permits only declared person input (--origin person)",
        ))
    }
}

pub(crate) fn prompt(
    run: &str,
    target: &str,
    key: &str,
    file: &Path,
    spec: &OutputSpec,
    warnings: &[String],
) -> Result<(), CliError> {
    let paths = exact(run)?;
    let body = super::parent::read_private_input(file, 32 * 1024)?;
    let text = std::str::from_utf8(&body).map_err(|_| denied("message must be UTF-8"))?;
    if text.trim().is_empty() || text.contains('\0') {
        return Err(denied("message must be nonblank text without NUL"));
    }
    let expected = parse_target(target)?;
    super::parent::submit(
        &paths,
        key,
        Target::ConversationPrompt {
            revision: expected.revision,
        },
        &body,
        Some(&expected),
        spec,
        warnings,
    )
}
