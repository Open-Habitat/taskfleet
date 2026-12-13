//! Same-user model selection for Taskfleet-owned launches. This is a trusted
//! operator callback, not code selected by the repository or by a profile.

use std::io::{Seek as _, Write as _};
use std::path::Path;
use std::process::{Command, Stdio};
use std::time::Duration;

use serde::{Deserialize, Serialize};
use taskfleet_core::schema::{AgentSelection, ModelRefusal};
use taskfleet_core::{NodeId, RunPaths};

use crate::error::CliError;
use crate::proc::{run_with_timeout_input, TimedOutcome};

const MAX_REPLY: usize = 64 * 1024;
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
#[serde(untagged)]
enum Reply {
    Selection(Selection),
    Refusal(ModelRefusal),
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
    Refused(ModelRefusal),
    Unavailable(String),
}

impl Rejected {
    fn evidence(&self) -> ModelRefusal {
        match self {
            Self::Refused(refusal) => refusal.clone(),
            Self::Unavailable(message) => ModelRefusal {
                code: "model_resolver_failed".into(),
                message: message.clone(),
            },
        }
    }

    pub fn record(&self, paths: &RunPaths, node: Option<&NodeId>) -> Result<(), CliError> {
        taskfleet_core::append_and_apply_event(
            paths,
            "run.model_refused",
            node,
            None,
            serde_json::to_value(self.evidence()).expect("model refusal serializes"),
        )
        .map_err(super::from_core)?;
        Ok(())
    }

    pub fn into_error(self, run_id: &str) -> CliError {
        let evidence = self.evidence();
        match self {
            Self::Refused(_) => CliError::user(evidence.code, evidence.message),
            Self::Unavailable(_) => CliError::system(evidence.code, evidence.message),
        }
        .with_details(serde_json::json!({"run_id": run_id}))
    }
}

pub fn resolve(
    resolver: &str,
    selection: &mut AgentSelection,
    cwd: &Path,
    session: Option<&super::spawn::ResumeSession>,
) -> Result<String, Rejected> {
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

    let mut command = Command::new(resolver);
    command.current_dir(cwd);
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
    let reply: Reply = serde_json::from_slice(&bytes).map_err(|e| {
        failed(format!(
            "invalid JSON reply at line {}, column {}",
            e.line(),
            e.column()
        ))
    })?;
    match reply {
        Reply::Selection(accepted) => {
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
            Ok(accepted.model)
        }
        Reply::Refusal(refusal) => {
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
            Err(Rejected::Refused(refusal))
        }
    }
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
    let rejected = if refusal.code == "model_resolver_failed" {
        Rejected::Unavailable(refusal.message.clone())
    } else {
        Rejected::Refused(refusal.clone())
    };
    rejected.into_error(run_id)
}
