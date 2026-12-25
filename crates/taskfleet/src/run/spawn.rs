//! Native Taskfleet worktree/tmux/worker materialization.
//!
//! Taskfleet owns the transaction and invokes `workmux` only as an explicit
//! external CLI. A generated launcher publishes a private, attempt-bound PID
//! handshake immediately before `exec` of the exact recorded candidate. No
//! process name or descendant-tree inference is used.

use std::io::Write as _;
#[cfg(unix)]
use std::os::unix::fs::OpenOptionsExt as _;
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};
use std::time::{Duration, Instant};

use taskfleet_core::schema::{PiTrustDecision, PiTrustDefault, TmuxIdentity};

use crate::error::CliError;
use crate::worker_handshake::{WorkerHandshake, TOKEN_ENV};

#[derive(Debug)]
pub struct SpawnOutcome {
    pub branch: String,
    pub worktree_path: String,
    pub tmux_window: String,
    pub agent_pid_hint: i64,
    pub agent_start_time: u64,
    pub agent_start_identity: String,
    pub tmux_socket: Option<String>,
    pub tmux_session: Option<String>,
    pub tmux_window_id: Option<String>,
    pub tmux_pane_id: Option<String>,
    pub tmux_server_pid: Option<u32>,
    pub tmux_server_pid_start_secs: Option<u64>,
    pub tmux_server_pid_start_identity: Option<String>,
    pub tmux_server_marker: Option<String>,
    pub pi_session_id: Option<String>,
    pub pi_session_path: Option<String>,
    pub pi_session_cwd: Option<String>,
    rollback: Option<Rollback>,
    pub(crate) direct: Option<super::direct::DirectOutcome>,
}

impl SpawnOutcome {
    pub(super) fn from_direct(
        name: String,
        handshake: WorkerHandshake,
        direct: super::direct::DirectOutcome,
        identity: TmuxIdentity,
    ) -> Self {
        Self {
            branch: direct.plan.branch.clone(),
            worktree_path: direct.plan.checkout.clone(),
            tmux_window: name,
            agent_pid_hint: i64::from(handshake.pid),
            agent_start_time: handshake.start_time,
            agent_start_identity: handshake.start_identity,
            tmux_socket: identity.socket,
            tmux_session: Some(identity.session),
            tmux_window_id: Some(identity.window_id),
            tmux_pane_id: identity.pane_id,
            tmux_server_pid: identity.server_pid,
            tmux_server_pid_start_secs: identity.server_pid_start_secs,
            tmux_server_pid_start_identity: identity.server_pid_start_identity,
            tmux_server_marker: identity.server_marker,
            pi_session_id: handshake.pi_session_id,
            pi_session_path: handshake.pi_session_path,
            pi_session_cwd: handshake.pi_session_cwd,
            rollback: None,
            direct: Some(direct),
        }
    }

    pub fn commit(&mut self) {
        if let Some(mut rollback) = self.rollback.take() {
            rollback.commit();
        }
        if let Some(direct) = self.direct.as_mut() {
            direct.commit();
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LostLaunchRetry {
    /// `run create` may fence, clean up and retry one unentered launch.
    Once,
    /// Direct launch and supervisor re-spawn keep their own failure contracts.
    Preserve,
}

pub struct SpawnRequest<'a> {
    // Retained for the unit-only legacy materializer fixture, which still
    // receives the run kind as `--type`; production workmux naming does not.
    #[allow(dead_code)]
    pub kind: &'a str,
    pub branch: &'a str,
    pub prompt_file: &'a Path,
    pub layout: Option<&'a str>,
    pub no_hooks: bool,
    pub keep_tmux_on_error: bool,
    pub parent_session: Option<&'a str>,
    pub agent_startup_timeout: u32,
    pub source_branch: Option<&'a str>,
    /// Explicit fork point for the new worker branch. `None` forks from
    /// `source_branch`, preserving the ordinary create behavior; a continuation
    /// names the predecessor's last commit while `source_branch` stays the
    /// original merge target.
    pub base_ref: Option<&'a str>,
    pub cwd: Option<&'a Path>,
    /// Persistent retention requires a reboot-safe tmux server identity.
    pub require_server_identity: bool,
    pub direct_attempt: Option<u32>,
    /// Whether an unentered launcher may be fenced, cleaned up and retried once.
    pub lost_launch_retry: LostLaunchRetry,
}

#[derive(Debug, Clone)]
pub struct AgentLauncher {
    path: PathBuf,
    handshake_path: PathBuf,
    token: String,
    run_id: String,
    node_id: String,
    attempt: u32,
    pi_session_source_path: Option<PathBuf>,
    claude_session_id: Option<String>,
    pi_trust: Option<PiTrustDecision>,
    // Roll back an unused handoff on launch failure; the pane unlinks it
    // before publishing its handshake on success.
    route_handoff: Option<std::sync::Arc<tempfile::TempPath>>,
}

impl AgentLauncher {
    pub fn path(&self) -> &Path {
        &self.path
    }

    fn entry_receipt(&self) -> PathBuf {
        entry_receipt_path(&self.path, &self.token)
    }

    /// The Claude session id this launcher starts (`--session-id`) or resumes
    /// (`--resume`); `None` for Pi.
    pub fn claude_session_id(&self) -> Option<&str> {
        self.claude_session_id.as_deref()
    }

    pub fn pi_trust(&self) -> Option<PiTrustDecision> {
        self.pi_trust
    }

    pub fn cleanup_private_session(&self) {
        for path in self.private_session_files() {
            let _ = std::fs::remove_file(path);
        }
        if let Some(parent) = self
            .pi_session_source_path
            .as_deref()
            .and_then(Path::parent)
        {
            let _ = std::fs::remove_dir(parent);
        }
    }

    fn private_session_files(&self) -> Vec<PathBuf> {
        let Some(path) = self.pi_session_source_path.as_ref() else {
            return Vec::new();
        };
        let mut files = vec![path.clone()];
        if let Some(creating) = path.parent().and_then(Path::parent).and_then(Path::parent) {
            files.push(creating.join(format!("message-{}.ts", self.run_id)));
            files.push(creating.join(format!("message-{}-{}.sock", self.run_id, self.attempt)));
        }
        files
    }
}

pub fn write_prompt_file(run_dir: &Path, task: &str) -> Result<PathBuf, CliError> {
    write_run_file(run_dir, "prompt.md", task)
}

/// Write a private run-root artifact (the prompt, or the untouched original
/// brief kept for a successor). Never overwrites an existing file.
pub fn write_run_file(run_dir: &Path, name: &str, body: &str) -> Result<PathBuf, CliError> {
    let path = run_dir.join(name);
    std::fs::create_dir_all(run_dir).map_err(|e| io_error("mkdir", run_dir, e))?;
    let mut options = std::fs::OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    options.mode(0o600);
    options
        .open(&path)
        .and_then(|mut file| file.write_all(body.as_bytes()))
        .map_err(|e| io_error("write", &path, e))?;
    Ok(path)
}

/// Write the outer Taskfleet launcher and its inner candidate launcher.
///
/// The inner launcher calls the hidden durable handshake helper with its own
/// shell PID and then immediately `exec`s the recorded argv. POSIX preserves
/// the PID across exec. Autonomous candidates remain wrapped by `run-worker`;
/// that wrapper starts the inner launcher and records its true exit status.
pub fn builtin_agent_selection(harness: &str, autonomous: bool) -> taskfleet_core::AgentSelection {
    taskfleet_core::AgentSelection {
        schema_version: 1,
        profile: "builtin".into(),
        selection_source: "builtin-harness".into(),
        interaction: if autonomous {
            "autonomous"
        } else {
            "explicit-interactive"
        }
        .into(),
        capability: "capable".into(),
        residency: "local".into(),
        requested_harness: Some(harness.into()),
        model_fallback: None,
        selected: taskfleet_core::SelectedAgentCandidate {
            candidate_index: 0,
            harness: harness.into(),
            command: vec![harness.into()],
            telemetry: (harness == "pi").then(|| "worker-v1".into()),
        },
        fallback: Vec::new(),
    }
}

/// [`write_agent_launcher_with`] with default options; tests only, because a
/// production launch names its source checkout for Pi's project trust.
#[cfg(test)]
pub fn write_agent_launcher(
    run_dir: &Path,
    state_root: &Path,
    selection: &taskfleet_core::AgentSelection,
    run_id: &str,
    node_id: &str,
    attempt: u32,
) -> Result<AgentLauncher, CliError> {
    write_agent_launcher_with(
        run_dir,
        state_root,
        selection,
        run_id,
        node_id,
        attempt,
        &LaunchOptions::default(),
    )
}

/// The recorded native session a resident round resumes (ADR 0003).
#[derive(Debug, Clone, serde::Serialize)]
#[serde(tag = "harness", rename_all = "snake_case")]
pub enum ResumeSession {
    /// Reopen the exact Taskfleet-owned Pi transcript (`--session <path>`).
    Pi { session_id: String, path: PathBuf },
    /// Resume the exact Claude session (`--resume <id>`).
    Claude { session_id: String },
}

/// Launcher variations beyond a fresh attempt.
#[derive(Default)]
pub struct LaunchOptions {
    /// Resume this recorded session instead of assigning a new one.
    pub resume: Option<ResumeSession>,
    /// Resident Pi only: the round marker the bundled adapter watches to shut
    /// Pi down at the next settled boundary after a round report.
    pub round_marker: Option<PathBuf>,
    /// Pi only: the run's source checkout, whose trust-store decision the
    /// worker inherits as `--approve` / `--no-approve`
    /// ([`crate::harness::pi_trust`]).
    pub trust_source: Option<PathBuf>,
    pub pi_trust_default: Option<PiTrustDefault>,
    pub pi_trust_agent_dir: Option<String>,
    /// Explicit propagation across tmux servers with stale environments.
    pub model_resolver: Option<String>,
    pub(crate) route: Option<super::model_resolver::RouteEnvironment>,
    /// Internal launch generation within one node attempt. A lost-dispatch
    /// retry uses the next generation so its launcher and entry-fence paths are
    /// fresh without changing the public attempt number or handshake binding.
    pub launch_generation: u32,
}

/// The resolver may replace candidate args, but it does not own native
/// session identity or the hooks Taskfleet binds to it.
pub(super) fn validate_candidate_session_args(
    selected: &taskfleet_core::SelectedAgentCandidate,
) -> Result<(), CliError> {
    for arg in selected.command.iter().skip(1) {
        let flag = arg.split_once('=').map_or(arg.as_str(), |(name, _)| name);
        let conflicts = match selected.harness.as_str() {
            "pi" => {
                matches!(
                    flag,
                    "--session"
                        | "--session-id"
                        | "--session-dir"
                        | "--continue"
                        | "--resume"
                        | "--fork"
                ) || matches!(arg.as_str(), "-c" | "--no-session")
                    || arg.starts_with("-r")
            }
            // Claude settings can replace the session-bound hooks.
            "claude" => {
                matches!(
                    flag,
                    "--settings" | "--session-id" | "--resume" | "--continue" | "--fork-session"
                ) || arg == "-c"
                    || arg.starts_with("-r")
            }
            _ => continue,
        };
        if conflicts || arg == "--" {
            let description = if selected.harness == "pi" {
                "Pi candidate argv contains Taskfleet-owned session flag"
            } else {
                "Claude candidate argv contains Taskfleet-owned settings/session flag"
            };
            return Err(CliError::user(
                "recorded_agent_session_conflict",
                format!("{description} {arg:?}"),
            ));
        }
    }
    Ok(())
}

/// [`write_agent_launcher`] with resident options: resume a recorded session
/// and/or arm the Pi round marker.
pub fn write_agent_launcher_with(
    run_dir: &Path,
    state_root: &Path,
    selection: &taskfleet_core::AgentSelection,
    run_id: &str,
    node_id: &str,
    attempt: u32,
    options: &LaunchOptions,
) -> Result<AgentLauncher, CliError> {
    let selected = &selection.selected;
    if selected.command.is_empty() {
        return Err(CliError::system(
            "recorded_agent_command_invalid",
            "recorded selected candidate has an empty argv",
        ));
    }
    validate_candidate_session_args(selected)?;
    taskfleet_core::RunId::parse_str(run_id)
        .map_err(|e| CliError::system("recorded_run_id_invalid", e.to_string()))?;
    let node = taskfleet_core::NodeId::parse_str(node_id)
        .map_err(|e| CliError::system("recorded_node_id_invalid", e.to_string()))?;
    let self_exe = crate::self_exec::executable().map_err(|e| {
        CliError::system("io_error", format!("current_exe for worker launcher: {e}"))
    })?;
    let state_root = absolute_path(state_root).map_err(|e| io_error("resolve", state_root, e))?;
    let token = ulid::Ulid::new().to_string();
    let suffix = if options.launch_generation == 0 {
        format!("attempt-{attempt}")
    } else {
        format!("attempt-{attempt}-launch-{}", options.launch_generation)
    };
    let handshake_path = run_dir.join(format!(
        "worker-handshake-{}-attempt-{attempt}.json",
        node.as_str()
    ));
    let pi_session = if selected.harness == "pi" {
        // Keep the live writer in a run-bound private area outside the staging
        // directory that publication renames. This lets Pi start before
        // publication (preserving the live-worker transaction) while never
        // touching Pi's global/default session tree.
        let creating = taskfleet_core::staging_dir(&state_root);
        ensure_private_directory(&creating)?;
        let sessions = creating.join("pi-sessions");
        ensure_private_directory(&sessions)?;
        let dir = sessions.join(run_id);
        ensure_private_directory(&dir)?;
        match &options.resume {
            // A resumed round reopens the exact recorded transcript; the
            // handshake verifies it instead of creating a header.
            Some(ResumeSession::Pi { session_id, path }) => {
                if path != &dir.join(format!("pi-session-{session_id}.jsonl")) {
                    return Err(CliError::system(
                        "resume_session_invalid",
                        "recorded Pi session is not the run-bound transcript",
                    ));
                }
                Some((session_id.clone(), path.clone()))
            }
            Some(ResumeSession::Claude { .. }) => {
                return Err(CliError::system(
                    "resume_session_invalid",
                    "a Pi candidate cannot resume a Claude session",
                ))
            }
            None => {
                let id = uuid::Uuid::new_v4().to_string();
                let path = dir.join(format!("pi-session-{id}.jsonl"));
                Some((id, path))
            }
        }
    } else {
        None
    };
    let resuming = options.resume.is_some();
    // Never delete a resumed transcript on a failed launch: it is the session.
    let mut private_session_guard = PrivateSessionGuard(
        pi_session
            .as_ref()
            .filter(|_| !resuming)
            .map(|(_, path)| path.clone()),
        None,
    );
    match std::fs::symlink_metadata(&handshake_path) {
        Ok(meta) if meta.file_type().is_file() || meta.file_type().is_symlink() => {
            std::fs::remove_file(&handshake_path)
                .map_err(|e| io_error("remove stale handshake", &handshake_path, e))?;
        }
        Ok(_) => {
            return Err(CliError::system(
                "worker_handshake_path_invalid",
                format!(
                    "stale handshake path is not a file: {}",
                    handshake_path.display()
                ),
            ));
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
        Err(e) => return Err(io_error("stat", &handshake_path, e)),
    }
    let inner = run_dir.join(format!("candidate-launch-{}-{suffix}.sh", node.as_str()));
    let outer = run_dir.join(format!("agent-launch-{}-{suffix}.sh", node.as_str()));
    let mut inner_body =
        b"#!/bin/sh\nset -eu\nunset TASKFLEET_CREATOR_SESSION\nunset TASKFLEET_PI_TRUST_DEFAULT\nunset CLAUDE_CODE_MESSAGING_SOCKET CLAUDE_CODE_MESSAGING_TOKEN\n"
            .to_vec();
    if crate::store::isolated(&state_root) {
        let bin = bound_cli_dir(&state_root, &self_exe)?;
        inner_body.extend_from_slice(b"export TASKFLEET_HOME=");
        inner_body.extend_from_slice(&shell_literal_path(&crate::home::logical_root()?));
        inner_body.extend_from_slice(b"\nexport PATH=");
        inner_body.extend_from_slice(&shell_literal_path(&bin));
        inner_body.extend_from_slice(b":\"$PATH\"\n");
    }
    if options.model_resolver.is_some() != options.route.is_some() {
        return Err(CliError::system(
            "io_error",
            "missing or unexpected resolver route handoff",
        ));
    }
    let route_handoff = options
        .route
        .as_ref()
        .map(|route| write_route_handoff(&state_root, route))
        .transpose()?;
    if let Some(handoff) = &route_handoff {
        let quoted = shell_literal_path(handoff.as_ref());
        // A missing/unreadable file or failed assignment stops the launcher
        // before it can claim a live PID or exec with tmux's route.
        inner_body.extend_from_slice(b"set +x +v\n. ");
        inner_body.extend_from_slice(&quoted);
        inner_body.extend_from_slice(b"\n/bin/rm -f -- ");
        inner_body.extend_from_slice(&quoted);
        inner_body.push(b'\n');
    }
    inner_body.extend_from_slice(b"export ");
    inner_body.extend_from_slice(TOKEN_ENV.as_bytes());
    inner_body.push(b'=');
    inner_body.extend_from_slice(shell_literal(&token).as_bytes());
    inner_body.extend_from_slice(b"\n");
    inner_body.extend_from_slice(&shell_command(
        &self_exe,
        &[
            "worker-handshake".into(),
            "--path".into(),
            os_string(&handshake_path)?,
            "--run-id".into(),
            run_id.into(),
            "--node-id".into(),
            node_id.into(),
            "--attempt".into(),
            attempt.to_string(),
            "--pid".into(),
            "$${RAW}".into(),
            "--state-root".into(),
            os_string(&state_root)?,
        ]
        .into_iter()
        .chain(pi_session.as_ref().into_iter().flat_map(|(id, path)| {
            [
                "--pi-session-id".to_string(),
                id.clone(),
                "--pi-session-path".to_string(),
                path.to_string_lossy().into_owned(),
            ]
        }))
        .chain((resuming && pi_session.is_some()).then(|| "--pi-session-resume".to_string()))
        .collect::<Vec<_>>(),
        true,
    ));
    inner_body.extend_from_slice(b"unset ");
    inner_body.extend_from_slice(TOKEN_ENV.as_bytes());
    inner_body.extend_from_slice(b"\n");
    if selected.harness == "pi" {
        // Stable outside the staging directory: publication renames the run tree.
        let control_dir = taskfleet_core::staging_dir(&state_root);
        ensure_private_directory(&control_dir)?;
        let extension = control_dir.join(format!("message-{run_id}.ts"));
        private_session_guard.1 = Some(extension.clone());
        std::fs::write(&extension, include_str!("message-extension.ts"))
            .map_err(|e| io_error("write message adapter", &extension, e))?;
        let socket = control_dir.join(format!("message-{run_id}-{attempt}.sock"));
        inner_body.extend_from_slice(b"export TASKFLEET_MESSAGE_SOCKET=");
        inner_body.extend_from_slice(&shell_literal_path(&socket));
        inner_body.extend_from_slice(b"\nexport TASKFLEET_MESSAGE_SESSION=");
        inner_body.extend_from_slice(
            shell_literal(&pi_session.as_ref().expect("pi session").0).as_bytes(),
        );
        inner_body.extend_from_slice(b"\n");
        // The adapter is bundled with this binary, not loaded from a project.
        inner_body.extend_from_slice(b"export TASKFLEET_MESSAGE_EXTENSION=");
        inner_body.extend_from_slice(&shell_literal_path(&extension));
        inner_body.extend_from_slice(b"\n");
        if let Some(marker) = &options.round_marker {
            inner_body.extend_from_slice(b"export TASKFLEET_ROUND_MARKER=");
            inner_body.extend_from_slice(&shell_literal_path(marker));
            inner_body.extend_from_slice(b"\n");
        }
    }
    let claude_session = if selected.harness == "claude" {
        match &options.resume {
            Some(ResumeSession::Claude { session_id }) => Some(session_id.clone()),
            Some(ResumeSession::Pi { .. }) => {
                return Err(CliError::system(
                    "resume_session_invalid",
                    "a Claude candidate cannot resume a Pi session",
                ))
            }
            None => Some(uuid::Uuid::new_v4().to_string()),
        }
    } else {
        None
    };
    // Pi's project trust prompt would be an unattended worker's first and last
    // screen; pass the decision the person gave the source checkout.
    let pi_trust = if pi_session.is_some() {
        let trust = crate::harness::pi_trust::resolve(
            &selected.command,
            options.trust_source.as_deref(),
            selection.interaction == "autonomous",
            options.pi_trust_default,
            options.pi_trust_agent_dir.as_deref().map(Path::new),
        );
        // Use the same agent directory as the trust lookup. A tmux pane can
        // otherwise inherit stale HOME/PI_CODING_AGENT_DIR from its server.
        if selection.interaction == "autonomous"
            && options.pi_trust_default.is_some()
            && trust != crate::harness::pi_trust::PiTrust::Profile
        {
            if let Some(dir) = options
                .pi_trust_agent_dir
                .as_deref()
                .filter(|dir| Path::new(dir).is_absolute())
            {
                if let Some(checked_dir) = options
                    .route
                    .as_ref()
                    .and_then(|route| route.pi_default_dir())
                {
                    if checked_dir != dir {
                        return Err(CliError::user(
                            "pi_agent_dir_mismatch",
                            "The recorded Pi trust directory differs from the native default checked by the model resolver; set PI_CODING_AGENT_DIR to the recorded directory before retrying.",
                        ));
                    }
                } else {
                    writeln!(
                        inner_body,
                        "export PI_CODING_AGENT_DIR={}",
                        shell_literal(dir)
                    )
                    .unwrap();
                }
            }
        }
        inner_body.extend_from_slice(b"# Pi project trust: ");
        inner_body.extend_from_slice(trust.describe().as_bytes());
        inner_body.push(b'\n');
        trust
    } else {
        crate::harness::pi_trust::PiTrust::Unchanged
    };
    inner_body.extend_from_slice(b"\nexec");
    for arg in &selected.command {
        inner_body.push(b' ');
        inner_body.extend_from_slice(shell_literal(arg).as_bytes());
    }
    if let Some(session) = &claude_session {
        let settings = crate::claude_hooks::settings(
            &self_exe,
            &state_root,
            run_id,
            node_id,
            attempt,
            session,
        );
        // A fresh attempt assigns the id; a resumed round reopens it. Hooks stay
        // bound to the same session either way.
        inner_body.extend_from_slice(if resuming {
            b" --resume ".as_slice()
        } else {
            b" --session-id ".as_slice()
        });
        inner_body.extend_from_slice(shell_literal(session).as_bytes());
        inner_body.extend_from_slice(b" --settings ");
        inner_body.extend_from_slice(shell_literal(&settings.to_string()).as_bytes());
    }
    if pi_session.is_some() {
        inner_body.extend_from_slice(b" --extension \"$TASKFLEET_MESSAGE_EXTENSION\"");
        if let Some(flag) = pi_trust.flag() {
            inner_body.push(b' ');
            inner_body.extend_from_slice(flag.as_bytes());
        }
    }
    if let Some((_, path)) = pi_session.as_ref() {
        inner_body.extend_from_slice(b" --session ");
        inner_body.extend_from_slice(&shell_literal_path(path));
    }
    // Claude's print mode consumes the workmux-supplied prompt and exits;
    // permission policy remains entirely in the user-owned profile argv.
    if selected.harness == "claude" && selection.interaction == "autonomous" {
        inner_body.extend_from_slice(b" --print");
    }
    inner_body.extend_from_slice(b" \"$@\"\n");
    write_executable(&inner, &inner_body)?;

    // Workmux can report success before the pane's login shell consumes the
    // launch line. Record entry independently of the pre-exec PID handshake
    // so a timeout can distinguish lost dispatch from a failure inside it.
    let receipt = absolute_path(&entry_receipt_path(&outer, &token))
        .map_err(|e| io_error("resolve launcher receipt", &outer, e))?;
    // The launcher and a timed-out creator both claim this file exclusively.
    // If the creator wins, even a launch line still queued in the pane cannot
    // start a candidate after rollback has checked for a live worker.
    let mut body = b"#!/bin/sh\nset -euC\n: > ".to_vec();
    body.extend_from_slice(&shell_literal_path(&receipt));
    body.extend_from_slice(
        b"\nset +C\nunset TASKFLEET_RUN_ID TASKFLEET_NODE_ID TASKFLEET_ATTEMPT TASKFLEET_CREATOR_SESSION\n",
    );
    if let Some(resolver) = &options.model_resolver {
        writeln!(
            body,
            "export TASKFLEET_MODEL_RESOLVER={}",
            shell_literal(resolver)
        )
        .unwrap();
    }
    if selected.supports_worker_telemetry_v1() {
        writeln!(body, "export TASKFLEET_RUN_ID={}", shell_literal(run_id)).unwrap();
        writeln!(body, "export TASKFLEET_NODE_ID={}", shell_literal(node_id)).unwrap();
        writeln!(
            body,
            "export TASKFLEET_ATTEMPT={}",
            shell_literal(&attempt.to_string())
        )
        .unwrap();
    }
    if selection.interaction == "autonomous" {
        body.extend_from_slice(b"export TASKFLEET_INTERNAL_WORKER_AWAIT_PUBLICATION=1\nexport TASKFLEET_INTERNAL_WORKER_STATE_ROOT=");
        body.extend_from_slice(&shell_literal_path(&state_root));
        body.extend_from_slice(b"\nexec ");
        body.extend_from_slice(&shell_literal_path(&self_exe));
        body.extend_from_slice(b" run-worker ");
        body.extend_from_slice(shell_literal(run_id).as_bytes());
        body.push(b' ');
        body.extend_from_slice(shell_literal(node_id).as_bytes());
        body.extend_from_slice(b" --attempt ");
        body.extend_from_slice(shell_literal(&attempt.to_string()).as_bytes());
        body.extend_from_slice(b" -- ");
    } else {
        body.extend_from_slice(b"exec ");
    }
    body.extend_from_slice(&shell_literal_path(&inner));
    body.extend_from_slice(b" \"$@\"\n");
    write_executable(&outer, &body)?;

    let launcher = AgentLauncher {
        path: outer
            .canonicalize()
            .map_err(|e| io_error("canonicalize", &outer, e))?,
        handshake_path,
        token,
        run_id: run_id.into(),
        node_id: node_id.into(),
        attempt,
        // A resumed transcript is never this launcher's to delete on rollback.
        pi_session_source_path: pi_session
            .as_ref()
            .filter(|_| !resuming)
            .map(|(_, path)| path.clone()),
        claude_session_id: claude_session.clone(),
        pi_trust: pi_session.as_ref().map(|_| pi_trust.decision()),
        route_handoff: route_handoff.map(std::sync::Arc::new),
    };
    private_session_guard.0 = None;
    private_session_guard.1 = None;
    Ok(launcher)
}

/// Keep route values out of the launcher, argv and published run directory.
/// The file is created privately and consumed once, even for a resumed pane.
fn write_route_handoff(
    state_root: &Path,
    route: &super::model_resolver::RouteEnvironment,
) -> Result<tempfile::TempPath, CliError> {
    use std::os::unix::fs::{DirBuilderExt as _, MetadataExt as _};

    // Not staging state: a crash before consumption may leave a private
    // file, but must not make upgrade admission see an unpublished run.
    let dir = state_root.join(".route-env");
    match std::fs::DirBuilder::new().mode(0o700).create(&dir) {
        Ok(()) => {}
        Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {}
        Err(e) => return Err(io_error("mkdir", &dir, e)),
    }
    let metadata = std::fs::symlink_metadata(&dir).map_err(|e| io_error("stat", &dir, e))?;
    if !metadata.is_dir()
        || metadata.uid() != unsafe { libc::geteuid() }
        || metadata.mode() & 0o077 != 0
    {
        return Err(CliError::system(
            "io_error",
            "route handoff directory is not private",
        ));
    }
    let mut file = tempfile::Builder::new()
        .prefix("attempt-")
        .tempfile_in(&dir)
        .map_err(|e| io_error("create route handoff", &dir, e))?;
    let mut body = Vec::new();
    for (key, value) in route.entries() {
        if let Some(value) = value {
            write!(body, "export {key}=").unwrap();
            body.extend_from_slice(&shell_literal_path(Path::new(value)));
            body.push(b'\n');
        } else {
            writeln!(body, "unset {key}").unwrap();
        }
    }
    file.write_all(&body)
        .map_err(|e| io_error("write route handoff", file.path(), e))?;
    Ok(file.into_temp_path())
}

fn ensure_private_directory(path: &Path) -> Result<(), CliError> {
    let mut builder = std::fs::DirBuilder::new();
    #[cfg(unix)]
    {
        use std::os::unix::fs::DirBuilderExt as _;
        builder.mode(0o700);
    }
    match builder.create(path) {
        Ok(()) => {}
        // Several creators may initialize the common Pi session directory.
        // EEXIST is success only after checking what actually won the race.
        Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {}
        Err(error) => return Err(io_error("mkdir", path, error)),
    }
    if !path
        .symlink_metadata()
        .map_err(|e| io_error("stat", path, e))?
        .is_dir()
    {
        return Err(CliError::system(
            "private_session_path_invalid",
            format!("{} is not a real directory", path.display()),
        ));
    }
    Ok(())
}

fn shell_command(exe: &Path, args: &[String], raw_pid: bool) -> Vec<u8> {
    let mut out = shell_literal_path(exe);
    for arg in args {
        out.push(b' ');
        if raw_pid && arg == "$${RAW}" {
            out.extend_from_slice(b"\"$$\"");
        } else {
            out.extend_from_slice(shell_literal(arg).as_bytes());
        }
    }
    out.push(b'\n');
    out
}

fn os_string(path: &Path) -> Result<String, CliError> {
    path.to_str().map(str::to_owned).ok_or_else(|| {
        CliError::system(
            "agent_launcher_path_invalid",
            format!("path is not UTF-8: {}", path.display()),
        )
    })
}

pub(crate) fn bound_cli_dir(root: &Path, exe: &Path) -> Result<PathBuf, CliError> {
    let bin = crate::store::worker_bin(root, exe)?;
    // A script (not a symlink) fails here if its retained target is gone.
    // Searching PATH past a broken symlink would silently use an old CLI.
    let mut wrapper = b"#!/bin/sh\nexec ".to_vec();
    wrapper.extend_from_slice(&shell_literal_path(exe));
    wrapper.extend_from_slice(b" \"$@\"\n");
    write_executable(&bin.join("taskfleet"), &wrapper)?;
    Ok(bin)
}

fn write_executable(path: &Path, body: &[u8]) -> Result<(), CliError> {
    let temp = path.with_extension(format!("tmp-{}", std::process::id()));
    let result = (|| {
        let mut options = std::fs::OpenOptions::new();
        options.write(true).create_new(true);
        #[cfg(unix)]
        options.mode(0o700);
        let mut file = options
            .open(&temp)
            .map_err(|e| io_error("create", &temp, e))?;
        file.write_all(body)
            .map_err(|e| io_error("write", &temp, e))?;
        file.sync_all().map_err(|e| io_error("sync", &temp, e))?;
        std::fs::rename(&temp, path).map_err(|e| io_error("rename", path, e))?;
        let parent = path.parent().ok_or_else(|| {
            CliError::system("agent_launcher_path_invalid", "launcher path has no parent")
        })?;
        std::fs::File::open(parent)
            .and_then(|dir| dir.sync_all())
            .map_err(|e| io_error("sync", parent, e))
    })();
    if result.is_err() {
        let _ = std::fs::remove_file(&temp);
    }
    result
}

fn entry_receipt_path(launcher: &Path, token: &str) -> PathBuf {
    // Regenerating a launcher for an attempt must not reopen an old fence.
    launcher.with_extension(format!("{token}.entered"))
}

fn decode_handshake(launcher: &AgentLauncher, bytes: &[u8]) -> Result<WorkerHandshake, CliError> {
    let h: WorkerHandshake = serde_json::from_slice(bytes).map_err(|e| {
        CliError::system(
            "worker_handshake_invalid",
            format!("parse {}: {e}", launcher.handshake_path.display()),
        )
    })?;
    if h.schema_version != 1
        || h.run_id != launcher.run_id
        || h.node_id != launcher.node_id
        || h.attempt != launcher.attempt
        || h.token != launcher.token
    {
        return Err(CliError::system(
            "worker_handshake_binding_mismatch",
            "worker handshake did not match this run/node/attempt/token",
        ));
    }
    Ok(h)
}

/// A loaded host can take seconds to let Workmux's pane shell start the
/// launcher, but the handshake budget exists for the candidate after entry.
/// Real Workmux 0.1.290 and tmux 3.4 on a 16-core Linux host gave launcher
/// entry within 423 ms idle and 526 ms with 16 CPU-bound background loops,
/// measured from process start through worktree creation to the entry receipt.
/// The 5 s window is about nine times that loaded maximum; when the handshake
/// timeout is smaller, that timeout bounds the entry wait. Once this window
/// expires without the launcher's exclusive entry receipt, rollback fences the
/// queued command and `run create` retries once.
const LAUNCHER_ENTRY_TIMEOUT_SECS: u64 = 5;

fn launcher_entry_timeout(handshake_timeout: Duration, launch_generation: u32) -> Duration {
    if launch_generation == 0 {
        handshake_timeout.min(Duration::from_secs(LAUNCHER_ENTRY_TIMEOUT_SECS))
    } else {
        // A slow login shell must not fail both attempts: after the first
        // fence and verified cleanup, the retry gets the full caller budget.
        handshake_timeout
    }
}

/// `Ok(true)` once the launcher claimed its entry receipt, `Ok(false)` when
/// the short entry window elapsed first. An I/O error grants no inference.
fn await_launcher_entry(launcher: &AgentLauncher, timeout: Duration) -> Result<bool, CliError> {
    let receipt = launcher.entry_receipt();
    let deadline = Instant::now() + timeout;
    loop {
        match std::fs::symlink_metadata(&receipt) {
            Ok(_) => return Ok(true),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => return Err(io_error("stat", &receipt, e)),
        }
        if Instant::now() >= deadline {
            return Ok(false);
        }
        std::thread::sleep(Duration::from_millis(10));
    }
}

pub(super) fn await_handshake(
    launcher: &AgentLauncher,
    timeout: Duration,
) -> Result<WorkerHandshake, CliError> {
    let deadline = Instant::now() + timeout;
    loop {
        match std::fs::read(&launcher.handshake_path) {
            Ok(bytes) => {
                let h = decode_handshake(launcher, &bytes)?;
                verify_identity(h.pid, h.start_time, &h.start_identity)?;
                return Ok(h);
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => return Err(io_error("read", &launcher.handshake_path, e)),
        }
        if Instant::now() >= deadline {
            return Err(CliError::system(
                "worker_handshake_timeout",
                format!("worker did not publish a PID handshake within {timeout:?}"),
            ));
        }
        std::thread::sleep(Duration::from_millis(20));
    }
}

pub fn verify_identity(pid: u32, start_time: u64, start_identity: &str) -> Result<(), CliError> {
    if crate::supervise::pid_file::to_pid_t(pid).is_none() {
        return Err(CliError::system(
            "agent_pid_invalid",
            format!("worker handshake contained invalid PID {pid}"),
        ));
    }
    // The kernel identity decides; the seconds value can move with a
    // wall-clock step between the handshake and this check.
    let recorded =
        crate::supervise::watchdog::RecordedStart::new(Some(start_time), Some(start_identity));
    if recorded.matches(pid) != Some(true) || !crate::supervise::pid_file::pid_alive(pid) {
        return Err(CliError::system(
            "worker_handshake_identity_mismatch",
            format!("worker PID {pid} exited or its start identity changed before publication"),
        ));
    }
    Ok(())
}

/// A model rejection is not a transient tmux or Git launch failure.
#[derive(Debug)]
pub enum LaunchFailure {
    Launch(CliError),
    Model(super::model_resolver::Rejected),
}

impl From<CliError> for LaunchFailure {
    fn from(error: CliError) -> Self {
        Self::Launch(error)
    }
}

/// Native materialization. The launcher handshake supplies the stable pane ID
/// from inside the live pane. With a resolver, build the launcher only after it
/// approves a concrete selection in the actual worktree. A launcher-entry
/// timeout whose rollback is fully verified is retried once under the same
/// request, run and attempt, using a fresh launcher generation.
pub fn materialize_native(
    req: &SpawnRequest<'_>,
    run_dir: &Path,
    resolver: Option<&str>,
    selection: &mut taskfleet_core::AgentSelection,
    mut build: impl FnMut(
        &taskfleet_core::AgentSelection,
        Option<super::model_resolver::RouteEnvironment>,
        u32,
    ) -> Result<AgentLauncher, CliError>,
) -> Result<(SpawnOutcome, AgentLauncher, Option<String>), LaunchFailure> {
    if let Some(attempt) = req.direct_attempt {
        let intent = super::direct::intent(run_dir, attempt);
        if path_presence(&intent) != Some(false) {
            return Err(CliError::user(
                "direct_creation_retained",
                format!(
                    "direct attempt is retained at {}; inspect it before retrying",
                    intent.display()
                ),
            )
            .with_details(serde_json::json!({"intent": intent, "retry_safe": false}))
            .into());
        }
        validate_request(req)?;
        let direct_build =
            |selection: &taskfleet_core::AgentSelection, route| build(selection, route, 0);
        return super::direct::materialize(
            req,
            run_dir,
            attempt,
            resolver,
            selection,
            direct_build,
        );
    }
    // Reject a reused branch before writing attempt-bound launch files. A
    // supervisor retry of the same attempt must not replace a retained
    // checkout's handshake or Pi control files. Legacy unit fixtures stub the
    // whole materializer, including its Git preflight.
    if !cfg!(test) || resolver.is_some() || std::env::var_os("TASKFLEET_CREATE_SH").is_none() {
        validate_request(req)?;
    }
    let mut model = None;
    let mut approved_route: Option<super::model_resolver::RouteEnvironment> = None;
    let mut first_attempt = None;
    let mut launch_generation = 0u32;
    loop {
        let mut launch: Option<AgentLauncher> = None;
        let result: Result<SpawnOutcome, LaunchFailure> = (|| {
            if let Some(resolver) = resolver {
                let gate = LaunchGate::new(run_dir)?;
                let agent = os_string(&gate.waiting)?;
                let mut resolved_model = None;
                let result = materialize(req, &agent, launch_generation, |cwd| {
                    let route = if let Some(route) = approved_route.clone() {
                        route
                    } else {
                        let approved =
                            super::model_resolver::resolve(resolver, selection, cwd, None)
                                .map_err(LaunchFailure::Model)?;
                        resolved_model = Some(approved.model);
                        approved_route = Some(approved.route.clone());
                        approved.route
                    };
                    let launcher = build(selection, Some(route), launch_generation)?;
                    launch = Some(launcher.clone());
                    gate.open(cwd, &launcher)?;
                    Ok(launcher)
                });
                if let Some(resolved) = resolved_model {
                    model = Some(resolved);
                }
                result
            } else {
                let launcher = build(selection, None, launch_generation)?;
                let agent = os_string(launcher.path())?;
                launch = Some(launcher.clone());
                #[cfg(test)]
                let fixture = test_script_materialize(req, &agent);
                #[cfg(not(test))]
                let fixture: Option<Result<SpawnOutcome, CliError>> = None;
                fixture.map_or_else(
                    || materialize(req, &agent, launch_generation, |_| Ok(launcher)),
                    |r| r.map_err(Into::into),
                )
            }
        })();
        match result {
            Ok(outcome) => {
                let launcher = launch.expect("successful spawn built a launcher");
                if launch_generation > 0 {
                    if let Err(error) =
                        record_launch_retry(run_dir, &launcher, first_attempt.take())
                    {
                        drop(outcome);
                        launcher.cleanup_private_session();
                        return Err(error.into());
                    }
                }
                return Ok((outcome, launcher, model));
            }
            Err(mut error) => {
                let retry_candidate = req.lost_launch_retry == LostLaunchRetry::Once
                    && launch_generation == 0
                    && matches!(&error, LaunchFailure::Launch(e) if e.code == "worker_handshake_timeout");
                if let Some(launcher) = launch.take() {
                    match &mut error {
                        LaunchFailure::Launch(e) if e.code == "worker_handshake_timeout" => {
                            describe_private_timeout_cleanup(launcher, e);
                        }
                        _ => launcher.cleanup_private_session(),
                    }
                }
                if retry_candidate {
                    if let LaunchFailure::Launch(e) = &error {
                        if lost_launch_cleanup_verified(e) {
                            first_attempt = Some(launch_first_attempt_summary(e));
                            launch_generation = 1;
                            continue;
                        }
                    }
                }
                if let LaunchFailure::Launch(e) = &mut error {
                    let attempts = launch_generation + 1;
                    let mut details = match e.details.take() {
                        Some(values) if values.is_object() => *values,
                        _ => serde_json::json!({}),
                    };
                    if let Some(map) = details.as_object_mut() {
                        map.insert("launch_attempts".into(), serde_json::json!(attempts));
                        if let Some(first) = first_attempt.take() {
                            map.insert("first_attempt".into(), first);
                        }
                    }
                    e.details = Some(Box::new(details));
                    if attempts > 1 {
                        e.message = format!("{} Two launch attempts were made.", e.message);
                    }
                }
                return Err(error);
            }
        }
    }
}

fn lost_launch_cleanup_verified(error: &CliError) -> bool {
    let Some(details) = error.details.as_deref() else {
        return false;
    };
    details["launch_phase"] == "launcher_entry_unobserved"
        && details["launcher_fenced"] == true
        && details["workmux_close_accepted"] == true
        && details["checkout_panes"] == "absent"
        && details["late_handshake"] == "absent"
        && details["worktree"]["state"] == "absent"
        && details["branch"]["state"] == "absent"
        && details["private_launcher_remaining"]
            .as_array()
            .is_some_and(Vec::is_empty)
}

fn launch_first_attempt_summary(error: &CliError) -> serde_json::Value {
    let details = error.details.as_deref().unwrap_or(&serde_json::Value::Null);
    serde_json::json!({
        "launch_phase": details["launch_phase"],
        "launcher_fenced": details["launcher_fenced"],
        "workmux_close_accepted": details["workmux_close_accepted"],
        "checkout_panes": details["checkout_panes"],
        "late_handshake": details["late_handshake"],
        "worktree": details["worktree"],
        "branch": details["branch"],
        "launcher_entry_timeout_ms": details["launcher_entry_timeout_ms"],
        "handshake_timeout_secs": details["handshake_timeout_secs"],
    })
}

/// The successful second launch is visible in the run's event log. The first
/// attempt's launcher and entry receipt stay in the run directory as evidence.
fn record_launch_retry(
    run_dir: &Path,
    launcher: &AgentLauncher,
    first_attempt: Option<serde_json::Value>,
) -> Result<(), CliError> {
    let id = taskfleet_core::RunId::parse_str(&launcher.run_id)
        .map_err(|e| CliError::system("recorded_run_id_invalid", e.to_string()))?;
    let paths = taskfleet_core::RunPaths::from_validated(run_dir, id).map_err(super::from_core)?;
    taskfleet_core::append_and_apply_event(
        &paths,
        "worker.launch_retried",
        None,
        None,
        serde_json::json!({
            "node_id": launcher.node_id,
            "attempt": launcher.attempt,
            "launch_generation": 1,
            "launch_attempts": 2,
            "first_attempt": first_attempt.unwrap_or(serde_json::Value::Null),
        }),
    )
    .map_err(super::from_core)?;
    Ok(())
}

fn describe_private_timeout_cleanup(launcher: AgentLauncher, error: &mut CliError) {
    let mut artifacts = launcher.private_session_files();
    if let Some(parent) = launcher
        .pi_session_source_path
        .as_deref()
        .and_then(Path::parent)
    {
        artifacts.push(parent.to_path_buf());
    }
    if let Some(path) = &launcher.route_handoff {
        artifacts.push(path.as_ref().to_path_buf());
    }
    let mut details = error
        .details
        .take()
        .unwrap_or_else(|| Box::new(serde_json::json!({})));
    // A worker that gained a handshake late might have written a transcript.
    // Do not discard it without proof the candidate never started.
    if details["launcher_fenced"] == true
        && details["workmux_close_accepted"] == true
        && details["checkout_panes"] == "absent"
        && details["late_handshake"] == "absent"
    {
        launcher.cleanup_private_session();
    }
    drop(launcher); // Unlink any unused private route handoff first.
    let remaining: Vec<_> = artifacts.into_iter().filter_map(|path| {
        let state = path_presence(&path);
        (state != Some(false)).then(|| serde_json::json!({"path": path.display().to_string(), "state": presence_label(state)}))
    }).collect();
    details["private_launcher_remaining"] = serde_json::json!(remaining);
    error.details = Some(details);
}

/// Workmux owns checkout creation and starts the pane as part of `add`. Keep
/// that pane parked until `workmux path` identifies the actual checkout and the
/// resolver succeeds there. No handshake or harness runs while it is parked.
pub(super) struct LaunchGate {
    _dir: tempfile::TempDir,
    pub(super) waiting: PathBuf,
    ready: PathBuf,
}

impl LaunchGate {
    pub(super) fn new(parent: &Path) -> Result<Self, CliError> {
        let dir = tempfile::Builder::new()
            .prefix("launch-")
            .tempdir_in(parent)
            .map_err(|e| io_error("create launch gate", parent, e))?;
        let path = dir
            .path()
            .canonicalize()
            .map_err(|e| io_error("resolve launch gate", dir.path(), e))?;
        let waiting = path.join("wait");
        let ready = path.join("ready");
        let ready_literal = shell_literal(&os_string(&ready)?);
        let script = format!("#!/bin/sh\nset -eu\nremaining=1200\nwhile [ ! -x {ready_literal} ]; do\n    [ \"$remaining\" -gt 0 ] && [ -x \"$0\" ] || exit 1\n    remaining=$((remaining - 1))\n    /bin/sleep 0.1\ndone\nexec {ready_literal} \"$@\"\n");
        write_executable(&waiting, script.as_bytes())?;
        Ok(Self {
            _dir: dir,
            waiting,
            ready,
        })
    }

    fn open(&self, cwd: &Path, launcher: &AgentLauncher) -> Result<(), CliError> {
        self.release(cwd, launcher, None)
    }

    pub(super) fn release(
        &self,
        cwd: &Path,
        launcher: &AgentLauncher,
        direct_input: Option<(&Path, &str)>,
    ) -> Result<(), CliError> {
        let cwd = shell_literal(&os_string(cwd)?);
        let launcher = shell_literal(&os_string(launcher.path())?);
        let input = match direct_input {
            // The sentinel preserves trailing newlines through command substitution.
            Some((path, pane)) => format!(
                "[ \"${{TMUX_PANE:-}}\" = {} ] || exit 1\nprompt=$(/bin/cat -- {} && printf .)\nset -- -- \"${{prompt%.}}\"\n",
                shell_literal(pane), shell_literal(&os_string(path)?)
            ),
            None => String::new(),
        };
        let script = format!(
            "#!/bin/sh\nset -eu\n[ . -ef {cwd} ] || exit 1\n{input}exec {launcher} \"$@\"\n"
        );
        write_executable(&self.ready, script.as_bytes())
    }
}

#[cfg(test)]
fn test_script_materialize(
    req: &SpawnRequest<'_>,
    agent: &str,
) -> Option<Result<SpawnOutcome, CliError>> {
    #[derive(serde::Deserialize)]
    struct FixtureOutcome {
        branch: String,
        worktree_path: String,
        tmux_window: String,
        agent_pid_hint: i64,
        #[serde(default)]
        tmux_socket: Option<String>,
        #[serde(default)]
        tmux_session: Option<String>,
        #[serde(default)]
        tmux_window_id: Option<String>,
        #[serde(default)]
        tmux_pane_id: Option<String>,
    }
    let script = std::env::var_os("TASKFLEET_CREATE_SH")?;
    let mut command = Command::new(script);
    if let Some(cwd) = req.cwd {
        command.current_dir(cwd);
    }
    command.args(["--type", req.kind]);
    // Legacy supervisor fixtures launch their own sleeping worker. The one
    // launcher-boundary test opts in with an explicit test self executable.
    if std::env::var_os("TASKFLEET_TEST_SELF_EXE").is_some() {
        command.args(["--agent", agent]);
    }
    if let Some(session) = req.parent_session {
        command.args(["--parent-session", session]);
    }
    if let Some(base) = req.base_ref.or(req.source_branch) {
        command.args(["--base", base]);
    }
    command.arg(req.branch).arg(req.prompt_file);
    let output = match command.output() {
        Ok(output) => output,
        Err(e) => return Some(Err(CliError::system("spawn_failed", e.to_string()))),
    };
    if !output.status.success() {
        return Some(Err(CliError::system(
            "create_sh_error_workmux-add-failed",
            String::from_utf8_lossy(&output.stderr).into_owned(),
        )));
    }
    Some(
        serde_json::from_slice::<FixtureOutcome>(&output.stdout)
            .map(|o| SpawnOutcome {
                branch: o.branch,
                worktree_path: o.worktree_path,
                tmux_window: o.tmux_window,
                agent_pid_hint: o.agent_pid_hint,
                agent_start_time: crate::supervise::watchdog::pid_start_time(
                    u32::try_from(o.agent_pid_hint).unwrap_or_default(),
                )
                .unwrap_or_default(),
                agent_start_identity: crate::supervise::watchdog::pid_start_identity(
                    u32::try_from(o.agent_pid_hint).unwrap_or_default(),
                )
                .unwrap_or_default(),
                tmux_socket: o.tmux_socket,
                tmux_session: o.tmux_session,
                tmux_window_id: o.tmux_window_id,
                tmux_pane_id: o.tmux_pane_id,
                tmux_server_pid: None,
                tmux_server_pid_start_secs: None,
                tmux_server_pid_start_identity: None,
                tmux_server_marker: None,
                pi_session_id: None,
                pi_session_path: None,
                pi_session_cwd: None,
                rollback: None,
                direct: None,
            })
            .map_err(|e| CliError::system("create_sh_unparseable_stdout", e.to_string())),
    )
}

fn materialize(
    req: &SpawnRequest<'_>,
    agent: &str,
    launch_generation: u32,
    launcher_for: impl FnOnce(&Path) -> Result<AgentLauncher, LaunchFailure>,
) -> Result<SpawnOutcome, LaunchFailure> {
    let cwd = req.cwd.unwrap_or_else(|| Path::new("."));
    let parent_session = req.parent_session;
    let session = ensure_session(parent_session, cwd)?;
    let mut rollback = Rollback::new(req, cwd);

    let mut args = vec![
        "add".into(),
        req.branch.into(),
        "-b".into(),
        "-P".into(),
        os_string(req.prompt_file)?,
        "-a".into(),
        agent.into(),
    ];
    if let Some(s) = parent_session {
        args.extend(["--parent-session".into(), s.into()]);
    }
    if let Some(base) = req.base_ref.or(req.source_branch) {
        args.extend(["--base".into(), base.into()]);
    }
    if let Some(layout) = req.layout {
        args.extend(["-l".into(), layout.into()]);
    }
    if req.no_hooks {
        args.push("--no-hooks".into());
    }
    // `workmux add` may fail after creating a branch/worktree/window. Arm the
    // rollback before spawning it so a non-zero exit receives the same complete
    // cleanup as every later failure.
    rollback.workmux_added = true;
    let add = command_output("workmux", &args, cwd, "workmux_add_failed")?;
    if !add.status.success() {
        return Err(CliError::user(
            "workmux_add_failed",
            format!(
                "workmux add exited {:?}: {}",
                add.status.code(),
                String::from_utf8_lossy(&add.stderr).trim()
            ),
        )
        .into());
    }

    let path_out = command_output(
        "workmux",
        &["path".into(), req.branch.into()],
        cwd,
        "worktree_path_unresolved",
    )?;
    let worktree = text_stdout(&path_out, "worktree_path_unresolved")?
        .trim()
        .to_string();
    if worktree.is_empty() || !Path::new(&worktree).is_dir() {
        return Err(CliError::system(
            "worktree_path_unresolved",
            "workmux path did not return an existing directory",
        )
        .into());
    }
    rollback.worktree_path = Some(worktree.clone());
    let launcher = launcher_for(Path::new(&worktree))?;

    let handshake_timeout = Duration::from_secs(u64::from(req.agent_startup_timeout));
    let entry_timeout = launcher_entry_timeout(handshake_timeout, launch_generation);
    let entered = match await_launcher_entry(&launcher, entry_timeout) {
        Ok(entered) => entered,
        Err(error) => {
            let error = CliError::system(
                "worker_handshake_timeout",
                format!("could not observe launcher entry: {}", error.message),
            )
            .with_details(serde_json::json!({
                "launcher_entry_timeout_ms": entry_timeout.as_millis(),
                "handshake_timeout_secs": req.agent_startup_timeout,
            }));
            return Err(rollback
                .after_handshake_timeout(error, &launcher, &worktree)
                .into());
        }
    };
    if !entered {
        let error = CliError::system(
            "worker_handshake_timeout",
            format!(
                "worker did not enter the launcher within {entry_timeout:?} (PID handshake timeout {handshake_timeout:?})"
            ),
        )
        .with_details(serde_json::json!({
            "launcher_entry_timeout_ms": entry_timeout.as_millis(),
            "handshake_timeout_secs": req.agent_startup_timeout,
        }));
        return Err(rollback
            .after_handshake_timeout(error, &launcher, &worktree)
            .into());
    }
    let handshake = match await_handshake(&launcher, handshake_timeout) {
        Err(error) if error.code == "worker_handshake_timeout" => {
            return Err(rollback
                .after_handshake_timeout(error, &launcher, &worktree)
                .into());
        }
        result => result?,
    };
    // The helper returns immediately and the shell execs the candidate with the
    // same PID. A short settle window makes missing and immediate-exit commands
    // fail privately instead of publishing a stillborn node.
    std::thread::sleep(Duration::from_millis(100));
    verify_identity(
        handshake.pid,
        handshake.start_time,
        &handshake.start_identity,
    )?;
    let pane = handshake.tmux_pane_id.clone();
    // Workmux is the sole owner of display naming, including its layered
    // `window_prefix` configuration. Record what it actually created; the
    // stable ids below, not a Taskfleet-generated name, own later operations.
    let window = query_tmux_window(&pane, &session, cwd, false)?;
    if req.require_server_identity
        && (window.identity.socket.as_deref().is_none_or(str::is_empty)
            || window.server_pid.is_none()
            || window.server_pid_start_secs.is_none()
            || window.server_pid_start_identity.is_none())
    {
        return Err(CliError::system(
            "tmux_server_identity_unavailable",
            "persistent tmux retention requires an exact socket, server PID, and PID start identity",
        ).into());
    }

    let dest = Path::new(&worktree)
        .join("history/.worktree")
        .join(format!("{}.md", req.branch));
    if let Some(parent) = dest.parent() {
        std::fs::create_dir_all(parent).map_err(|e| io_error("mkdir", parent, e))?;
    }
    std::fs::copy(req.prompt_file, &dest).map_err(|e| io_error("copy", &dest, e))?;
    verify_identity(
        handshake.pid,
        handshake.start_time,
        &handshake.start_identity,
    )?;
    Ok(SpawnOutcome {
        branch: req.branch.into(),
        worktree_path: worktree,
        tmux_window: window.name,
        agent_pid_hint: i64::from(handshake.pid),
        agent_start_time: handshake.start_time,
        agent_start_identity: handshake.start_identity,
        tmux_socket: window.identity.socket,
        tmux_session: Some(session),
        tmux_window_id: Some(window.identity.window_id),
        tmux_pane_id: Some(pane),
        tmux_server_pid: window.server_pid,
        tmux_server_pid_start_secs: window.server_pid_start_secs,
        tmux_server_pid_start_identity: window.server_pid_start_identity,
        tmux_server_marker: window.server_marker,
        pi_session_id: handshake.pi_session_id,
        pi_session_path: handshake.pi_session_path,
        pi_session_cwd: handshake.pi_session_cwd,
        rollback: Some(rollback),
        direct: None,
    })
}

/// A resident round's resume launch (ADR 0003): the next attempt starts in
/// the existing worktree, never through `workmux add`, which would mint a new
/// branch and worktree.
pub struct ResumeRequest<'a> {
    /// Attempt-bound launcher generated with [`LaunchOptions::resume`].
    pub launcher: &'a AgentLauncher,
    /// The worker's existing worktree (the new attempt's cwd).
    pub worktree: &'a Path,
    /// First input of the new attempt (the relayed message with its preamble).
    pub message: &'a str,
    /// The previous attempt's recorded display; reused when it still exists.
    pub recorded: Option<&'a TmuxIdentity>,
    /// Display name for a fresh window (the previous workmux-chosen name).
    pub window_name: &'a str,
    /// Session that hosts the worker (recreated when absent).
    pub session: &'a str,
    /// Directory tmux commands run from (the source repository).
    pub cwd: &'a Path,
    pub agent_startup_timeout: u32,
    pub require_server_identity: bool,
    pub direct_launch: bool,
}

/// Start the next attempt of a resident worker in its existing worktree.
///
/// The previous attempt has a recorded exit. When its exact pane still exists
/// (same window id on the run's tmux server), the new attempt replaces the
/// pane's leftover process with `respawn-pane -k`, keeping one display per
/// worker; otherwise a new detached window opens in the recorded session.
/// Identity comes only from the launcher's PID handshake, as for a fresh spawn.
pub fn materialize_resume(req: &ResumeRequest<'_>) -> Result<SpawnOutcome, CliError> {
    if req.message.starts_with('-') || req.message.trim().is_empty() {
        return Err(CliError::system(
            "resume_message_invalid",
            "resume input must be nonblank and must not start with '-'",
        ));
    }
    let session = ensure_session(Some(req.session), req.cwd)?;
    let launcher = os_string(req.launcher.path())?;
    let worktree = os_string(req.worktree)?;
    // Reuse the previous attempt's pane only when its whole recorded identity
    // still holds on this server: socket, session, window, and the server
    // process itself (pid and start time). After a tmux restart pane and window
    // ids repeat, and `respawn-pane -k` on a recycled id would kill an
    // unrelated pane; anything unproven gets a new window instead.
    let reusable = req.recorded.and_then(|identity| {
        let pane = identity.pane_id.as_deref().filter(|p| !p.is_empty())?;
        let recorded_pid = identity.server_pid?;
        let out = command_output(
            "tmux",
            &[
                "display-message".into(),
                "-p".into(),
                "-t".into(),
                pane.into(),
                "#{socket_path}\t#{session_name}\t#{window_id}\t#{pid}".into(),
            ],
            req.cwd,
            "tmux_probe_failed",
        )
        .ok()
        .filter(|out| out.status.success())?;
        let text = String::from_utf8_lossy(&out.stdout);
        let mut fields = text.trim_end_matches(['\r', '\n']).split('\t');
        let (socket, session, window, pid) = (
            fields.next()?,
            fields.next()?,
            fields.next()?,
            fields.next()?.parse::<u32>().ok()?,
        );
        let same_server = pid == recorded_pid
            && crate::supervise::watchdog::RecordedStart::new(
                identity.server_pid_start_secs,
                identity.server_pid_start_identity.as_deref(),
            )
            .matches(pid)
                == Some(true)
            && identity.socket.as_deref().is_none_or(|s| s == socket);
        (same_server && session == identity.session && window == identity.window_id)
            .then(|| pane.to_string())
    });
    // A resumed round's worker runs as the pane's own process, so keep a dead
    // pane: evidence capture reads its final history at the terminal
    // transition, and the next round respawns it.
    let keep_dead_pane = |pane: &str| {
        command_output(
            "tmux",
            &[
                "set-option".into(),
                "-p".into(),
                "-t".into(),
                pane.into(),
                "remain-on-exit".into(),
                "on".into(),
            ],
            req.cwd,
            "tmux_setup_failed",
        )
    };
    if let Some(pane) = &reusable {
        let _ = keep_dead_pane(pane);
    }
    let started = match &reusable {
        Some(pane) => command_output(
            "tmux",
            &[
                "respawn-pane".into(),
                "-k".into(),
                "-t".into(),
                pane.clone(),
                "-c".into(),
                worktree.clone(),
                launcher.clone(),
                req.message.into(),
            ],
            req.cwd,
            "resume_launch_failed",
        )?,
        None => command_output(
            "tmux",
            &[
                "new-window".into(),
                "-d".into(),
                "-P".into(),
                "-F".into(),
                "#{pane_id}".into(),
                "-t".into(),
                format!("{session}:"),
                "-n".into(),
                req.window_name.into(),
                "-c".into(),
                worktree.clone(),
                launcher.clone(),
                req.message.into(),
            ],
            req.cwd,
            "resume_launch_failed",
        )?,
    };
    if reusable.is_none() && started.status.success() {
        let pane = String::from_utf8_lossy(&started.stdout).trim().to_string();
        if !pane.is_empty() {
            let _ = keep_dead_pane(&pane);
        }
    }
    if !started.status.success() {
        return Err(CliError::system(
            "resume_launch_failed",
            format!(
                "tmux could not start the resumed worker: {}",
                String::from_utf8_lossy(&started.stderr).trim()
            ),
        ));
    }
    let launched_pane = reusable
        .clone()
        .or_else(|| Some(String::from_utf8_lossy(&started.stdout).trim().to_string()))
        .filter(|p| p.starts_with('%'));
    // From here on a process is running in the launched pane. Any failure must
    // stop it before returning: an unrecorded worker would otherwise keep
    // writing to the worktree while the node still describes the old attempt.
    let mut handshaken: Option<WorkerHandshake> = None;
    let result = resume_after_launch(req, &session, &worktree, &mut handshaken);
    if result.is_err() {
        if let Some(h) = &handshaken {
            if verify_identity(h.pid, h.start_time, &h.start_identity).is_ok() {
                unsafe { libc::kill(h.pid as libc::pid_t, libc::SIGTERM) };
            }
        }
        if let Some(pane) = &launched_pane {
            let _ = command_output(
                "tmux",
                &["kill-pane".into(), "-t".into(), pane.clone()],
                req.cwd,
                "resume_rollback",
            );
        }
    }
    result
}

fn resume_after_launch(
    req: &ResumeRequest<'_>,
    session: &str,
    worktree: &str,
    handshaken: &mut Option<WorkerHandshake>,
) -> Result<SpawnOutcome, CliError> {
    let handshake = await_handshake(
        req.launcher,
        Duration::from_secs(u64::from(req.agent_startup_timeout)),
    )?;
    *handshaken = Some(handshake.clone());
    std::thread::sleep(Duration::from_millis(100));
    verify_identity(
        handshake.pid,
        handshake.start_time,
        &handshake.start_identity,
    )?;
    let pane = handshake.tmux_pane_id.clone();
    let window = query_tmux_window(&pane, session, req.cwd, req.direct_launch)?;
    if (req.require_server_identity || req.direct_launch)
        && (window.identity.socket.as_deref().is_none_or(str::is_empty)
            || window.server_pid.is_none()
            || window.server_pid_start_secs.is_none()
            || window.server_pid_start_identity.is_none())
    {
        return Err(CliError::system(
            "tmux_server_identity_unavailable",
            "persistent tmux retention requires an exact socket, server PID, and PID start identity",
        ));
    }
    Ok(SpawnOutcome {
        branch: String::new(),
        worktree_path: worktree.to_string(),
        tmux_window: window.name,
        agent_pid_hint: i64::from(handshake.pid),
        agent_start_time: handshake.start_time,
        agent_start_identity: handshake.start_identity,
        tmux_socket: window.identity.socket,
        tmux_session: Some(session.to_string()),
        tmux_window_id: Some(window.identity.window_id),
        tmux_pane_id: Some(pane),
        tmux_server_pid: window.server_pid,
        tmux_server_pid_start_secs: window.server_pid_start_secs,
        tmux_server_pid_start_identity: window.server_pid_start_identity,
        tmux_server_marker: window.server_marker,
        pi_session_id: handshake.pi_session_id,
        pi_session_path: handshake.pi_session_path,
        pi_session_cwd: handshake.pi_session_cwd,
        rollback: None,
        direct: None,
    })
}

fn validate_request(req: &SpawnRequest<'_>) -> Result<(), CliError> {
    if !req.prompt_file.is_file() {
        return Err(CliError::user(
            "prompt_file_not_readable",
            format!("prompt file is not readable: {}", req.prompt_file.display()),
        ));
    }
    let cwd = req.cwd.unwrap_or_else(|| Path::new("."));
    command_ok(
        "git",
        &[
            "check-ref-format".into(),
            "--branch".into(),
            req.branch.into(),
        ],
        cwd,
        "invalid_branch_name",
    )?;
    let exists = command_output(
        "git",
        &[
            "show-ref".into(),
            "--verify".into(),
            "--quiet".into(),
            format!("refs/heads/{}", req.branch),
        ],
        cwd,
        "git_preflight_failed",
    )?;
    match exists.status.code() {
        Some(0) => {
            return Err(CliError::user(
                "branch_exists",
                format!("branch already exists: {}", req.branch),
            ))
        }
        Some(1) => {} // Git positively checked the exact ref and did not find it.
        _ => {
            return Err(CliError::system(
                "git_preflight_failed",
                format!(
                    "could not verify whether branch {} exists: {}",
                    req.branch,
                    String::from_utf8_lossy(&exists.stderr).trim()
                ),
            ))
        }
    }
    if let Some(base) = req.base_ref.or(req.source_branch) {
        command_ok(
            "git",
            &[
                "rev-parse".into(),
                "--verify".into(),
                "--quiet".into(),
                format!("{base}^{{commit}}"),
            ],
            cwd,
            "base_ref_not_found",
        )?;
    }
    Ok(())
}

#[cfg(target_os = "linux")]
pub(crate) fn current_tmux_session_name() -> Result<String, CliError> {
    if std::env::var_os("TMUX").is_none() {
        return Err(CliError::user(
            "no_tmux_session",
            "run create must be inside tmux or use --headless/--tmux-session",
        ));
    }
    let bin = std::env::var_os("TMUX_BIN").unwrap_or_else(|| "tmux".into());
    let out = crate::multiplexer::tmux::command(bin)
        .args(["display-message", "-p", "#{session_name}"])
        .output()
        .map_err(|e| CliError::system("no_tmux_session", e.to_string()))?;
    let name = text_stdout(&out, "no_tmux_session")?.trim().to_string();
    if !out.status.success() || name.is_empty() {
        return Err(CliError::user(
            "no_tmux_session",
            "cannot resolve the current tmux session; use --headless/--tmux-session",
        ));
    }
    Ok(name)
}

pub(super) fn ensure_session(parent: Option<&str>, cwd: &Path) -> Result<String, CliError> {
    #[cfg(target_os = "linux")]
    {
        let _server_lock = crate::linux_lifetime::tmux_lock()?;
        let mut bootstrap = None;
        if !linux_server_alive(cwd)? {
            bootstrap = Some(crate::linux_lifetime::start_tmux(cwd)?);
            wait_linux_server(cwd)?;
        }
        let mut result = ensure_session_existing(parent, cwd);
        // A sibling's last-session teardown can end the server after our
        // initial probe. Recreate only through the manager, once, while still
        // holding the creator lock. -N forbids a caller-cgroup replacement.
        if result.is_err() && !linux_server_alive(cwd)? {
            // Do not stop the vanished first generation after starting another.
            if let Some(first) = &mut bootstrap {
                first.commit();
            }
            bootstrap = Some(crate::linux_lifetime::start_tmux(cwd)?);
            wait_linux_server(cwd)?;
            result = ensure_session_existing(parent, cwd);
        }
        if result.is_ok() {
            if let Some(bootstrap) = &mut bootstrap {
                bootstrap.commit();
            }
        }
        result
    }
    #[cfg(not(target_os = "linux"))]
    ensure_session_existing(parent, cwd)
}

#[cfg(target_os = "linux")]
fn linux_server_alive(cwd: &Path) -> Result<bool, CliError> {
    command_output(
        "tmux",
        &["show-options".into(), "-s".into(), "exit-empty".into()],
        cwd,
        "tmux_probe_failed",
    )
    .map(|out| out.status.success())
}

#[cfg(target_os = "linux")]
fn wait_linux_server(cwd: &Path) -> Result<(), CliError> {
    let deadline = Instant::now() + Duration::from_secs(10);
    while !linux_server_alive(cwd)? {
        if Instant::now() >= deadline {
            return Err(CliError::system("linux_tmux_service_failed", "Taskfleet tmux user service did not publish its runtime socket; inspect journalctl --user -u 'taskfleet-tmux-*'"));
        }
        std::thread::sleep(Duration::from_millis(20));
    }
    Ok(())
}

fn ensure_session_existing(parent: Option<&str>, cwd: &Path) -> Result<String, CliError> {
    if let Some(session) = parent {
        let probe = command_output(
            "tmux",
            &["has-session".into(), "-t".into(), session.into()],
            cwd,
            "parent_session_uncreatable",
        )?;
        if !probe.status.success() {
            let made = command_output(
                "tmux",
                &[
                    "new-session".into(),
                    "-d".into(),
                    "-s".into(),
                    session.into(),
                ],
                cwd,
                "parent_session_uncreatable",
            )?;
            if !made.status.success() {
                // A concurrent creator may have won the probe/create race.
                command_ok(
                    "tmux",
                    &["has-session".into(), "-t".into(), session.into()],
                    cwd,
                    "parent_session_uncreatable",
                )?;
            }
        }
        command_ok(
            "tmux",
            &["has-session".into(), "-t".into(), session.into()],
            cwd,
            "parent_session_uncreatable",
        )?;
        #[cfg(target_os = "linux")]
        command_ok(
            "tmux",
            &[
                "set-option".into(),
                "-s".into(),
                "exit-empty".into(),
                "on".into(),
            ],
            cwd,
            "tmux_setup_failed",
        )?;
        Ok(session.into())
    } else {
        if std::env::var_os("TMUX").is_none() {
            return Err(CliError::user(
                "no_tmux_session",
                "run create must be inside tmux or use --headless/--tmux-session",
            ));
        }
        let out = command_output(
            "tmux",
            &[
                "display-message".into(),
                "-p".into(),
                "#{session_name}".into(),
            ],
            cwd,
            "no_tmux_session",
        )?;
        let s = text_stdout(&out, "no_tmux_session")?.trim().to_string();
        if s.is_empty() {
            Err(CliError::user(
                "no_tmux_session",
                "run create must be inside tmux or use --headless/--tmux-session",
            ))
        } else {
            Ok(s)
        }
    }
}

struct TmuxWindow {
    identity: TmuxIdentity,
    name: String,
    server_pid: Option<u32>,
    server_pid_start_secs: Option<u64>,
    server_pid_start_identity: Option<String>,
    server_marker: Option<String>,
}

fn query_tmux_window(
    pane: &str,
    expected_session: &str,
    cwd: &Path,
    direct_launch: bool,
) -> Result<TmuxWindow, CliError> {
    let out = command_output(
        "tmux",
        &[
            "display-message".into(),
            "-p".into(),
            "-t".into(),
            pane.into(),
            "#{socket_path}\t#{session_name}\t#{window_id}\t#{window_name}\t#{pid}\t#{HOMEBASE_TMUX_OWNER}".into(),
        ],
        cwd,
        "tmux_identity_unavailable",
    )?;
    let text = text_stdout(&out, "tmux_identity_unavailable")?.trim_end_matches(['\r', '\n']);
    let mut fields = text.splitn(6, '\t');
    let socket = fields.next().unwrap_or("");
    let session = fields.next().unwrap_or("");
    let window_id = fields.next().unwrap_or("");
    let name = fields.next().unwrap_or("");
    let server_pid = fields.next().unwrap_or("").parse::<u32>().ok();
    let server_marker = fields.next().unwrap_or("");
    if session != expected_session || !window_id.starts_with('@') || name.is_empty() {
        return Err(CliError::system(
            "tmux_identity_unavailable",
            "tmux returned a wrong-session or malformed worker identity/name",
        ));
    }
    let server_pid_start_secs = server_pid.and_then(crate::supervise::watchdog::pid_start_time);
    let server_pid_start_identity = server_pid.and_then(if direct_launch {
        crate::supervise::watchdog::direct_tmux_start_identity
    } else {
        crate::supervise::watchdog::pid_start_identity
    });
    Ok(TmuxWindow {
        identity: TmuxIdentity {
            socket: (!socket.is_empty()).then(|| socket.into()),
            session: session.into(),
            window_id: window_id.into(),
            pane_id: Some(pane.into()),
            server_pid,
            server_pid_start_secs,
            server_pid_start_identity: server_pid_start_identity.clone(),
            server_marker: (!server_marker.is_empty()).then(|| server_marker.into()),
        },
        name: name.into(),
        server_pid,
        server_pid_start_secs,
        server_pid_start_identity,
        server_marker: (!server_marker.is_empty()).then(|| server_marker.into()),
    })
}

struct PrivateSessionGuard(Option<PathBuf>, Option<PathBuf>);

impl Drop for PrivateSessionGuard {
    fn drop(&mut self) {
        if let Some(path) = self.1.as_deref() {
            let _ = std::fs::remove_file(path);
        }
        if let Some(path) = self.0.as_deref() {
            let _ = std::fs::remove_file(path);
            if let Some(parent) = path.parent() {
                let _ = std::fs::remove_dir(parent);
            }
        }
    }
}

#[derive(Debug)]
struct Rollback {
    branch: String,
    keep_tmux_on_error: bool,
    cwd: PathBuf,
    workmux_added: bool,
    worktree_path: Option<String>,
    committed: bool,
}
impl Rollback {
    fn new(req: &SpawnRequest<'_>, cwd: &Path) -> Self {
        Self {
            branch: req.branch.into(),
            keep_tmux_on_error: req.keep_tmux_on_error,
            cwd: cwd.into(),
            workmux_added: false,
            worktree_path: None,
            committed: false,
        }
    }
    fn commit(&mut self) {
        self.committed = true;
    }

    fn after_handshake_timeout(
        mut self,
        mut error: CliError,
        launcher: &AgentLauncher,
        worktree: &str,
    ) -> CliError {
        self.commit(); // Do not fall back to the blind Drop rollback on this path.
        let launch_fence = claim_launcher_entry(launcher);
        let (phase, diagnosis) = match launch_fence {
            Some(true) => ("launcher_entry_unobserved", "No launcher entry was recorded before rollback fenced it; inspect Workmux and the pane shell's startup for queued terminal input being discarded."),
            Some(false) => ("launcher_entered", "The pane entered the launcher but the pre-exec handshake did not finish in time; inspect the launcher environment and state-directory access."),
            None => ("unverified", "Could not verify or fence launcher entry."),
        };
        let checkout = Path::new(worktree);
        let physical = checkout.canonicalize().ok();
        let closed = !self.keep_tmux_on_error
            && command_output_with_budget(
                "workmux",
                &["close".into(), self.branch.clone()],
                &self.cwd,
                "rollback",
                Some(Duration::from_secs(5)),
            )
            .is_ok_and(|out| out.status.success());
        let panes = physical.as_deref().and_then(|path| {
            let deadline = Instant::now() + Duration::from_millis(500);
            loop {
                let present = checkout_panes_present(&self.cwd, checkout, path);
                if !closed || present != Some(true) || Instant::now() >= deadline {
                    break present;
                }
                std::thread::sleep(Duration::from_millis(20));
            }
        });
        let git = crate::git::repo::Git::with_bin(crate::supervise::cleanup::git_bin());
        let repo = self.cwd.to_str();
        // Pane disappearance alone cannot fence a shim that entered before
        // teardown and hasn't forked its candidate yet. Preserve on any such
        // uncertainty; only the exclusive entry claim rules out late startup.
        let handshake_read = std::fs::read(&launcher.handshake_path);
        let late_handshake = match &handshake_read {
            Ok(_) => Some(true),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Some(false),
            Err(_) => None,
        };
        let handshake_evidence = handshake_read.ok().and_then(|bytes| decode_handshake(launcher, &bytes).ok())
            .map(|h| serde_json::json!({"pid": h.pid, "start_identity": h.start_identity, "pane_id": h.tmux_pane_id}));
        if launch_fence == Some(true)
            && closed
            && panes == Some(false)
            && late_handshake == Some(false)
        {
            if let Some((repo, physical)) = repo.zip(physical.as_deref().and_then(Path::to_str)) {
                let owns_checkout = git.worktree_registrations(repo).is_some_and(|rows| {
                    rows.iter().any(|row| {
                        row.path == physical && row.branch.as_deref() == Some(self.branch.as_str())
                    })
                });
                // Workmux hooks can leave changes even before any launcher ran.
                // Git must refuse an unsafe removal, not throw that work away.
                if owns_checkout && git.worktree_remove(repo, physical, false) {
                    git.workmux_meta_remove(repo, physical);
                    git.branch_delete(repo, &self.branch, false);
                }
            }
        }
        let registered = repo
            .and_then(|repo| git.worktree_registrations(repo))
            .map(|rows| {
                rows.iter().any(|row| {
                    row.branch.as_deref() == Some(&self.branch)
                        || row.path == worktree
                        || physical.as_deref() == Some(Path::new(&row.path))
                })
            });
        let worktree_state = match (path_presence(checkout), registered) {
            (Some(true), _) | (_, Some(true)) => Some(true),
            (Some(false), Some(false)) => Some(false),
            _ => None,
        };
        let branch_state = repo.and_then(|repo| git.branch_exists(repo, &self.branch));
        error.message = format!("{}. {diagnosis}", error.message);
        let mut details = match error.details.take() {
            Some(values) if values.is_object() => *values,
            _ => serde_json::json!({}),
        };
        if let Some(map) = details.as_object_mut() {
            map.extend([
                ("launch_phase".into(), serde_json::json!(phase)),
                (
                    "launcher_fenced".into(),
                    serde_json::json!(launch_fence == Some(true)),
                ),
                ("workmux_close_accepted".into(), serde_json::json!(closed)),
                (
                    "checkout_panes".into(),
                    serde_json::json!(presence_label(panes)),
                ),
                (
                    "late_handshake".into(),
                    serde_json::json!(presence_label(late_handshake)),
                ),
                (
                    "observed_worker".into(),
                    serde_json::json!(handshake_evidence),
                ),
                (
                    "worktree".into(),
                    serde_json::json!({"state": presence_label(worktree_state), "path": worktree}),
                ),
                (
                    "branch".into(),
                    serde_json::json!({"state": presence_label(branch_state), "name": self.branch}),
                ),
            ]);
        }
        error.with_details(details)
    }
}

/// `Some(true)` fences entry from now on; `Some(false)` means the launcher
/// already claimed entry. An I/O error grants neither a diagnosis nor cleanup.
fn claim_launcher_entry(launcher: &AgentLauncher) -> Option<bool> {
    match std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(launcher.entry_receipt())
    {
        Ok(_) => Some(true),
        Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => Some(false),
        Err(_) => None,
    }
}

/// Start paths still identify panes whose shell has since changed directory.
/// Neither a failed tmux probe nor a malformed inventory proves absence.
fn checkout_panes_present(repo: &Path, checkout: &Path, physical: &Path) -> Option<bool> {
    let out = command_output_with_budget(
        "tmux",
        &[
            "list-panes".into(),
            "-a".into(),
            "-F".into(),
            "#{pane_start_path}\t#{pane_current_path}".into(),
        ],
        repo,
        "rollback",
        Some(Duration::from_secs(1)),
    )
    .ok()?;
    if !out.status.success() {
        return None;
    }
    for line in std::str::from_utf8(&out.stdout).ok()?.lines() {
        let (start, current) = line.split_once('\t')?;
        if !Path::new(start).is_absolute()
            || (!current.is_empty() && !Path::new(current).is_absolute())
            || current.contains('\t')
        {
            return None;
        }
        if [start, current]
            .into_iter()
            .map(Path::new)
            .any(|p| p.starts_with(checkout) || p.starts_with(physical))
        {
            return Some(true);
        }
    }
    Some(false)
}

pub(super) fn path_presence(path: &Path) -> Option<bool> {
    match std::fs::symlink_metadata(path) {
        Ok(_) => Some(true),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Some(false),
        Err(_) => None,
    }
}

pub(super) fn presence_label(present: Option<bool>) -> &'static str {
    match present {
        Some(true) => "present",
        Some(false) => "absent",
        None => "unverified",
    }
}

impl Drop for Rollback {
    fn drop(&mut self) {
        if self.committed || !self.workmux_added {
            return;
        }
        if !self.keep_tmux_on_error {
            // Close only this run's window. `workmux remove` would also run a
            // repository-wide `git worktree prune` that unregisters any foreign
            // worktree whose checkout this process cannot see. With
            // `keep_tmux_on_error` the pane stays for debugging.
            let _ = command_output(
                "workmux",
                &["close".into(), self.branch.clone()],
                &self.cwd,
                "rollback",
            );
        }
        let Some(repo) = self.cwd.to_str() else {
            return;
        };
        crate::git::repo::Git::with_bin(crate::supervise::cleanup::git_bin())
            .rollback_own_worktree(repo, &self.branch, self.worktree_path.as_deref());
    }
}

pub(super) fn command_output(
    bin: &str,
    args: &[String],
    cwd: &Path,
    code: &'static str,
) -> Result<Output, CliError> {
    command_output_with_budget(bin, args, cwd, code, None)
}

fn command_output_with_budget(
    bin: &str,
    args: &[String],
    cwd: &Path,
    code: &'static str,
    budget: Option<Duration>,
) -> Result<Output, CliError> {
    let actual = match bin {
        "tmux" => std::env::var("TMUX_BIN").unwrap_or_else(|_| bin.into()),
        "git" => std::env::var("GIT_BIN").unwrap_or_else(|_| bin.into()),
        "workmux" => std::env::var("WORKMUX_BIN").unwrap_or_else(|_| bin.into()),
        _ => bin.into(),
    };
    let mut command = Command::new(&actual);
    #[cfg(target_os = "linux")]
    let mut _tmux_client = None;
    #[cfg(target_os = "linux")]
    if matches!(bin, "tmux" | "workmux") {
        let socket = crate::linux_lifetime::tmux_socket()?;
        if bin == "tmux" {
            command
                .arg(crate::multiplexer::tmux::UTF8_CLIENT_FLAG)
                .arg("-N")
                .arg("-S")
                .arg(&socket);
        }
        command.env("TMUX", format!("{},0,0", socket.display()));
        if bin == "workmux" {
            let wrapper = crate::linux_lifetime::tmux_client_dir()?;
            let mut paths = vec![wrapper.path().to_path_buf()];
            paths.extend(std::env::split_paths(
                &std::env::var_os("PATH").unwrap_or_default(),
            ));
            let path = std::env::join_paths(paths)
                .map_err(|e| CliError::system("invalid_path", e.to_string()))?;
            command.env("PATH", path);
            _tmux_client = Some(wrapper);
        }
    }
    command.args(args).current_dir(cwd);
    let Some(budget) = budget else {
        return command
            .stdin(Stdio::null())
            .output()
            .map_err(|e| CliError::system(code, format!("spawn {actual}: {e}")));
    };
    use crate::proc::{run_with_timeout, TimedOutcome};
    match run_with_timeout(command, budget, 256 * 1024) {
        TimedOutcome::Exited {
            status,
            stdout,
            stderr,
        } if !stdout.truncated => Ok(Output {
            status,
            stdout: stdout.bytes,
            stderr: stderr.bytes,
        }),
        TimedOutcome::Exited { .. } => Err(CliError::system(
            code,
            format!("{actual} output exceeded capture limit"),
        )),
        TimedOutcome::TimedOut => Err(CliError::system(
            code,
            format!("{actual} timed out after {budget:?}"),
        )),
        TimedOutcome::SpawnErr(e) => Err(CliError::system(code, format!("spawn {actual}: {e}"))),
    }
}
fn command_ok(bin: &str, args: &[String], cwd: &Path, code: &'static str) -> Result<(), CliError> {
    let out = command_output(bin, args, cwd, code)?;
    if out.status.success() {
        Ok(())
    } else {
        Err(CliError::system(
            code,
            format!(
                "{bin} exited {:?}: {}",
                out.status.code(),
                String::from_utf8_lossy(&out.stderr).trim()
            ),
        ))
    }
}
fn text_stdout<'a>(out: &'a Output, code: &'static str) -> Result<&'a str, CliError> {
    std::str::from_utf8(&out.stdout)
        .map_err(|e| CliError::system(code, format!("command stdout was not UTF-8: {e}")))
}
fn io_error(op: &str, path: &Path, e: std::io::Error) -> CliError {
    CliError::system("io_error", format!("{op} {}: {e}", path.display()))
}
fn absolute_path(path: &Path) -> std::io::Result<PathBuf> {
    if path.is_absolute() {
        Ok(path.into())
    } else {
        Ok(std::env::current_dir()?.join(path))
    }
}
pub(crate) fn shell_literal(value: &str) -> String {
    format!("'{}'", value.replace('\'', "'\\''"))
}
#[cfg(unix)]
fn shell_literal_path(path: &Path) -> Vec<u8> {
    use std::os::unix::ffi::OsStrExt as _;
    let mut q = vec![b'\''];
    for b in path.as_os_str().as_bytes() {
        if *b == b'\'' {
            q.extend_from_slice(b"'\\''");
        } else {
            q.push(*b);
        }
    }
    q.push(b'\'');
    q
}

pub fn verify_agent_pid(pid: i64, start_time: u64, start_identity: &str) -> Result<(), CliError> {
    let pid = u32::try_from(pid)
        .map_err(|_| CliError::system("agent_pid_invalid", format!("invalid agent PID {pid}")))?;
    verify_identity(pid, start_time, start_identity)
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    pub(crate) static ENV_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

    fn launcher(dir: &Path) -> AgentLauncher {
        AgentLauncher {
            path: dir.join("launcher.sh"),
            handshake_path: dir.join("handshake.json"),
            token: "0123456789ABCDEFGHJKMNPQRS".into(),
            run_id: "01ARZ3NDEKTSV4RRFFQ69G5FAV".into(),
            node_id: "n-0001".into(),
            attempt: 3,
            pi_session_source_path: None,
            claude_session_id: None,
            pi_trust: None,
            route_handoff: None,
        }
    }

    fn record(launcher: &AgentLauncher) -> WorkerHandshake {
        let pid = std::process::id();
        WorkerHandshake {
            schema_version: 1,
            run_id: launcher.run_id.clone(),
            node_id: launcher.node_id.clone(),
            attempt: launcher.attempt,
            token: launcher.token.clone(),
            pid,
            start_time: crate::supervise::watchdog::pid_start_time(pid).unwrap(),
            start_identity: crate::supervise::watchdog::pid_start_identity(pid).unwrap(),
            tmux_pane_id: "%7".into(),
            pi_session_id: None,
            pi_session_path: None,
            pi_session_cwd: None,
        }
    }

    #[test]
    fn private_launcher_directory_accepts_existing_directory_not_a_symlink() {
        let tmp = tempfile::TempDir::new().unwrap();
        let target = tmp.path().join("pi-sessions");
        ensure_private_directory(&target).unwrap();
        ensure_private_directory(&target).unwrap();
        let link = tmp.path().join("link");
        std::os::unix::fs::symlink(&target, &link).unwrap();
        assert_eq!(
            ensure_private_directory(&link).unwrap_err().code,
            "private_session_path_invalid"
        );
    }

    #[test]
    fn retained_branch_is_rejected_before_rebuilding_a_launcher() {
        let _lock = ENV_LOCK.lock().unwrap();
        let tmp = tempfile::TempDir::new().unwrap();
        let repo = tmp.path().join("repo");
        std::fs::create_dir(&repo).unwrap();
        let git = |args: &[&str]| {
            let out = Command::new("git")
                .args(args)
                .current_dir(&repo)
                .output()
                .unwrap();
            assert!(
                out.status.success(),
                "{}",
                String::from_utf8_lossy(&out.stderr)
            );
        };
        let branch = "wt/retry-r1";
        git(&["init", "-qb", "main"]);
        git(&[
            "-c",
            "user.name=Fixture",
            "-c",
            "user.email=fixture@example.invalid",
            "commit",
            "--allow-empty",
            "-qm",
            "base",
        ]);
        git(&["worktree", "add", "-qb", branch, "../retained"]);
        let kept = tmp.path().join("retained/hook-output");
        std::fs::write(&kept, "recover me").unwrap();
        let prompt = tmp.path().join("prompt.md");
        std::fs::write(&prompt, "fixture").unwrap();
        let req = SpawnRequest {
            kind: "spinoff",
            branch,
            prompt_file: &prompt,
            layout: None,
            no_hooks: false,
            keep_tmux_on_error: false,
            parent_session: Some("fixture"),
            agent_startup_timeout: 1,
            source_branch: None,
            base_ref: None,
            cwd: Some(&repo),
            require_server_identity: false,
            direct_attempt: None,
            lost_launch_retry: LostLaunchRetry::Preserve,
        };
        let mut selection = builtin_agent_selection("pi", true);
        let error = materialize_native(&req, tmp.path(), None, &mut selection, |_, _, _| {
            Err(CliError::system(
                "test_launcher_rebuilt",
                "must not rebuild",
            ))
        })
        .unwrap_err();
        assert!(matches!(error, LaunchFailure::Launch(e) if e.code == "branch_exists"));
        assert_eq!(std::fs::read_to_string(kept).unwrap(), "recover me");
    }

    #[test]
    fn launcher_cleanup_removes_only_its_exact_session_file() {
        let tmp = tempfile::TempDir::new().unwrap();
        let dir = tmp.path().join(".creating/pi-sessions/run");
        std::fs::create_dir_all(&dir).unwrap();
        let owned = dir.join("pi-session-owned.jsonl");
        let sibling = dir.join("pi-session-sibling.jsonl");
        std::fs::write(&owned, "owned").unwrap();
        std::fs::write(&sibling, "sibling").unwrap();
        let mut launcher = launcher(tmp.path());
        launcher.pi_session_source_path = Some(owned.clone());
        let control = tmp.path().join(".creating");
        let extension = control.join(format!("message-{}.ts", launcher.run_id));
        let own_socket = control.join(format!(
            "message-{}-{}.sock",
            launcher.run_id, launcher.attempt
        ));
        let sibling_socket = control.join(format!(
            "message-{}-{}.sock",
            launcher.run_id,
            launcher.attempt + 1
        ));
        for path in [&extension, &own_socket, &sibling_socket] {
            std::fs::write(path, "fixture").unwrap();
        }

        launcher.cleanup_private_session();

        assert!(!extension.exists());
        assert!(!own_socket.exists());
        assert!(sibling_socket.exists());
        assert!(!owned.exists());
        assert!(sibling.exists(), "sibling attempt transcript survives");
        assert!(
            dir.exists(),
            "non-empty shared parent is never recursive-deleted"
        );
    }

    #[test]
    fn pi_launcher_assigns_one_exact_native_session_before_exec() {
        let _lock = ENV_LOCK.lock().unwrap();
        let tmp = tempfile::TempDir::new().unwrap();
        let run_dir = tmp.path().join("runs/01jxsnap000000000000000000");
        std::fs::create_dir_all(&run_dir).unwrap();
        let fake_self = tmp.path().join("taskfleet-test");
        std::fs::write(&fake_self, "#!/bin/sh\nexit 0\n").unwrap();
        let mut permissions = std::fs::metadata(&fake_self).unwrap().permissions();
        use std::os::unix::fs::PermissionsExt as _;
        permissions.set_mode(0o700);
        std::fs::set_permissions(&fake_self, permissions).unwrap();
        let prior = std::env::var_os("TASKFLEET_TEST_SELF_EXE");
        std::env::set_var("TASKFLEET_TEST_SELF_EXE", &fake_self);
        let selection = builtin_agent_selection("pi", true);
        let launcher = write_agent_launcher(
            &run_dir,
            tmp.path(),
            &selection,
            "01jxsnap000000000000000000",
            "n-0001",
            0,
        )
        .unwrap();
        match prior {
            Some(value) => std::env::set_var("TASKFLEET_TEST_SELF_EXE", value),
            None => std::env::remove_var("TASKFLEET_TEST_SELF_EXE"),
        }
        let inner =
            std::fs::read_to_string(run_dir.join("candidate-launch-n-0001-attempt-0.sh")).unwrap();
        assert!(inner.contains("worker-handshake"));
        assert!(inner.starts_with("#!/bin/sh\nset -eu\nunset TASKFLEET_CREATOR_SESSION\n"));
        let outer = std::fs::read_to_string(launcher.path()).unwrap();
        assert!(outer.contains("TASKFLEET_ATTEMPT TASKFLEET_CREATOR_SESSION\n"));
        assert!(inner.contains("--pi-session-id"));
        assert!(inner.contains("--pi-session-path"));
        // No source checkout is named: an autonomous worker never approves.
        assert!(inner.contains(
            "exec 'pi' --extension \"$TASKFLEET_MESSAGE_EXTENSION\" --no-approve --session"
        ));
        assert!(inner.contains(&format!(
            "unset {TOKEN_ENV}\nexport TASKFLEET_MESSAGE_SOCKET="
        )));
        let marker = "/pi-session-";
        let id_start = inner.find(marker).unwrap() + marker.len();
        let id = &inner[id_start..id_start + 36];
        assert!(uuid::Uuid::parse_str(id).is_ok());
        assert!(
            inner.matches(id).count() >= 2,
            "same id binds helper and Pi path"
        );
        assert!(launcher.path().is_absolute());
        // If timeout claimed the entry receipt first, a launch line still
        // queued in Workmux must not reach even the fake self executable.
        assert_eq!(claim_launcher_entry(&launcher), Some(true));
        assert!(!Command::new(launcher.path())
            .output()
            .unwrap()
            .status
            .success());
        assert_eq!(claim_launcher_entry(&launcher), Some(false));
    }

    #[test]
    fn pi_launcher_inherits_the_source_checkout_trust_decision() {
        let _lock = ENV_LOCK.lock().unwrap();
        let tmp = tempfile::TempDir::new().unwrap();
        let root = tmp.path().canonicalize().unwrap();
        let run_dir = root.join("runs/01jxsnap000000000000000000");
        std::fs::create_dir_all(&run_dir).unwrap();
        let trusted = root.join("src/trusted");
        let distrusted = root.join("src/distrusted");
        let undecided = root.join("elsewhere/repo");
        for dir in [&trusted, &distrusted, &undecided] {
            std::fs::create_dir_all(dir).unwrap();
        }
        let agent_dir = root.join("pi-agent");
        std::fs::create_dir_all(&agent_dir).unwrap();
        std::fs::write(
            agent_dir.join("trust.json"),
            serde_json::json!({
                root.join("src").to_str().unwrap(): true,
                distrusted.to_str().unwrap(): false,
            })
            .to_string(),
        )
        .unwrap();
        let fake_self = root.join("taskfleet-test");
        std::fs::write(&fake_self, "#!/bin/sh\nexit 0\n").unwrap();
        use std::os::unix::fs::PermissionsExt as _;
        std::fs::set_permissions(&fake_self, std::fs::Permissions::from_mode(0o700)).unwrap();
        let prior_self = std::env::var_os("TASKFLEET_TEST_SELF_EXE");
        let prior_agent = std::env::var_os("PI_CODING_AGENT_DIR");
        std::env::set_var("TASKFLEET_TEST_SELF_EXE", &fake_self);
        std::env::set_var("PI_CODING_AGENT_DIR", &agent_dir);
        let mut got = Vec::new();
        for (source, autonomous) in [
            (&trusted, true),
            (&trusted, false),
            (&distrusted, true),
            (&distrusted, false),
            (&undecided, true),
            (&undecided, false),
        ] {
            let selection = builtin_agent_selection("pi", autonomous);
            write_agent_launcher_with(
                &run_dir,
                &root,
                &selection,
                "01jxsnap000000000000000000",
                "n-0001",
                0,
                &LaunchOptions {
                    trust_source: Some(source.clone()),
                    ..LaunchOptions::default()
                },
            )
            .unwrap();
            let inner =
                std::fs::read_to_string(run_dir.join("candidate-launch-n-0001-attempt-0.sh"))
                    .unwrap();
            let exec = inner.lines().find(|l| l.starts_with("exec ")).unwrap();
            got.push(if exec.contains(" --approve ") {
                "approve"
            } else if exec.contains(" --no-approve ") {
                "no-approve"
            } else {
                "none"
            });
        }
        for (key, prior) in [
            ("TASKFLEET_TEST_SELF_EXE", prior_self),
            ("PI_CODING_AGENT_DIR", prior_agent),
        ] {
            match prior {
                Some(value) => std::env::set_var(key, value),
                None => std::env::remove_var(key),
            }
        }
        assert_eq!(
            got,
            [
                "approve",
                "approve",
                "no-approve",
                "no-approve",
                "no-approve",
                "none"
            ]
        );
    }

    #[test]
    fn claude_headless_launcher_uses_print_without_pi_session_or_telemetry() {
        let tmp = tempfile::TempDir::new().unwrap();
        let run_dir = tmp.path().join("runs/01jxsnap000000000000000000");
        std::fs::create_dir_all(&run_dir).unwrap();
        let selection = builtin_agent_selection("claude", true);
        write_agent_launcher(
            &run_dir,
            tmp.path(),
            &selection,
            "01jxsnap000000000000000000",
            "n-0001",
            0,
        )
        .unwrap();
        let inner =
            std::fs::read_to_string(run_dir.join("candidate-launch-n-0001-attempt-0.sh")).unwrap();
        let outer =
            std::fs::read_to_string(run_dir.join("agent-launch-n-0001-attempt-0.sh")).unwrap();
        assert!(inner.contains("exec 'claude' --session-id"));
        assert!(inner.contains(" --settings "));
        assert!(inner.contains(" --print \"$@\""));
        assert!(!inner.contains("--pi-session"));
        assert!(inner.starts_with("#!/bin/sh\nset -eu\nunset TASKFLEET_CREATOR_SESSION\n"));
        assert!(inner.contains("unset CLAUDE_CODE_MESSAGING_SOCKET CLAUDE_CODE_MESSAGING_TOKEN\n"));
        assert!(outer.contains("TASKFLEET_ATTEMPT TASKFLEET_CREATOR_SESSION\n"));
        assert!(!outer.contains("export TASKFLEET_RUN_ID="));
        assert!(outer.contains("run-worker"));
    }

    #[test]
    fn claude_launcher_rejects_settings_or_session_override() {
        let tmp = tempfile::TempDir::new().unwrap();
        let run_dir = tmp.path().join("runs/01jxsnap000000000000000000");
        std::fs::create_dir_all(&run_dir).unwrap();
        for flag in [
            "--settings",
            "--settings={}",
            "--session-id=foreign",
            "--continue",
            "-rforeign",
        ] {
            let mut selection = builtin_agent_selection("claude", false);
            selection.selected.command.push(flag.into());
            let error = write_agent_launcher(
                &run_dir,
                tmp.path(),
                &selection,
                "01jxsnap000000000000000000",
                "n-0001",
                0,
            )
            .unwrap_err();
            assert_eq!(error.code, "recorded_agent_session_conflict");
        }
    }

    #[test]
    fn pi_launcher_rejects_caller_owned_session_selection() {
        let tmp = tempfile::TempDir::new().unwrap();
        let run_dir = tmp.path().join("runs/01jxsnap000000000000000000");
        std::fs::create_dir_all(&run_dir).unwrap();
        let mut selection = builtin_agent_selection("pi", true);
        selection.selected.command.push("--continue".into());
        let error = write_agent_launcher(
            &run_dir,
            tmp.path(),
            &selection,
            "01jxsnap000000000000000000",
            "n-0001",
            0,
        )
        .unwrap_err();
        assert_eq!(error.code, "recorded_agent_session_conflict");
    }

    #[test]
    fn handshake_rejects_wrong_attempt_and_forged_token() {
        let dir = tempfile::TempDir::new().unwrap();
        let launcher = launcher(dir.path());
        for mut bad in [record(&launcher), record(&launcher)] {
            if bad.attempt == launcher.attempt {
                bad.attempt += 1;
            } else {
                bad.token.push('X');
            }
            std::fs::write(&launcher.handshake_path, serde_json::to_vec(&bad).unwrap()).unwrap();
            assert_eq!(
                await_handshake(&launcher, Duration::from_millis(20))
                    .unwrap_err()
                    .code,
                "worker_handshake_binding_mismatch"
            );
            // Exercise the other binding on the second iteration.
            std::fs::remove_file(&launcher.handshake_path).unwrap();
        }
        let mut forged = record(&launcher);
        forged.token.push('X');
        std::fs::write(
            &launcher.handshake_path,
            serde_json::to_vec(&forged).unwrap(),
        )
        .unwrap();
        assert_eq!(
            await_handshake(&launcher, Duration::from_millis(20))
                .unwrap_err()
                .code,
            "worker_handshake_binding_mismatch"
        );
    }

    #[test]
    fn handshake_rejects_pid_start_identity_mismatch_and_timeout() {
        let dir = tempfile::TempDir::new().unwrap();
        let launcher = launcher(dir.path());
        // Seconds drift with wall-clock steps and do not decide identity
        // (`supervisor-false-pid-recycled`); the kernel identity does.
        let live = record(&launcher);
        verify_identity(live.pid, live.start_time - 4, &live.start_identity)
            .expect("drifted seconds with the live identity are the same process");
        let mut stale = record(&launcher);
        stale.start_identity.push('0');
        std::fs::write(
            &launcher.handshake_path,
            serde_json::to_vec(&stale).unwrap(),
        )
        .unwrap();
        assert_eq!(
            await_handshake(&launcher, Duration::from_millis(20))
                .unwrap_err()
                .code,
            "worker_handshake_identity_mismatch"
        );
        std::fs::remove_file(&launcher.handshake_path).unwrap();
        assert_eq!(
            await_handshake(&launcher, Duration::from_millis(20))
                .unwrap_err()
                .code,
            "worker_handshake_timeout"
        );
    }
}
