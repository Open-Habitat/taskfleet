//! Pinned Pi RPC dialect. Scripted peers and production packages have
//! separate qualification policies; fixture injection grants no production authority.

use std::collections::BTreeSet;
use std::io::{BufRead, BufReader, Read, Write};
use std::path::PathBuf;
use std::process::Command;
use std::time::{Duration, Instant};

use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use taskfleet_core::structured::delivery::{Answer, Dialog, Target, PI_RPC};
use taskfleet_core::structured::{AttemptCandidate, AttemptSession, FixtureActivity};
use taskfleet_core::{RunPaths, TelemetryState};
use uuid::Uuid;

use super::{duplex, ensure_private_file, error, writer_fence};
use crate::error::CliError;

const VERSION: &str = "1.10.0";
const POLICY: &str = "fixture-only-no-project-config";
const MODEL: &str = "fixture/model";
const RELEASE: &str = taskfleet_core::structured::PI_WORKER_TRUST;

// Standalone executable from the Pi v1.10.0 Linux x64 release archive.
// This is an executable pin, not a version check or a PATH lookup.
#[cfg(target_arch = "x86_64")]
const RELEASE_DIGEST: &str = "751cbf0ae60a3783a90c9490798cfdd79fa2e49fda1125ea8a87658af6a1b4f2";
#[cfg(not(target_arch = "x86_64"))]
const RELEASE_DIGEST: &str = "";

const CHAT: &str = taskfleet_core::structured::PI_CONVERSATION_TRUST;
const CHAT_CAPS: &[&str] = &[
    "interactive",
    "resume",
    "history",
    "tools",
    "questions",
    "interrupt",
];

pub(super) fn released(c: &AttemptCandidate) -> bool {
    native_release(c, RELEASE, CAPS)
}

pub(super) fn conversation(c: &AttemptCandidate) -> bool {
    native_release(c, CHAT, CHAT_CAPS)
}

pub(super) fn native(c: &AttemptCandidate) -> bool {
    released(c) || conversation(c)
}

fn native_release(c: &AttemptCandidate, policy: &str, caps: &[&str]) -> bool {
    c.harness == "pi"
        && c.version == VERSION
        && c.adapter_revision == PI_RPC
        && c.trust_policy == policy
        && c.executable_digest == RELEASE_DIGEST
        && !RELEASE_DIGEST.is_empty()
        && matches!(c.settings_sources.len(), 1 | 3)
        && std::path::Path::new(&c.settings_sources[0]).is_absolute()
        && (c.settings_sources.len() == 1
            || (std::path::Path::new(&c.settings_sources[1]).is_absolute()
                && valid_digest(&c.settings_sources[2])))
        && c.capabilities
            .iter()
            .map(String::as_str)
            .eq(caps.iter().copied())
        && parse_model(&c.model).is_some()
}

fn parse_model(value: &str) -> Option<(&str, &str)> {
    let (provider, model) = value.split_once('/')?;
    [provider, model]
        .into_iter()
        .all(|s| {
            !s.is_empty()
                && s.bytes()
                    .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.'))
        })
        .then_some((provider, model))
}

fn valid_digest(text: &str) -> bool {
    text.len() == 64
        && text
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

pub(crate) fn qualify_pi(
    index: usize,
    profile: &crate::config::AgentCandidate,
) -> Result<AttemptCandidate, CliError> {
    qualify(index, profile, false)
}

pub(super) fn qualify_conversation(
    profile: &crate::config::AgentCandidate,
) -> Result<AttemptCandidate, CliError> {
    qualify(0, profile, true)
}

fn qualify(
    index: usize,
    profile: &crate::config::AgentCandidate,
    interactive: bool,
) -> Result<AttemptCandidate, CliError> {
    let reject = |why: &str| {
        CliError::user(
            "structured_candidate_unqualified",
            format!("structured candidate {index}: {why}"),
        )
    };
    let [exe, agent_flag, agent_dir, model_flag, model, remaining @ ..] =
        profile.command.as_slice()
    else {
        return Err(reject("require argv [absolute Pi, --agent-dir, private native agent directory, --model, provider/model]"));
    };
    if profile.harness != "pi"
        || (!interactive && profile.telemetry.as_deref() != Some("worker-v1"))
        || agent_flag != "--agent-dir"
        || model_flag != "--model"
        || parse_model(model).is_none()
    {
        return Err(reject(
            "require Pi, worker-v1, a native agent directory and an explicit provider/model",
        ));
    }
    let mut c = candidate(exe, RELEASE_DIGEST.into());
    c.candidate_index = u8::try_from(index).map_err(error)?;
    c.trust_policy = if interactive { CHAT } else { RELEASE }.into();
    if interactive {
        c.capabilities = CHAT_CAPS.iter().map(|s| (*s).into()).collect();
    }
    c.settings_sources = vec![agent_dir.clone()];
    match remaining {
        [] => (),
        [flag, path, digest_flag, digest]
            if flag == "--extension" && digest_flag == "--extension-sha256" =>
        {
            c.settings_sources.extend([path.clone(), digest.clone()]);
        }
        _ => {
            return Err(reject(
                "extra arguments are forbidden except one explicitly pinned extension",
            ))
        }
    }
    c.model.clone_from(model);
    if !native(&c) {
        return Err(reject(
            "this executable tuple is not supported on this platform",
        ));
    }
    verify_release(&c).map_err(|_| reject("cannot verify the pinned standalone Pi executable or the private native agent directory"))?;
    Ok(c)
}

pub(super) fn verify_release(c: &AttemptCandidate) -> Result<(), CliError> {
    use std::os::unix::fs::PermissionsExt;
    use std::path::Path;
    let path = Path::new(&c.executable);
    let dir = Path::new(&c.settings_sources[0]);
    writer_fence::open_directory(dir, 1, false).map_err(error)?;
    if !path.is_absolute()
        || path.canonicalize().map_err(error)? != path
        || !path
            .metadata()
            .is_ok_and(|m| m.is_file() && m.permissions().mode() & 0o111 != 0)
        || super::digest(&mut std::fs::File::open(path).map_err(error)?)? != c.executable_digest
    {
        return Err(error("Pi executable differs from its reviewed pin"));
    }
    if let [_, extension, pin] = c.settings_sources.as_slice() {
        let ext = Path::new(extension);
        let parent = ext
            .parent()
            .ok_or_else(|| error("no extension parent directory"))?;
        let fd = writer_fence::open_directory(parent, 1, false).map_err(error)?;
        let name = ext
            .file_name()
            .and_then(|n| n.to_str())
            .ok_or_else(|| error("invalid extension filename"))?;
        if ext.extension().and_then(|e| e.to_str()) != Some("ts") {
            return Err(error("expected one pinned .ts extension file"));
        }
        let mut file = writer_fence::open_at(&fd, name, libc::O_RDONLY | libc::O_NONBLOCK, 0)?;
        ensure_private_file(&file)?;
        if super::digest(&mut file)? != *pin {
            return Err(error("Pi extension differs from its recorded pin"));
        }
    }
    Ok(())
}
use crate::run::transcripts::STRUCTURED_PI_FILE as SESSION;
const CONFIG: &str = "pi-rpc-config";
const CAPS: &[&str] = &["correlated-delivery", "typed-dialog", "worker-v1"];

pub(super) fn candidate(executable: &str, digest: String) -> AttemptCandidate {
    AttemptCandidate {
        candidate_index: 0,
        harness: "pi".into(),
        executable: executable.into(),
        executable_digest: digest,
        version: VERSION.into(),
        adapter_revision: PI_RPC.into(),
        model: MODEL.into(),
        settings_sources: vec![],
        trust_policy: POLICY.into(),
        capabilities: CAPS.iter().map(|s| (*s).into()).collect(),
    }
}

pub(super) fn qualified(c: &AttemptCandidate) -> bool {
    c == &candidate(&c.executable, c.executable_digest.clone())
}

#[cfg(all(test, target_arch = "x86_64"))]
pub(super) fn recorded_release_for_test() -> AttemptCandidate {
    // Used only to exercise an already-recorded worker's settlement policy.
    // No executable or launch is allowed by this synthetic candidate.
    let mut candidate = candidate("/nonexistent/pi", RELEASE_DIGEST.into());
    candidate.trust_policy = RELEASE.into();
    candidate.settings_sources = vec!["/nonexistent/private-agent".into()];
    candidate
}

pub(super) fn session_path(paths: &RunPaths) -> PathBuf {
    paths.root.join(SESSION)
}

fn session_id(paths: &RunPaths) -> Uuid {
    let mut hash = Sha256::new();
    hash.update(b"taskfleet-pi-session-v1\0");
    hash.update(paths.run_id.as_str());
    Uuid::from_bytes(hash.finalize()[..16].try_into().expect("SHA-256 prefix"))
}

// Called with the canonical-session writer lock held. Bind an existing header
// rather than creating a new identity on resume. Never load a resume path from
// stdout or copy session contents into the journal.
pub(super) fn prepare(paths: &RunPaths, checkout: &str) -> Result<AttemptSession, CliError> {
    let run = writer_fence::open_directory(&paths.root, 3, false).map_err(error)?;
    writer_fence::open_directory(&paths.root.join(CONFIG), 4, true).map_err(error)?;
    if let Ok(mut file) = writer_fence::open_at(
        &run,
        SESSION,
        libc::O_WRONLY | libc::O_CREAT | libc::O_EXCL,
        0o600,
    ) {
        ensure_private_file(&file)?;
        let header = json!({"type":"session", "version":3, "id":session_id(paths),
            "timestamp":jiff::Timestamp::now(), "cwd":checkout});
        writeln!(file, "{header}").map_err(error)?;
        file.sync_all().map_err(error)?;
        run.sync_all().map_err(error)?;
    }
    verify_session(paths, checkout)
}

pub(super) fn verify_session(paths: &RunPaths, checkout: &str) -> Result<AttemptSession, CliError> {
    open_session(paths, checkout).map(|(session, _)| session)
}

pub(super) fn open_session(
    paths: &RunPaths,
    checkout: &str,
) -> Result<(AttemptSession, BufReader<std::fs::File>), CliError> {
    let run = writer_fence::open_directory(&paths.root, 3, false).map_err(error)?;
    let file = writer_fence::open_at(&run, SESSION, libc::O_RDONLY | libc::O_NONBLOCK, 0)?;
    ensure_private_file(&file)?;
    let mut line = Vec::new();
    let mut reader = BufReader::new(file);
    (&mut reader)
        .take(4096)
        .read_until(b'\n', &mut line)
        .map_err(error)?;
    if line.last() != Some(&b'\n') {
        return Err(error("missing or oversized private Pi session header"));
    }
    let h: Value =
        serde_json::from_slice(&line).map_err(|_| error("invalid private Pi session header"))?;
    let expected_id = session_id(paths);
    if h["type"] != "session"
        || h["version"] != 3
        || h["cwd"] != checkout
        || uuid(&h["id"])? != expected_id
    {
        return Err(error("Pi session header does not bind this checkout"));
    }
    Ok((
        AttemptSession {
            session_id: expected_id.to_string(),
            resume_handle: session_path(paths)
                .to_str()
                .ok_or_else(|| error("non-UTF-8 Pi session path"))?
                .into(),
        },
        reader,
    ))
}

pub(super) fn configure(
    cmd: &mut Command,
    paths: &RunPaths,
    expected: &AttemptSession,
    c: &AttemptCandidate,
) {
    let (provider, model) = parse_model(&c.model).expect("qualified Pi model");
    cmd.args([
        "--mode",
        "rpc",
        "--session",
        &expected.resume_handle,
        "--provider",
        provider,
        "--model",
        model,
        "--no-approve",
        "--no-extensions",
        if native(c) {
            "--no-mcp"
        } else {
            "--no-context-files"
        },
        "--no-prompt-templates",
        "--no-skills",
        "--no-themes",
    ])
    .arg("--agent-dir");
    if native(c) {
        cmd.arg(&c.settings_sources[0]);
        if let [_, extension, _] = c.settings_sources.as_slice() {
            cmd.args(["--extension", extension]);
        }
    } else {
        cmd.arg(paths.root.join(CONFIG));
    }
}

/// Probe Pi itself, without a session, extensions, prompts or credential reads.
pub(super) fn probe_sign_in(c: &AttemptCandidate) -> &'static str {
    use crate::proc::{run_with_timeout_input, TimedOutcome};
    use std::os::fd::OwnedFd;
    use std::os::unix::net::UnixStream;
    use std::process::Stdio;
    let (Some((provider, model)), Ok((mut input, peer))) =
        (parse_model(&c.model), UnixStream::pair())
    else {
        return "unknown";
    };
    let id = Uuid::new_v4();
    if writeln!(input, "{}", json!({"type":"get_available_models","id":id})).is_err() {
        return "unknown";
    }
    drop(input);
    let mut cmd = Command::new(&c.executable);
    cmd.current_dir(&c.settings_sources[0])
        .env_clear()
        .env("PATH", "/usr/bin:/bin")
        .env("HOME", &c.settings_sources[0]);
    cmd.args([
        "--mode",
        "rpc",
        "--no-session",
        "--provider",
        provider,
        "--model",
        model,
        "--no-approve",
        "--no-extensions",
        "--no-mcp",
        "--no-prompt-templates",
        "--no-skills",
        "--no-themes",
        "--agent-dir",
        &c.settings_sources[0],
    ]);
    let result = run_with_timeout_input(
        cmd,
        Duration::from_secs(3),
        2 * 1024 * 1024,
        Stdio::from(OwnedFd::from(peer)),
    );
    if let TimedOutcome::Exited { stdout, status, .. } = result {
        if stdout.truncated || !status.success() {
            return "unknown";
        }
        for line in stdout.bytes.split(|b| *b == b'\n') {
            let Ok(row) = serde_json::from_slice::<Value>(line) else {
                continue;
            };
            if row["type"] == "response"
                && row["id"] == json!(id)
                && row["command"] == "get_available_models"
                && row["success"] == true
            {
                if let Some(models) = row["data"]["models"].as_array() {
                    return if models
                        .iter()
                        .any(|m| m["provider"] == provider && m["id"] == model)
                    {
                        "present"
                    } else {
                        "required"
                    };
                }
            }
        }
    }
    "unknown"
}

pub(super) fn check_version(cmd: Command) -> Result<(), CliError> {
    use crate::proc::{run_with_timeout, TimedOutcome};
    match run_with_timeout(cmd, Duration::from_secs(2), 128) {
        TimedOutcome::Exited { status, stdout, .. }
            if status.success()
                && !stdout.truncated
                && std::str::from_utf8(&stdout.bytes).is_ok_and(|s| s.trim() == VERSION) =>
        {
            Ok(())
        }
        _ => Err(error(
            "Pi executable did not report the pinned fixture version",
        )),
    }
}

fn text(value: &Value) -> Result<&str, CliError> {
    value.as_str().ok_or_else(|| error("invalid Pi RPC field"))
}

fn uuid(value: &Value) -> Result<Uuid, CliError> {
    Uuid::parse_str(text(value)?)
        .ok()
        .filter(|id| !id.is_nil())
        .ok_or_else(|| error("invalid Pi RPC identity"))
}

fn boolean(value: &Value) -> Result<bool, CliError> {
    value
        .as_bool()
        .ok_or_else(|| error("invalid Pi RPC boolean"))
}

pub(super) fn frame(value: &Value) -> Result<Vec<u8>, CliError> {
    let mut bytes = serde_json::to_vec(value).map_err(|_| error("cannot encode Pi RPC frame"))?;
    if bytes.len() > duplex::MAX_FRAME {
        return Err(error("Pi RPC frame exceeds bound"));
    }
    bytes.push(b'\n');
    Ok(bytes)
}

pub(super) fn decode(bytes: &[u8]) -> Result<Value, CliError> {
    serde_json::from_slice(bytes).map_err(|_| error("invalid Pi RPC record"))
}

/// Conversations never accept authorizations for a blank or partial action.
pub(super) fn complete_dialog(record: &Value, answer: Answer) -> bool {
    let nonblank = |value: &Value| value.as_str().is_some_and(|s| !s.trim().is_empty());
    nonblank(&record["title"])
        && match answer {
            Answer::Confirm => nonblank(&record["message"]),
            Answer::Select { .. } => record["options"]
                .as_array()
                .is_some_and(|a| a.iter().all(nonblank)),
            Answer::Text => true,
            Answer::Questions => false,
        }
}

pub(super) enum Incoming {
    None,
    Bound(AttemptSession),
    SignInRequired,
    Ack {
        id: Uuid,
        accepted: bool,
        clear_error: bool,
    },
    Dialog {
        dialog: Dialog,
        detail: Vec<u8>,
    },
}

// The remaining booleans are independent protocol facts, not run phases.
#[allow(clippy::struct_excessive_bools)]
pub(super) struct Adapter {
    expected: AttemptSession,
    model: String,
    startup: Uuid,
    require_available_model: bool,
    model_probe: Option<Uuid>,
    bound: bool,
    command: Option<(Uuid, &'static str)>,
    abort: Option<Uuid>,
    aborted: bool,
    run: RunActivity,
    retrying: bool,
    compacting: bool,
    queue_empty: bool,
    queue_observed_after_claim: bool,
    tools: BTreeSet<String>,
    assistant: Assistant,
    // Pi does not guarantee a stable per-message ID on message_end. Count at
    // most one final assistant usage snapshot per turn, not deltas.
    usage: Option<u64>,
    published_usage: Option<u64>,
    final_error: Option<FixtureActivity>,
    published_error: Option<FixtureActivity>,
    last_sample: Option<(Instant, Sample)>,
}

type Sample = (TelemetryState, Option<u8>);

#[derive(Clone, Copy, PartialEq, Eq)]
enum RunActivity {
    Idle,
    BetweenTurns,
    InTurn,
    Settled,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Assistant {
    NotStarted,
    Open,
    Final,
}

impl RunActivity {
    fn active(self) -> bool {
        matches!(self, Self::BetweenTurns | Self::InTurn)
    }
}

impl Adapter {
    #[cfg(test)]
    pub(super) fn start(
        expected: AttemptSession,
        writer: &mut duplex::Writer,
    ) -> Result<Self, CliError> {
        Self::start_with_model(expected, writer, MODEL.into(), false)
    }

    pub(super) fn start_with_model(
        expected: AttemptSession,
        writer: &mut duplex::Writer,
        model: String,
        require_available_model: bool,
    ) -> Result<Self, CliError> {
        let startup = Uuid::new_v4();
        writer.install(
            startup,
            startup,
            frame(&json!({"type":"get_state", "id":startup}))?,
            Instant::now(),
        );
        Ok(Self {
            expected,
            model,
            startup,
            require_available_model,
            model_probe: None,
            bound: false,
            command: None,
            abort: None,
            aborted: false,
            run: RunActivity::Idle,
            retrying: false,
            compacting: false,
            queue_empty: true,
            queue_observed_after_claim: false,
            tools: BTreeSet::new(),
            assistant: Assistant::NotStarted,
            usage: None,
            published_usage: None,
            final_error: None,
            published_error: None,
            last_sample: None,
        })
    }

    pub(super) fn has_pending_command(&self) -> bool {
        self.command.is_some()
    }

    pub(super) fn can_abort(&self) -> bool {
        self.bound && self.command.is_none() && self.abort.is_none()
    }

    pub(super) fn interrupt(&mut self, writer: &mut duplex::Writer) -> Result<(), CliError> {
        let id = Uuid::new_v4();
        writer.install(
            id,
            id,
            frame(&json!({"type":"abort", "id":id}))?,
            Instant::now(),
        );
        self.abort = Some(id);
        Ok(())
    }

    pub(super) fn outcome(&self) -> taskfleet_core::conversation::TurnOutcome {
        use taskfleet_core::conversation::TurnOutcome;
        if self.aborted {
            TurnOutcome::Interrupted
        } else if self.final_error.is_some() {
            TurnOutcome::Failed
        } else {
            TurnOutcome::Completed
        }
    }

    pub(super) fn can_encode(&self, target: Target) -> bool {
        // Between exchanges, a live message has neither an idle session nor
        // an observed active turn to address. Wait rather than start work.
        if target.dialog().is_some() {
            return true;
        }
        !self.queue_stranded()
            && (target != Target::Message || self.run != RunActivity::BetweenTurns)
    }

    pub(super) fn queue_stranded(&self) -> bool {
        !self.run.active() && !self.queue_empty
    }

    pub(super) fn encode(
        &mut self,
        id: Uuid,
        target: Target,
        dialog: Option<(Uuid, Answer, Vec<u8>)>,
        body: &[u8],
    ) -> Result<Vec<u8>, CliError> {
        if target.dialog().is_some() {
            let (native, answer, detail) = dialog.ok_or_else(|| error("missing Pi dialog"))?;
            let payload = decode(body)?;
            let value = match answer {
                Answer::Confirm => json!({"confirmed":boolean(&payload)?}),
                Answer::Text => json!({"value":text(&payload)?}),
                Answer::Questions => return Err(error("unexpected Codex answer type for Pi")),
                Answer::Select { .. } => {
                    let options = decode(&detail)?;
                    let index = payload
                        .as_u64()
                        .and_then(|i| usize::try_from(i).ok())
                        .ok_or_else(|| error("invalid Pi selection"))?;
                    json!({"value":text(&options["options"][index])?})
                }
            };
            let mut value = value;
            value["type"] = json!("extension_ui_response");
            value["id"] = json!(native);
            return frame(&value);
        }
        if self.command.is_some() || !self.can_encode(target) {
            return Err(error("Pi input target is not safe to dispatch"));
        }
        // Unlike prompt with streamingBehavior, steer/follow_up cannot fall
        // back to starting an unrelated turn if Pi goes idle in flight.
        let command = match target {
            Target::Message if self.run == RunActivity::InTurn => "steer",
            Target::FollowUp if self.run.active() => "follow_up",
            _ => "prompt",
        };
        let body = std::str::from_utf8(body).map_err(|_| error("invalid private Pi text"))?;
        let role = if matches!(target, Target::ConversationPrompt { .. }) {
            "conversation"
        } else {
            "worker"
        };
        let bytes = frame(
            &json!({"type":command,"id":id,"message":format!("Taskfleet {role} input (literal text follows):\n\n{body}")}),
        )?;
        if matches!(target, Target::ConversationPrompt { .. }) {
            self.run = RunActivity::Idle;
            self.aborted = false;
            self.final_error = None;
        }
        self.command = Some((id, command));
        self.queue_observed_after_claim = false;
        Ok(bytes)
    }

    pub(super) fn receive(
        &mut self,
        record: &Value,
        writer: &mut duplex::Writer,
        began: bool,
    ) -> Result<Incoming, CliError> {
        let kind = text(&record["type"])?;
        if kind == "response" {
            let id = uuid(&record["id"])?;
            let command = text(&record["command"])?;
            let accepted = boolean(&record["success"])?;
            if !self.bound {
                let state = &record["data"];
                let (provider, model) = parse_model(&self.model).expect("qualified Pi model");
                if let Some(probe) = self.model_probe {
                    if id != probe
                        || command != "get_available_models"
                        || !accepted
                        || writer.ack(id, Instant::now()) != Some(id)
                    {
                        return Err(error("Pi model availability handshake failed"));
                    }
                    let models = state["models"]
                        .as_array()
                        .ok_or_else(|| error("invalid model availability response"))?;
                    if !models
                        .iter()
                        .any(|m| m["provider"] == provider && m["id"] == model)
                    {
                        return Ok(Incoming::SignInRequired);
                    }
                    self.bound = true;
                    return Ok(Incoming::Bound(self.expected.clone()));
                }
                if id != self.startup
                    || command != "get_state"
                    || !accepted
                    || writer.ack(id, Instant::now()) != Some(id)
                    || state["sessionFile"] != self.expected.resume_handle
                    || state["sessionId"] != self.expected.session_id
                    || state["model"]["provider"] != provider
                    || state["model"]["id"] != model
                    || boolean(&state["isStreaming"])?
                    || boolean(&state["isCompacting"])?
                    || state["pendingMessageCount"].as_u64() != Some(0)
                {
                    return Err(error("Pi startup identity, model, or idle state mismatch"));
                }
                if self.require_available_model {
                    let id = Uuid::new_v4();
                    self.model_probe = Some(id);
                    writer.install(
                        id,
                        id,
                        frame(&json!({"type":"get_available_models","id":id}))?,
                        Instant::now(),
                    );
                    return Ok(Incoming::None);
                }
                self.bound = true;
                return Ok(Incoming::Bound(self.expected.clone()));
            }
            if self.abort == Some(id) {
                if command != "abort" || !accepted || writer.ack(id, Instant::now()) != Some(id) {
                    return Err(error("Pi rejected the conversation stop control"));
                }
                self.abort = None;
                return Ok(Incoming::None);
            }
            if self.command != Some((id, command)) {
                return Err(error("uncorrelated Pi RPC response"));
            }
            let mut clear_error = false;
            if accepted {
                let disposition = text(&record["data"]["disposition"])?;
                match disposition {
                    "handled" if !self.run.active() => self.run = RunActivity::Settled,
                    "started" if command == "prompt" => {
                        clear_error = self.published_error.take().is_some();
                        self.final_error = None;
                        self.run = RunActivity::BetweenTurns;
                    }
                    // The pinned peer emits queue_update before a queued ack.
                    "handled" => (),
                    "queued" if self.queue_observed_after_claim => (),
                    _ => return Err(error("unexpected Pi prompt disposition")),
                }
            }
            self.command = None;
            return Ok(Incoming::Ack {
                id,
                accepted,
                clear_error,
            });
        }
        if !self.bound || !began {
            return Err(error("Pi emitted work before input authorization"));
        }
        match kind {
            "extension_ui_request" => return Self::dialog(record),
            "agent_start" => self.run = RunActivity::BetweenTurns,
            "turn_start" if self.run.active() => {
                if self.run != RunActivity::InTurn {
                    self.run = RunActivity::InTurn;
                    self.assistant = Assistant::NotStarted;
                    self.final_error = None;
                }
            }
            "turn_end" | "agent_end" if self.run.active() => {
                self.run = RunActivity::BetweenTurns;
                self.assistant = Assistant::NotStarted;
            }
            "tool_execution_start" if self.run.active() => {
                let id = text(&record["toolCallId"])?;
                if id.is_empty()
                    || id.len() > 256
                    || (!self.tools.contains(id) && self.tools.len() == 32)
                {
                    return Err(error("Pi tool identity or nesting exceeds telemetry bound"));
                }
                self.tools.insert(id.into());
            }
            "tool_execution_end" => {
                self.tools.remove(text(&record["toolCallId"])?);
            }
            "queue_update" => {
                self.queue_empty = ["steering", "followUp"]
                    .into_iter()
                    .map(|field| {
                        record[field]
                            .as_array()
                            .map(Vec::is_empty)
                            .ok_or_else(|| error("invalid Pi queue state"))
                    })
                    .collect::<Result<Vec<_>, _>>()?
                    .into_iter()
                    .all(|v| v);
                self.queue_observed_after_claim |= self.command.is_some() && !self.queue_empty;
            }
            "message_start"
                if self.run == RunActivity::InTurn
                    && self.assistant == Assistant::NotStarted
                    && record["message"]["role"] == "assistant" =>
            {
                self.assistant = Assistant::Open;
            }
            "message_end"
                if self.assistant == Assistant::Open
                    && record["message"]["role"] == "assistant" =>
            {
                self.assistant = Assistant::Final;
                let message = &record["message"];
                if let Some(total) = message["usage"]["totalTokens"].as_u64() {
                    self.usage = Some(
                        self.usage
                            .unwrap_or(0)
                            .checked_add(total)
                            .ok_or_else(|| error("Pi usage overflow"))?,
                    );
                }
                self.final_error =
                    (message["stopReason"] == "error").then(|| classify(&message["errorMessage"]));
            }
            "auto_retry_start" if self.run.active() => self.retrying = true,
            "auto_retry_end" if self.run.active() => {
                self.retrying = false;
                if boolean(&record["success"])? {
                    self.final_error = None;
                } else if self.final_error.is_none() && record["finalError"].is_string() {
                    self.final_error = Some(classify(&record["finalError"]));
                }
            }
            "auto_compaction_start" => self.compacting = true,
            "auto_compaction_end" => self.compacting = false,
            "agent_settled" if self.run.active() => {
                self.assistant = Assistant::NotStarted;
                self.run = RunActivity::Settled;
                self.aborted = boolean(&record["aborted"])?;
                if self.aborted {
                    self.final_error = None;
                }
            }
            // Non-authoritative, often sensitive deltas and history entries.
            _ => (),
        }
        Ok(Incoming::None)
    }

    fn dialog(record: &Value) -> Result<Incoming, CliError> {
        let answer = match text(&record["method"])? {
            "confirm" => Answer::Confirm,
            "input" | "editor" => Answer::Text,
            "select" => {
                let choices = record["options"]
                    .as_array()
                    .filter(|a| (1..=256).contains(&a.len()) && a.iter().all(Value::is_string))
                    .ok_or_else(|| error("invalid Pi dialog choices"))?;
                Answer::Select {
                    choices: choices.len() as u16,
                }
            }
            "notify" | "setStatus" | "setWidget" | "setTitle" | "set_editor_text" => {
                return Ok(Incoming::None)
            }
            _ => return Err(error("unsupported Pi dialog method")),
        };
        let timeout = match &record["timeout"] {
            Value::Null => 300_000,
            value => value
                .as_u64()
                .filter(|&t| t > 0)
                .ok_or_else(|| error("invalid Pi dialog timeout"))?
                .min(300_000),
        };
        let deadline = jiff::Timestamp::now()
            .checked_add(Duration::from_millis(timeout))
            .map_err(error)?;
        Ok(Incoming::Dialog {
            dialog: Dialog {
                id: Uuid::new_v4(),
                native: uuid(&record["id"])?,
                answer,
                deadline,
            },
            detail: serde_json::to_vec(record)
                .map_err(|_| error("cannot store private Pi dialog"))?,
        })
    }

    pub(super) fn error_change(&mut self, dialog_open: bool) -> Option<FixtureActivity> {
        let next = if self.is_settled(dialog_open) {
            self.final_error
        } else {
            return None;
        };
        if next == self.published_error {
            return None;
        }
        self.published_error = next;
        Some(next.unwrap_or(FixtureActivity::PiErrorCleared))
    }

    pub(super) fn usage_change(&mut self, dialog_open: bool) -> Option<FixtureActivity> {
        let total_tokens = self.usage?;
        if !self.is_settled(dialog_open) || self.published_usage == self.usage {
            return None;
        }
        self.published_usage = self.usage;
        Some(FixtureActivity::PiUsage { total_tokens })
    }

    pub(super) fn is_settled(&self, dialog_open: bool) -> bool {
        self.run == RunActivity::Settled
            && !self.retrying
            && !self.compacting
            && self.tools.is_empty()
            && self.queue_empty
            && !dialog_open
            && self.command.is_none()
            && self.abort.is_none()
    }

    pub(super) fn sample(
        &mut self,
        now: Instant,
        dialog_open: bool,
        shutdown: bool,
    ) -> Option<Sample> {
        let state = if shutdown {
            (TelemetryState::Shutdown, None)
        } else if !self.tools.is_empty() {
            (TelemetryState::ToolRunning, Some(self.tools.len() as u8))
        } else if self.is_settled(dialog_open) {
            (TelemetryState::Settled, None)
        } else if self.run.active() || self.retrying || self.compacting {
            (TelemetryState::AgentActive, None)
        } else {
            return None;
        };
        if let Some((sent, prev)) = self.last_sample {
            let elapsed = now.duration_since(sent);
            if prev.0 == TelemetryState::Shutdown
                || (!shutdown
                    && (elapsed < Duration::from_secs(2)
                        || (prev == state && elapsed < Duration::from_secs(30))))
            {
                return None;
            }
        }
        self.last_sample = Some((now, state));
        Some(state)
    }
}

fn classify(value: &Value) -> FixtureActivity {
    use crate::run::turn_error::TurnErrorKind;
    let summary = value.as_str().unwrap_or_default();
    let status_429 = summary
        .split(|c: char| !c.is_ascii_alphanumeric())
        .any(|part| part == "429");
    if status_429
        || summary.to_ascii_lowercase().contains("resource_exhausted")
        || crate::run::turn_error::classify(summary) == TurnErrorKind::RateLimit
    {
        FixtureActivity::PiRateLimit
    } else {
        FixtureActivity::PiModelError
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pacing_coalesces_activity_and_latches_shutdown_with_no_metadata_leak() {
        let mut writer = duplex::Writer::default();
        let now = Instant::now();
        let mut pi = Adapter::start(
            AttemptSession {
                session_id: Uuid::new_v4().to_string(),
                resume_handle: "/private/test.jsonl".into(),
            },
            &mut writer,
        )
        .unwrap();
        pi.bound = true;
        let sample = |pi: &mut Adapter, seconds, dialog_open, shutdown| {
            pi.sample(now + Duration::from_secs(seconds), dialog_open, shutdown)
        };
        assert_eq!(sample(&mut pi, 0, false, false), None);
        let tell = |pi: &mut Adapter, writer: &mut duplex::Writer, record| {
            assert!(matches!(
                pi.receive(&record, writer, true).unwrap(),
                Incoming::None
            ));
        };
        tell(&mut pi, &mut writer, json!({"type":"agent_start"}));
        tell(&mut pi, &mut writer, json!({"type":"turn_start"}));
        assert_eq!(
            sample(&mut pi, 0, false, false),
            Some((TelemetryState::AgentActive, None))
        );
        for id in ["outer", "inner", "inner"] {
            tell(
                &mut pi,
                &mut writer,
                json!({"type":"tool_execution_start", "toolCallId":id}),
            );
        }
        assert_eq!(sample(&mut pi, 1, false, false), None);
        assert_eq!(
            sample(&mut pi, 2, false, false),
            Some((TelemetryState::ToolRunning, Some(2)))
        );
        assert_eq!(sample(&mut pi, 31, false, false), None);
        assert_eq!(
            sample(&mut pi, 32, false, false),
            Some((TelemetryState::ToolRunning, Some(2)))
        );
        for id in ["outer", "inner", "inner"] {
            tell(
                &mut pi,
                &mut writer,
                json!({"type":"tool_execution_end", "toolCallId":id}),
            );
        }
        tell(&mut pi, &mut writer, json!({"type":"agent_end"}));
        assert_eq!(
            sample(&mut pi, 34, false, false),
            Some((TelemetryState::AgentActive, None))
        );
        tell(
            &mut pi,
            &mut writer,
            json!({"type":"agent_settled", "aborted":true}),
        );
        assert_eq!(pi.error_change(false), None);
        assert_eq!(sample(&mut pi, 36, true, false), None);
        assert_eq!(
            sample(&mut pi, 36, false, false),
            Some((TelemetryState::Settled, None))
        );
        assert_eq!(
            sample(&mut pi, 36, false, true),
            Some((TelemetryState::Shutdown, None))
        );
        tell(&mut pi, &mut writer, json!({"type":"agent_start"}));
        assert_eq!(sample(&mut pi, 100, false, false), None);
    }

    #[test]
    fn stale_steer_cannot_run_in_a_later_prompt() {
        for settle_first in [false, true] {
            let mut writer = duplex::Writer::default();
            let mut pi = Adapter::start(
                AttemptSession {
                    session_id: Uuid::new_v4().to_string(),
                    resume_handle: "/private/test.jsonl".into(),
                },
                &mut writer,
            )
            .unwrap();
            pi.bound = true;
            pi.run = RunActivity::InTurn;
            let steer = Uuid::new_v4();
            assert_eq!(
                decode(&pi.encode(steer, Target::Message, None, b"steer").unwrap()).unwrap()
                    ["type"],
                "steer"
            );
            let settled = json!({"type":"agent_settled", "aborted":false});
            let queued = json!({"type":"queue_update", "steering":["steer"], "followUp":[]});
            let records = if settle_first {
                [settled, queued]
            } else {
                [queued, settled]
            };
            for record in records {
                pi.receive(&record, &mut writer, true).unwrap();
            }
            let response = json!({"type":"response", "id":steer, "command":"steer", "success":true,
                "data":{"disposition":"queued"}});
            assert!(matches!(
                pi.receive(&response, &mut writer, true).unwrap(),
                Incoming::Ack { accepted: true, .. }
            ));
            assert!(!pi.has_pending_command());
            assert!(pi.queue_stranded());
            for target in [Target::Message, Target::FollowUp] {
                assert!(!pi.can_encode(target));
                assert!(pi
                    .encode(Uuid::new_v4(), target, None, b"unrelated")
                    .is_err());
            }
        }
    }

    #[test]
    fn wrong_session_in_get_state_cannot_bind() {
        let mut writer = duplex::Writer::default();
        let mut pi = Adapter::start(
            AttemptSession {
                session_id: Uuid::new_v4().to_string(),
                resume_handle: "/private/test.jsonl".into(),
            },
            &mut writer,
        )
        .unwrap();
        writer.tick(&mut Vec::new(), Instant::now()).unwrap();
        let foreign = json!({"type":"response", "id":pi.startup, "command":"get_state", "success":true,
            "data":{"sessionFile":pi.expected.resume_handle,"sessionId":Uuid::new_v4(),
                "model":{"provider":"fixture","id":"model"}, "isStreaming":false,
                "isCompacting":false,"pendingMessageCount":0}});
        assert!(pi.receive(&foreign, &mut writer, false).is_err());
        assert!(!pi.bound);
    }
}
