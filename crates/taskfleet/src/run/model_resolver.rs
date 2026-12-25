//! Same-user model selection for Taskfleet-owned launches. This is a trusted
//! operator callback, not code selected by the repository or by a profile.

use std::ffi::{OsStr, OsString};
use std::io::{Seek as _, Write as _};
use std::os::unix::ffi::OsStrExt as _;
use std::path::{Component, Path};
use std::process::{Command, Stdio};
use std::time::Duration;

use serde::{Deserialize, Serialize};
use serde_json::{value::RawValue, Map, Value};
use taskfleet_core::schema::{
    AgentSelection, ModelRefusal, ModelRefusalLaunch, ModelRefusalSelection,
};
use taskfleet_core::{NodeId, RunPaths};

use crate::error::CliError;
use crate::proc::{run_with_timeout_input, TimedOutcome};

const MAX_REPLY: usize = 64 * 1024;
const MAX_DETAIL: usize = 16 * 1024;
// Leave headroom for the event, manifest, and CLI envelope around detail.
const MAX_DETAIL_DEPTH: usize = 32;
const TIMEOUT: Duration = Duration::from_secs(10);

#[derive(Serialize)]
struct Request<'a> {
    schema_version: u32,
    harness: &'a str,
    profile: &'a str,
    executable: &'a str,
    args: &'a [String],
    launch_dir: &'a Path,
    interaction: &'a str,
    resume_session: Option<&'a super::spawn::ResumeSession>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RefusalReply<'a> {
    code: String,
    message: String,
    // Decode separately so an unrepresentable JSON number or excessive
    // nesting inside detail cannot invalidate the code and message.
    #[serde(borrow, default, deserialize_with = "present_detail")]
    detail: Option<&'a RawValue>,
}

fn present_detail<'de, D: serde::Deserializer<'de>>(
    deserializer: D,
) -> Result<Option<&'de RawValue>, D::Error> {
    // Do not mistake an explicit null (wrong type) for an absent field.
    <&RawValue>::deserialize(deserializer).map(Some)
}

fn within_detail_depth(value: &Value, room: usize) -> bool {
    match value {
        Value::Object(map) => room > 0 && map.values().all(|v| within_detail_depth(v, room - 1)),
        Value::Array(values) => room > 0 && values.iter().all(|v| within_detail_depth(v, room - 1)),
        _ => true,
    }
}

fn check_detail(raw: &RawValue) -> Option<Map<String, Value>> {
    let detail = (raw.get().len() <= MAX_DETAIL)
        .then(|| serde_json::from_str::<Map<String, Value>>(raw.get()).ok())
        .flatten()
        .filter(|map| {
            map.values()
                .all(|v| within_detail_depth(v, MAX_DETAIL_DEPTH - 1))
                && serde_json::to_vec(map).is_ok_and(|bytes| bytes.len() <= MAX_DETAIL)
        });
    if detail.is_none() {
        tracing::warn!(target: "taskfleet::model_resolver", "dropped invalid resolver refusal detail (expected a JSON object of at most 16 KiB and 32 container levels)");
    }
    detail
}

/// Keep explicit model flags, not the executable or general argv: profiles
/// can carry unrelated arguments that do not belong in list/wait output.
fn model_args(harness: &str, args: &[String]) -> Vec<String> {
    let flags: &[&str] = match harness {
        "pi" => &["--model", "--provider", "--models"],
        "claude" => &["--model", "--fallback-model"],
        _ => &[],
    };
    selected_flags(args, flags)
}

const PI_EXACT_SELECTORS: &[&str] = &["--provider", "--model"];

fn selected_flags(args: &[String], flags: &[&str]) -> Vec<String> {
    let mut model_args = Vec::new();
    let mut args = args.iter().peekable();
    while let Some(arg) = args.next() {
        if arg == "--" {
            break;
        }
        let (flag, inline) = arg
            .split_once('=')
            .map_or((arg.as_str(), false), |(key, _)| (key, true));
        if flags.contains(&flag) {
            model_args.push(arg.clone());
            if !inline && args.peek().is_some_and(|next| !next.starts_with('-')) {
                model_args.extend(args.next().cloned());
            }
        }
    }
    model_args
}

/// Replace only Pi model selectors; the executable and other profile options
/// remain the resident's. Explicit provider constrains Pi's model search.
fn pin_pi_model_args(
    selection: &mut AgentSelection,
    provider: &str,
    pair: &str,
    clear_scope: bool,
) {
    let command = &mut selection.selected.command;
    let mut args = command.split_off(1).into_iter().peekable();
    // Put these first so a preceding option cannot consume a model flag as
    // its value. Keep the approved non-model arguments in their own order.
    command.extend([
        "--provider".into(),
        provider.into(),
        "--model".into(),
        pair.into(),
    ]);
    while let Some(arg) = args.next() {
        if arg == "--" {
            command.push(arg);
            command.extend(args);
            break;
        }
        let (flag, inline) = arg
            .split_once('=')
            .map_or((arg.as_str(), false), |(key, _)| (key, true));
        if PI_EXACT_SELECTORS.contains(&flag) || (clear_scope && flag == "--models") {
            if !inline && args.peek().is_some_and(|next| !next.starts_with('-')) {
                args.next();
            }
        } else {
            command.push(arg);
        }
    }
}

pub(super) fn pin_pi_model(selection: &mut AgentSelection, provider: &str, pair: &str) {
    pin_pi_model_args(selection, provider, pair, true);
}

fn require_pi_pin(
    selection: &mut AgentSelection,
    provider: &str,
    pair: &str,
    exact_choice: bool,
) -> Result<(), Rejected> {
    let argv = &selection.selected.command[1..];
    let flags = if exact_choice {
        model_args("pi", argv)
    } else {
        selected_flags(argv, PI_EXACT_SELECTORS)
    };
    if argv.iter().any(|arg| arg == "--")
        || (flags != ["--provider", provider, "--model", pair]
            && flags != ["--model", pair, "--provider", provider])
    {
        return Err(Rejected::Unavailable(
            "model resolver: reply did not pin the approved Pi provider/model".into(),
        ));
    }
    pin_pi_model_args(selection, provider, pair, exact_choice);
    Ok(())
}

/// The v1 callback checks explicit argv when no transcript is supplied. This
/// is a model-policy probe, not the launcher: the caller still reopens the
/// original session. Never accept a substitution or a reply that unpins Pi.
pub(super) fn resolve_exact_pi(
    resolver: &str,
    selection: &mut AgentSelection,
    cwd: &Path,
    provider: &str,
    pair: &str,
) -> Result<Approved, Rejected> {
    let approved = resolve(resolver, selection, cwd, None)?;
    if approved.model != pair {
        return Err(Rejected::Unavailable(
            "model resolver: reply substituted a different model for --round-model".into(),
        ));
    }
    require_pi_pin(selection, provider, pair, true)?;
    Ok(approved)
}

/// The normal candidate after an override may rely on the resolver's default
/// selection. Require its reply to pin the approved model so Pi cannot fall
/// back to the temporary model in the transcript.
pub(super) fn resolve_recorded_pi(
    resolver: &str,
    selection: &mut AgentSelection,
    cwd: &Path,
) -> Result<Approved, Rejected> {
    let approved = resolve(resolver, selection, cwd, None)?;
    let (pair, provider, _) = super::create::parse_model_pair(
        &approved.model,
        "model resolver reply",
        "invalid_resolver_model",
    )
    .map_err(|_| {
        Rejected::Unavailable("model resolver: reply does not identify a Pi provider/model".into())
    })?;
    require_pi_pin(selection, provider, pair, false)?;
    Ok(approved)
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Selection {
    model: String,
    args: Vec<String>,
}

/// Resolver failures are deliberately distinguished from launcher failures:
/// retry must not keep trying a policy refusal as if it were a transient pane error.
#[derive(Debug)]
pub enum Rejected {
    Refused(Box<ModelRefusal>),
    Unavailable(String),
}

impl Rejected {
    fn evidence(&self) -> ModelRefusal {
        match self {
            Self::Refused(refusal) => refusal.as_ref().clone(),
            Self::Unavailable(message) => ModelRefusal {
                code: "model_resolver_failed".into(),
                message: message.clone(),
                detail: None,
                selection: None,
                launch: None,
                at: None,
            },
        }
    }

    pub fn record(
        &self,
        paths: &RunPaths,
        node: Option<&NodeId>,
        launch: ModelRefusalLaunch,
    ) -> Result<(), CliError> {
        let mut evidence = self.evidence();
        if matches!(self, Self::Refused(_)) {
            evidence.launch = Some(launch);
        }
        taskfleet_core::append_and_apply_event(
            paths,
            "run.model_refused",
            node,
            None,
            serde_json::to_value(evidence).expect("model refusal serializes"),
        )
        .map_err(super::from_core)?;
        Ok(())
    }

    pub fn into_error(self, run_id: &str) -> CliError {
        match self {
            Self::Refused(refusal) => CliError::user(refusal.code, refusal.message),
            Self::Unavailable(message) => CliError::system("model_resolver_failed", message),
        }
        .with_details(serde_json::json!({"run_id": run_id}))
    }
}

/// A resolver may use the account database instead of trusting `$HOME`.
/// If we cannot establish that both homes agree, keep the override visible.
fn is_account_home(home: &OsStr) -> bool {
    let mut entry = std::mem::MaybeUninit::<libc::passwd>::uninit();
    let mut found = std::ptr::null_mut();
    let mut buf = [0; 16 * 1024];
    // getpwuid_r borrows the buffer for the returned strings, which we only
    // inspect on success, before the buffer goes out of scope.
    unsafe {
        libc::getpwuid_r(
            libc::geteuid(),
            entry.as_mut_ptr(),
            buf.as_mut_ptr(),
            buf.len(),
            &raw mut found,
        ) == 0
            && !found.is_null()
            && !(*found).pw_dir.is_null()
            && std::ffi::CStr::from_ptr((*found).pw_dir).to_bytes() == home.as_bytes()
    }
}

/// The supported route inputs, not a copy of the caller's environment. A
/// tmux pane can inherit a different environment from the resolver process.
#[derive(Clone)]
pub(crate) struct RouteEnvironment {
    claude: [Option<OsString>; 2],
    pi_default_dir: Option<OsString>,
}

impl RouteEnvironment {
    pub(crate) const KEYS: [&str; 2] = ["ANTHROPIC_BASE_URL", "CLAUDE_CONFIG_DIR"];

    const PI_AGENT_DIR: &str = "PI_CODING_AGENT_DIR";

    fn capture(harness: &str) -> Self {
        let pi_default_dir = match (
            harness,
            std::env::var_os("HOME"),
            std::env::var_os(Self::PI_AGENT_DIR),
        ) {
            ("pi", Some(home), Some(dir))
                if Path::new(&home).is_absolute()
                    && !Path::new(&home)
                        .components()
                        .any(|c| c == Component::ParentDir)
                    && Path::new(&home).join(".pi/agent").as_os_str() == dir
                    && is_account_home(&home) =>
            {
                Some(dir)
            }
            _ => None,
        };
        Self {
            claude: Self::KEYS.map(std::env::var_os),
            pi_default_dir,
        }
    }

    pub(crate) fn pi_default_dir(&self) -> Option<&OsStr> {
        self.pi_default_dir.as_deref()
    }

    fn claude_entries(&self) -> impl Iterator<Item = (&'static str, Option<&OsStr>)> {
        Self::KEYS
            .into_iter()
            .zip(self.claude.iter().map(Option::as_deref))
    }

    pub(crate) fn entries(&self) -> impl Iterator<Item = (&'static str, Option<&OsStr>)> {
        self.claude_entries().chain(
            self.pi_default_dir()
                .map(|dir| (Self::PI_AGENT_DIR, Some(dir))),
        )
    }
}

pub(crate) struct Approved {
    pub model: String,
    pub route: RouteEnvironment,
}

pub(crate) fn resolve(
    resolver: &str,
    selection: &mut AgentSelection,
    cwd: &Path,
    session: Option<&super::spawn::ResumeSession>,
) -> Result<Approved, Rejected> {
    let failed = |message: String| Rejected::Unavailable(format!("model resolver: {message}"));
    if !Path::new(resolver).is_absolute() {
        return Err(failed(
            "TASKFLEET_MODEL_RESOLVER must name an absolute executable path".into(),
        ));
    }
    let (executable, args) = selection
        .selected
        .command
        .split_first()
        .ok_or_else(|| failed("missing selected executable".into()))?;
    let mut input = serde_json::to_vec(&Request {
        schema_version: 1,
        harness: &selection.selected.harness,
        profile: &selection.profile,
        executable,
        args,
        launch_dir: cwd,
        interaction: &selection.interaction,
        resume_session: session,
    })
    .map_err(|e| failed(e.to_string()))?;
    input.push(b'\n');

    // A private input file avoids blocking when a resolver does not read
    // stdin. Bound output and runtime independently. Never relay stderr or
    // malformed stdout: either can contain upstream credentials.
    let mut stdin = tempfile::tempfile().map_err(|e| failed(e.to_string()))?;
    stdin.write_all(&input).map_err(|e| failed(e.to_string()))?;
    stdin.rewind().map_err(|e| failed(e.to_string()))?;

    let route = RouteEnvironment::capture(&selection.selected.harness);
    let mut command = Command::new(resolver);
    command.current_dir(cwd);
    for (key, value) in route.claude_entries() {
        if let Some(value) = value {
            command.env(key, value);
        } else {
            command.env_remove(key);
        }
    }
    // A Pi worker can export the standard directory explicitly. That is
    // not an alternate configuration: present it as the native default to
    // the resolver, but pin the equivalent path in the pane handoff. Never
    // hide a different directory from the policy check.
    if route.pi_default_dir().is_some() {
        command.env_remove(RouteEnvironment::PI_AGENT_DIR);
    }
    let bytes = match run_with_timeout_input(command, TIMEOUT, MAX_REPLY, Stdio::from(stdin)) {
        TimedOutcome::Exited { status, .. } if !status.success() => {
            return Err(failed(format!("executable exited with {status}")));
        }
        TimedOutcome::Exited { stdout, .. } if stdout.truncated => {
            return Err(failed("reply exceeds 64 KiB".into()));
        }
        TimedOutcome::Exited { stdout, .. } => stdout.bytes,
        TimedOutcome::SpawnErr(error) => {
            return Err(failed(format!("cannot run executable: {error}")))
        }
        TimedOutcome::TimedOut => return Err(failed("executable timed out".into())),
    };
    if let Ok(accepted) = serde_json::from_slice::<Selection>(&bytes) {
        if accepted.model.trim().is_empty()
            || accepted.model.len() > 512
            || accepted.model.chars().any(char::is_control)
        {
            return Err(failed("selection must identify a concrete model".into()));
        }
        selection.selected.command.truncate(1);
        selection.selected.command.extend(accepted.args);
        selection
            .validate()
            .map_err(|_| failed("selection arguments are invalid".into()))?;
        super::spawn::validate_candidate_session_args(&selection.selected).map_err(|_| {
            failed("selection contains Taskfleet-owned session or hook arguments".into())
        })?;
        return Ok(Approved {
            model: accepted.model,
            route,
        });
    }
    let refusal: RefusalReply<'_> = serde_json::from_slice(&bytes).map_err(|e| {
        failed(format!(
            "invalid JSON reply at line {}, column {}",
            e.line(),
            e.column()
        ))
    })?;
    if refusal.code.is_empty()
        || refusal.code.len() > 128
        || refusal.code == "model_resolver_failed"
        || !refusal
            .code
            .bytes()
            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == b'_')
        || refusal.message.trim().is_empty()
        || refusal.message.len() > 4096
        || refusal.message.chars().any(char::is_control)
    {
        return Err(failed("refusal has an invalid code or message".into()));
    }
    Err(Rejected::Refused(Box::new(ModelRefusal {
        code: refusal.code,
        message: refusal.message,
        detail: refusal.detail.and_then(check_detail),
        selection: Some(ModelRefusalSelection {
            harness: selection.selected.harness.clone(),
            profile: selection.profile.clone(),
            profile_source: selection.selection_source.clone(),
            model_args: model_args(&selection.selected.harness, args),
        }),
        launch: None,
        at: None,
    })))
}

pub fn for_create(
    root: &Path,
    parent: Option<&taskfleet_core::RunId>,
) -> Result<Option<String>, CliError> {
    if let Some(parent) = parent {
        let paths = super::run_paths_exact(root, parent)?;
        let manifest = taskfleet_core::RunLock::with_shared_lock(&paths.lock(), || {
            taskfleet_core::read_manifest_opt(&paths)
        })
        .map_err(super::from_core)?
        .ok_or_else(|| {
            CliError::user(
                "parent_run_not_found",
                format!("parent run {parent} has no manifest"),
            )
        })?;
        if let Some(resolver) = manifest.model_launch.resolver {
            return Ok(Some(resolver));
        }
    }
    crate::home::model_resolver()
}

pub fn for_existing(
    paths: &RunPaths,
    manifest: &taskfleet_core::Manifest,
) -> Result<Option<String>, CliError> {
    if let Some(resolver) = &manifest.model_launch.resolver {
        return Ok(Some(resolver.clone()));
    }
    let resolver = crate::home::model_resolver()?;
    // A malformed ambient value fails the check, but cannot bind a resident
    // forever to an unusable relative path.
    if let Some(resolver) = resolver
        .as_deref()
        .filter(|value| Path::new(value).is_absolute())
    {
        taskfleet_core::append_and_apply_event(
            paths,
            "run.model_configured",
            None,
            None,
            serde_json::json!({"resolver": resolver}),
        )
        .map_err(super::from_core)?;
    }
    Ok(resolver)
}

/// Attach the concrete handoff to the same event that records the new worker.
pub fn add_selection(
    data: &mut serde_json::Value,
    model: Option<&str>,
    selection: &AgentSelection,
) {
    if let Some(model) = model {
        data["resolved_model"] = serde_json::json!(model);
        data["resolved_selection"] = serde_json::json!(selection);
    }
}

pub fn replay_error(refusal: &ModelRefusal, run_id: &str) -> CliError {
    if refusal.code == "model_resolver_failed" {
        CliError::system(&refusal.code, &refusal.message)
    } else {
        CliError::user(&refusal.code, &refusal.message)
    }
    .with_details(serde_json::json!({"run_id": run_id}))
}
