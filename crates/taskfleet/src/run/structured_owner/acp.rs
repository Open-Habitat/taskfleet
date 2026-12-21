//! The pinned Antigravity ACP v1 peer. ACP has no prompt-start receipt: only
//! the correlated final response closes delivery. Updates are not receipts.

use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::os::unix::fs::MetadataExt;
use std::path::Path;
use std::process::Command;
use std::time::{Duration, Instant};

use serde_json::{json, Value};
use taskfleet_core::conversation::{NativeBinding, TurnOutcome};
use taskfleet_core::structured::delivery::{Answer, Dialog, Target, AGY_ACP};
use taskfleet_core::structured::{AttemptCandidate, AttemptSession};
use uuid::Uuid;

use super::native_sign_in::{Probe, Status};
use super::{duplex, error, writer_fence};
use crate::error::CliError;

#[cfg(test)]
mod tests;
mod timeline;
pub(super) use timeline::read as read_history;

const VERSION: &str = "1.5.28";
const PROBE_DIGEST: &str = "ac7c7ffdd49aad6a38cf7c71177782c29d2e8d6d7c7508951ba8674cca3dfb16";
// A status-only pin is not evidence for signed-in replay, permissions or drain.
const INPUT_DIGEST: Option<&str> = None;
const MAX_TOOLS: usize = 96;
pub(super) const MAX_DETAIL: usize = 8192;

pub(super) fn candidate(executable: &str, home: &str) -> Result<AttemptCandidate, CliError> {
    Ok(AttemptCandidate {
        candidate_index: 0,
        harness: "agy".into(),
        executable: executable.into(),
        executable_digest: PROBE_DIGEST.into(),
        version: VERSION.into(),
        adapter_revision: AGY_ACP.into(),
        model: "native-default".into(),
        settings_sources: vec![home.into(), home_identity(Path::new(home))?],
        trust_policy: "private-owner-manual-acp-v1".into(),
        capabilities: [
            "interactive",
            "resume",
            "history",
            "tools",
            "thinking",
            "approve_once",
            "interrupt",
        ]
        .map(str::to_owned)
        .to_vec(),
    })
}

pub(super) fn recorded(c: &AttemptCandidate) -> bool {
    c.harness == "agy"
        && c.adapter_revision == AGY_ACP
        && c.version == VERSION
        && c.trust_policy == "private-owner-manual-acp-v1"
        && c.candidate_index == 0
        && matches!(c.settings_sources.len(), 2 | 3)
        && c.model == "native-default"
        && c.settings_sources.get(2).is_none_or(|s| label(s))
}

fn home_identity(path: &Path) -> Result<String, CliError> {
    if !path.is_absolute() || path.canonicalize().map_err(error)? != path {
        return Err(error("ACP native home must be canonical"));
    }
    let fd = writer_fence::open_directory(path, 1, false).map_err(error)?;
    let m = fd.metadata().map_err(error)?;
    let birth = m
        .created()
        .map_err(error)?
        .duration_since(std::time::UNIX_EPOCH)
        .map_err(error)?;
    Ok(format!(
        "{}:{}:{}:{}",
        m.dev(),
        m.ino(),
        birth.as_secs(),
        birth.subsec_nanos()
    ))
}

pub(super) fn native_home(c: &AttemptCandidate) -> Result<&Path, CliError> {
    if !recorded(c) {
        return Err(error("not a recorded ACP conversation candidate"));
    }
    let home = Path::new(&c.settings_sources[0]);
    if home_identity(home)? != c.settings_sources[1] {
        return Err(error("ACP native home identity changed"));
    }
    Ok(home)
}

fn verify_binary(c: &AttemptCandidate) -> Result<(), CliError> {
    let path = Path::new(&c.executable);
    if !cfg!(all(target_os = "linux", target_arch = "x86_64"))
        || !path.is_absolute()
        || path.canonicalize().map_err(error)? != path
        || !path
            .metadata()
            .is_ok_and(|m| m.is_file() && m.mode() & 0o111 != 0)
        || super::digest(&mut std::fs::File::open(path).map_err(error)?)? != c.executable_digest
    {
        return Err(error(
            "Antigravity executable differs from its reviewed pin",
        ));
    }
    Ok(())
}

fn inactive() -> CliError {
    CliError::user(
        "conversation_inactive",
        "Antigravity conversation input is not qualified in this build",
    )
}

pub(super) fn qualify(mut c: AttemptCandidate) -> Result<AttemptCandidate, CliError> {
    c.executable_digest = INPUT_DIGEST.ok_or_else(inactive)?.into();
    verify_release(&c)?;
    Ok(c)
}

pub(super) fn allowed(c: &AttemptCandidate) -> bool {
    recorded(c) && INPUT_DIGEST == Some(c.executable_digest.as_str())
}

pub(super) fn verify_release(c: &AttemptCandidate) -> Result<(), CliError> {
    if !allowed(c) {
        return Err(inactive());
    }
    native_home(c)?;
    verify_binary(c)
}

pub(super) fn import_session(c: &AttemptCandidate) -> Option<&str> {
    c.settings_sources.get(2).map(String::as_str)
}

pub(super) fn configure(cmd: &mut Command, home: &Path) {
    // Use the ordinary local same-UID bus only, not a forwarded bus address,
    // inherited auth overrides, alternate XDG profile, or injected MCP tools.
    let runtime = format!("/run/user/{}", unsafe { libc::geteuid() });
    cmd.env_clear()
        .env("PATH", "/usr/bin:/bin")
        .env("HOME", home)
        .env("LANG", "C.UTF-8")
        .env("AGY_CLI_DISABLE_AUTO_UPDATE", "true");
    // An isolated HOME must not fall through to the real user's keyring.
    let mut pwd = std::mem::MaybeUninit::<libc::passwd>::uninit();
    let mut found = std::ptr::null_mut();
    let mut buf = [0; 16384];
    let local_bus = unsafe {
        use std::os::unix::ffi::OsStrExt as _;
        libc::getpwuid_r(
            libc::geteuid(),
            pwd.as_mut_ptr(),
            buf.as_mut_ptr(),
            buf.len(),
            &raw mut found,
        ) == 0
            && !found.is_null()
            && !(*found).pw_dir.is_null()
            && std::ffi::CStr::from_ptr((*found).pw_dir).to_bytes() == home.as_os_str().as_bytes()
    };
    if local_bus {
        cmd.env("XDG_RUNTIME_DIR", &runtime).env(
            "DBUS_SESSION_BUS_ADDRESS",
            format!("unix:path={runtime}/bus"),
        );
    } else {
        cmd.env("DBUS_SESSION_BUS_ADDRESS", "unix:path=/dev/null");
    }
}

pub(super) fn probe_sign_in(c: &AttemptCandidate) -> Probe {
    if c.executable_digest != PROBE_DIGEST || verify_binary(c).is_err() {
        return Probe::Unqualified;
    }
    let Ok(home) = native_home(c) else {
        return Probe::Unqualified;
    };
    Probe::observe(home, "agy_home", || login_status(c, home))
}

fn login_status(c: &AttemptCandidate, home: &Path) -> Option<Status> {
    use crate::proc::{run_with_timeout, TimedOutcome};
    // `login --status` is the native read-only status command, not login.
    let mut cmd = Command::new(&c.executable);
    configure(&mut cmd, home);
    cmd.current_dir(home).args(["login", "--status"]);
    match run_with_timeout(cmd, Duration::from_secs(3), 4096) {
        TimedOutcome::Exited {
            status,
            stdout,
            stderr,
        } if !stdout.truncated && !stderr.truncated => {
            if status.success() {
                Some(Status::Present)
            } else if status.code() == Some(1)
                && String::from_utf8_lossy(&stderr.bytes)
                    .lines()
                    .any(|line| line == "Error: not signed in; run 'antigravity login' to sign in")
            {
                Some(Status::Required)
            } else {
                None
            }
        }
        _ => None,
    }
}

fn label(s: &str) -> bool {
    !s.trim().is_empty() && s.len() <= 256 && !s.chars().any(char::is_control)
}
fn identity(v: &Value) -> Result<&str, CliError> {
    v.as_str()
        .filter(|s| label(s))
        .ok_or_else(|| error("invalid ACP identity"))
}

pub(super) fn binding(c: &AttemptCandidate, session: &str) -> Result<NativeBinding, CliError> {
    if !label(session) {
        return Err(error("invalid ACP session ID"));
    }
    native_home(c)?;
    Ok(NativeBinding {
        harness: "agy".into(),
        store: c.settings_sources[1].clone(),
        session: AttemptSession {
            session_id: session.into(),
            resume_handle: session.into(),
        },
    })
}

fn request(id: Uuid, method: &str, params: Value) -> Result<Vec<u8>, CliError> {
    duplex::json_line(&json!({"jsonrpc":"2.0","id":id,"method":method,"params":params}))
}
fn respond(id: &Value, outcome: Value) -> Result<Vec<u8>, CliError> {
    duplex::json_line(&json!({"jsonrpc":"2.0","id":id,"result":{"outcome":outcome}}))
}
fn cancelled(id: &Value) -> Result<Vec<u8>, CliError> {
    respond(id, json!({"outcome":"cancelled"}))
}

pub(super) enum Incoming {
    None,
    Bound(AttemptSession),
    SignInRequired,
    Ack { id: Uuid, accepted: bool },
    Dialog(Dialog, Vec<u8>),
}

struct Permission {
    local: Uuid,
    id: Value,
    call: String,
    detail: Vec<u8>,
}

pub(super) struct Adapter {
    cwd: String,
    expected: Option<String>,
    setup: Option<(Uuid, bool)>, // initialize, then exactly one load or new
    session: Option<String>,
    prompt: Option<Uuid>,
    outcome: Option<TurnOutcome>,
    stopping: bool,
    cancelled_replies: VecDeque<Vec<u8>>,
    permission: Option<Permission>,
    sending_call: Option<String>,
    seen: BTreeSet<String>,
    tools: BTreeMap<String, Value>,
    timeline: timeline::Timeline,
}

impl Adapter {
    pub(super) fn start(
        cwd: &str,
        expected: Option<&str>,
        writer: &mut duplex::Writer,
    ) -> Result<Self, CliError> {
        let id = Uuid::new_v4();
        writer.install(id, id, request(id, "initialize", json!({"protocolVersion":1,"clientCapabilities":{},"clientInfo":{"name":"taskfleet","version":env!("CARGO_PKG_VERSION")}}))?, Instant::now());
        Ok(Self {
            cwd: cwd.into(),
            expected: expected.map(str::to_owned),
            setup: Some((id, true)),
            session: None,
            prompt: None,
            outcome: None,
            stopping: false,
            cancelled_replies: VecDeque::new(),
            permission: None,
            sending_call: None,
            seen: BTreeSet::new(),
            tools: BTreeMap::new(),
            timeline: timeline::Timeline::default(),
        })
    }

    pub(super) fn can_encode(&self, target: Target) -> bool {
        self.session.is_some()
            && !self.stopping
            && match target {
                Target::ConversationPrompt { .. } => {
                    self.prompt.is_none() && self.permission.is_none()
                }
                Target::ConversationReply { .. } => {
                    self.prompt.is_some() && self.permission.is_some()
                }
                _ => false,
            }
    }

    pub(super) fn encode(
        &mut self,
        id: Uuid,
        target: Target,
        detail: Option<(Uuid, Answer, Vec<u8>)>,
        body: &[u8],
    ) -> Result<Vec<u8>, CliError> {
        if !self.can_encode(target) {
            return Err(error("ACP input is not available"));
        }
        if let Target::ConversationReply { .. } = target {
            let (native, answer, bytes) = detail.ok_or_else(|| error("missing ACP decision"))?;
            let pending = self
                .permission
                .as_ref()
                .ok_or_else(|| error("no pending ACP permission"))?;
            if native != pending.local
                || answer != Answer::Confirm
                || bytes.strip_suffix(b"\n").unwrap_or(&bytes) != pending.detail
            {
                return Err(error("ACP permission action changed"));
            }
            let option = validate_reply(&bytes, body)?;
            let frame = respond(&pending.id, json!({"outcome":"selected","optionId":option}))?;
            self.sending_call = Some(pending.call.clone());
            self.permission = None;
            return Ok(frame);
        }
        let text = std::str::from_utf8(body).map_err(|_| error("invalid ACP prompt text"))?;
        let frame = request(
            id,
            "session/prompt",
            json!({"sessionId":self.session,"prompt":[{"type":"text","text":text}]}),
        )?;
        self.prompt = Some(id);
        self.outcome = None;
        self.tools.clear();
        self.timeline.break_chunk();
        self.timeline.chunk("user", text);
        Ok(frame)
    }

    pub(super) fn receive(
        &mut self,
        row: &Value,
        writer: &mut duplex::Writer,
    ) -> Result<Incoming, CliError> {
        if row["jsonrpc"] != "2.0" {
            return Err(error("invalid ACP envelope"));
        }
        match row.get("method") {
            None => self.response(row, writer),
            Some(method) => {
                if row.get("result").is_some() || row.get("error").is_some() {
                    return Err(error("ambiguous ACP frame"));
                }
                let params = &row["params"];
                let session = self.session.as_deref().or({
                    if matches!(self.setup, Some((_, false))) {
                        self.expected.as_deref()
                    } else {
                        None
                    }
                });
                if Some(identity(&params["sessionId"])?) != session {
                    return Err(error("ACP frame belongs to another session"));
                }
                if method == "session/update" && row.get("id").is_none() {
                    self.update(&params["update"])?;
                    return Ok(Incoming::None);
                }
                if method == "session/request_permission" && self.prompt.is_some() {
                    let id = &row["id"];
                    self.permission_id(id)?;
                    if self.stopping {
                        if self.cancelled_replies.len() >= 16 {
                            return Err(error("too many pending ACP cancellations"));
                        }
                        self.cancelled_replies.push_back(cancelled(id)?);
                        return Ok(Incoming::None);
                    }
                    return self.permission(id, params);
                }
                Err(error("unexpected ACP request; no authority granted"))
            }
        }
    }

    fn response(&mut self, row: &Value, writer: &mut duplex::Writer) -> Result<Incoming, CliError> {
        let id =
            Uuid::parse_str(identity(&row["id"])?).map_err(|_| error("invalid ACP response ID"))?;
        let result = row.get("result").filter(|v| v.is_object());
        let failure = row["error"]["code"].as_i64();
        if result.is_some() == failure.is_some()
            || (result.is_some() && row.get("error").is_some())
            || (failure.is_some() && row.get("result").is_some())
        {
            return Err(error("malformed ACP response"));
        }
        if let Some((expected, init)) = self.setup {
            if id != expected || writer.ack(id, Instant::now()) != Some(id) {
                return Err(error("uncorrelated ACP setup response"));
            }
            if failure == Some(-32000) && row["error"]["message"] == "Authentication required" {
                return Ok(Incoming::SignInRequired);
            }
            let result = result.ok_or_else(|| error("ACP history or setup unavailable"))?;
            if init {
                if result["protocolVersion"] != 1
                    || result["agentInfo"]["name"] != "Antigravity ACP Server"
                    || result["agentInfo"]["version"] != VERSION
                    || result["agentCapabilities"]["loadSession"] != true
                {
                    return Err(error("ACP peer cannot prove the pinned load protocol"));
                }
                let next = Uuid::new_v4();
                let mut params = json!({"cwd":self.cwd,"mcpServers":[]});
                let method = if let Some(session) = &self.expected {
                    params["sessionId"] = json!(session);
                    "session/load"
                } else {
                    "session/new"
                };
                writer.install(next, next, request(next, method, params)?, Instant::now());
                self.setup = Some((next, false));
                return Ok(Incoming::None);
            }
            let session = if let Some(expected) = &self.expected {
                if result.get("sessionId").is_some_and(|id| id != expected)
                    || !self.timeline.replayed()
                {
                    return Err(error("ACP did not replay the exact saved history"));
                }
                expected.clone()
            } else {
                identity(&result["sessionId"])?.into()
            };
            self.setup = None;
            self.session = Some(session.clone());
            self.tools.clear();
            self.timeline.break_chunk();
            return Ok(Incoming::Bound(AttemptSession {
                session_id: session.clone(),
                resume_handle: session,
            }));
        }
        if self.prompt != Some(id) || self.permission.is_some() || self.sending_call.is_some() {
            return Err(error(
                "ACP result is uncorrelated or overlapped an unanswered permission",
            ));
        }
        // Missing/malformed results give no delivery evidence. An RPC error
        // does not prove a prompt never started, so leave the receipt uncertain.
        let stop = result
            .and_then(|r| r["stopReason"].as_str())
            .ok_or_else(|| error("ACP prompt outcome unknown"))?;
        let outcome = match stop {
            "end_turn" | "stop_sequence" => TurnOutcome::Completed,
            "cancelled" if self.stopping => TurnOutcome::Interrupted,
            "cancelled" | "max_tokens" | "max_turn_requests" | "refusal" => TurnOutcome::Failed,
            _ => return Err(error("unknown ACP stop reason")),
        };
        for (call, tool) in &mut self.tools {
            if matches!(tool["status"].as_str(), Some("completed" | "failed")) {
                continue;
            }
            // Correlated `cancelled` positively attests that the native
            // operations were aborted; ACP does not require final tool rows.
            if outcome != TurnOutcome::Interrupted {
                return Err(error("ACP result did not drain observed tools"));
            }
            tool["status"] = json!("cancelled");
            self.timeline.tool(call, tool, None);
        }
        self.timeline.break_chunk();
        self.prompt = None;
        self.stopping = false;
        self.outcome = Some(outcome);
        Ok(Incoming::Ack { id, accepted: true })
    }

    fn update(&mut self, u: &Value) -> Result<(), CliError> {
        let kind = u["sessionUpdate"]
            .as_str()
            .ok_or_else(|| error("invalid ACP update"))?;
        if matches!(
            kind,
            "available_commands_update"
                | "current_mode_update"
                | "config_option_update"
                | "session_info_update"
                | "usage_update"
                | "plan"
        ) {
            return Ok(()); // No control authority or raw data from these display-only hints.
        }
        let replay = self.session.is_none() && self.expected.is_some();
        if self.prompt.is_none() && !replay {
            return Err(error("unexpected ACP work outside a prompt"));
        }
        match kind {
            "agent_message_chunk" | "agent_thought_chunk" | "user_message_chunk" => {
                if kind == "user_message_chunk" && !replay {
                    return Err(error("unexpected ACP user replay during prompt"));
                }
                let block = &u["content"];
                if block["type"] == "text" {
                    let text = block["text"]
                        .as_str()
                        .ok_or_else(|| error("invalid ACP text chunk"))?;
                    self.timeline.chunk(
                        match kind {
                            "agent_message_chunk" => "assistant",
                            "agent_thought_chunk" => "thinking",
                            _ => "user",
                        },
                        text,
                    );
                } else {
                    self.timeline.gap();
                }
            }
            "tool_call" | "tool_call_update" => {
                let call = identity(&u["toolCallId"])?;
                if self.permission.as_ref().is_some_and(|p| p.call == call)
                    || self.sending_call.as_deref() == Some(call)
                {
                    // Do not guess whether a same-call update keeps the exact
                    // pending action valid. Containment closes the dialog.
                    return Err(error("ACP tool changed during a permission request"));
                }
                if (replay || kind == "tool_call")
                    && !self.tools.contains_key(call)
                    && self.tools.len() >= MAX_TOOLS
                {
                    // Replay is display-only, including prior interrupted
                    // tools. A live turn may retire only proven finished tools.
                    let retired = self
                        .tools
                        .iter()
                        .find(|(_, tool)| {
                            replay
                                || matches!(tool["status"].as_str(), Some("completed" | "failed"))
                        })
                        .map(|(id, _)| id.clone());
                    if let Some(retired) = retired {
                        self.tools.remove(&retired);
                    }
                }
                let mut tool = if kind == "tool_call" {
                    if self.tools.contains_key(call) || self.tools.len() >= MAX_TOOLS {
                        return Err(error("duplicate or excessive ACP tools"));
                    }
                    json!({"status":"pending"})
                } else if let Some(existing) = self.tools.get(call) {
                    existing.clone()
                } else if replay && self.tools.len() < MAX_TOOLS {
                    self.timeline.gap();
                    json!({"status":"pending"})
                } else {
                    return Err(error("ACP tool update has no start"));
                };
                for field in ["title", "kind", "status"] {
                    if let Some(value) = u.get(field).filter(|v| !v.is_null()) {
                        tool[field] = json!(identity(value)?);
                    }
                }
                if !matches!(
                    tool["status"].as_str(),
                    Some("pending" | "in_progress" | "completed" | "failed")
                ) {
                    return Err(error("unrecognized ACP tool status"));
                }
                if let Some(raw) = u.get("rawInput").filter(|raw| !raw.is_null()) {
                    if serde_json::to_vec(raw).map_err(error)?.len() > 8192 {
                        return Err(error("ACP tool input exceeds its bound"));
                    }
                    tool["rawInput"] = raw.clone();
                }
                self.timeline.tool(call, &tool, u.get("content"));
                self.tools.insert(call.to_owned(), tool);
            }
            _ => self.timeline.gap(),
        }
        Ok(())
    }

    fn permission_id(&mut self, id: &Value) -> Result<(), CliError> {
        if self.seen.len() >= 4096
            || !(id.is_i64() || id.as_str().is_some_and(label))
            || !self.seen.insert(id.to_string())
        {
            return Err(error("repeated or invalid ACP permission identity"));
        }
        Ok(())
    }

    fn permission(&mut self, id: &Value, params: &Value) -> Result<Incoming, CliError> {
        if self.permission.is_some() || self.sending_call.is_some() {
            return Err(error("overlapping ACP permission request"));
        }
        let action = &params["toolCall"];
        let call = identity(&action["toolCallId"])?;
        let consistent = self.tools.get(call).is_some_and(|known| {
            matches!(known["status"].as_str(), Some("pending" | "in_progress"))
                && ["rawInput", "title", "kind"]
                    .iter()
                    .all(|field| known[*field].is_null() || known[*field] == action[*field])
        });
        let detail = detail(action, &params["options"], consistent)?;
        let native = Uuid::new_v4();
        let dialog = Dialog {
            id: Uuid::new_v4(),
            native,
            answer: Answer::Confirm,
            deadline: jiff::Timestamp::now()
                .checked_add(Duration::from_secs(120))
                .map_err(error)?,
        };
        self.permission = Some(Permission {
            local: native,
            id: id.clone(),
            call: call.into(),
            detail: detail.clone(),
        });
        Ok(Incoming::Dialog(dialog, detail))
    }

    pub(super) fn interrupt(&mut self) -> Result<Vec<u8>, CliError> {
        if self.prompt.is_none() {
            return Err(error("no ACP prompt to stop"));
        }
        let mut bytes = duplex::json_line(
            &json!({"jsonrpc":"2.0","method":"session/cancel","params":{"sessionId":self.session}}),
        )?;
        if let Some(p) = self.permission.take() {
            bytes.extend(cancelled(&p.id)?);
        }
        self.stopping = true;
        Ok(bytes)
    }

    pub(super) fn take_cancelled(&mut self) -> Option<Vec<u8>> {
        self.cancelled_replies.pop_front()
    }

    pub(super) fn reply_written(&mut self) {
        self.sending_call = None;
    }

    pub(super) fn turn_id(&self) -> Option<Uuid> {
        self.prompt
    }

    pub(super) fn outcome(&self) -> Option<TurnOutcome> {
        self.outcome
    }
    pub(super) fn can_park(&self) -> bool {
        self.session.is_some() && self.prompt.is_none() && self.permission.is_none()
    }

    pub(super) fn publish(
        &mut self,
        paths: &taskfleet_core::RunPaths,
        epoch: &taskfleet_core::structured::AttemptEpoch,
    ) -> Result<(), CliError> {
        if let Some(session) = &self.session {
            self.timeline.publish(paths, epoch, session, &self.cwd)?;
        }
        Ok(())
    }
}

fn detail(action: &Value, options: &Value, consistent: bool) -> Result<Vec<u8>, CliError> {
    let all = options
        .as_array()
        .filter(|v| !v.is_empty() && v.len() <= 16)
        .ok_or_else(|| error("invalid ACP options"))?;
    let mut ids = BTreeSet::new();
    let (mut allow, mut deny) = (None, None);
    for opt in all {
        let id = identity(&opt["optionId"])?;
        identity(&opt["name"])?;
        if !ids.insert(id) {
            return Err(error("duplicate ACP option ID"));
        }
        match opt["kind"].as_str() {
            Some("allow_once") if allow.is_none() => allow = Some(opt),
            Some("reject_once") if deny.is_none() => deny = Some(opt),
            Some("allow_always" | "reject_always") => (),
            _ => return Err(error("ambiguous ACP permission options")),
        }
    }
    // A title (or arbitrary rawInput) is not an immutable action. Only a
    // fully displayed command and absolute working directory can be offered.
    let complete = consistent
        && identity(&action["title"]).is_ok()
        && action["kind"] == "execute"
        && action["rawInput"].as_object().is_some_and(|o| o.len() == 2)
        && action["rawInput"]["command"].as_str().is_some_and(label)
        && action["rawInput"]["cwd"]
            .as_str()
            .is_some_and(|s| label(s) && Path::new(s).is_absolute());
    let deny = deny.ok_or_else(|| error("ACP did not offer a one-shot denial"))?;
    let option = |o: &Value| json!({"optionId":o["optionId"],"name":o["name"],"kind":o["kind"]});
    let displayed = json!({"toolCallId":action["toolCallId"],
        "title":identity(&action["title"]).ok(),"kind":identity(&action["kind"]).ok(),
        "rawInput":complete.then(|| action["rawInput"].clone())});
    let detail = json!({"kind":"confirm","action":displayed,"allow_once":allow.filter(|_| complete).map(option),"deny":option(deny)});
    let bytes = serde_json::to_vec(&detail).map_err(error)?;
    if bytes.len() > MAX_DETAIL {
        return Err(error(
            "ACP permission detail exceeds the private display limit",
        ));
    }
    Ok(bytes)
}

pub(super) fn dialog_view(bytes: &[u8]) -> Result<Value, CliError> {
    serde_json::from_slice(bytes).map_err(|_| error("invalid ACP dialog detail"))
}
pub(super) fn validate_reply(bytes: &[u8], body: &[u8]) -> Result<String, CliError> {
    let detail = dialog_view(bytes)?;
    let option = match serde_json::from_slice::<bool>(body) {
        Ok(true) => &detail["allow_once"],
        Ok(false) => &detail["deny"],
        Err(_) => {
            return Err(CliError::user(
                "invalid_dialog_answer",
                "ACP accepts only true for allow once or false for deny",
            ))
        }
    };
    Ok(identity(&option["optionId"])
        .map_err(|_| {
            CliError::user(
                "invalid_dialog_answer",
                "ACP did not offer that choice for the displayed action",
            )
        })?
        .into())
}
