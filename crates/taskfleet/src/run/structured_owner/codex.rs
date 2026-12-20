//! Codex app-server 0.156.1 stdio dialect. Only disposable fixture admission
//! uses this adapter. RPC success, settlement and the process exit are distinct.

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use taskfleet_core::structured::delivery::{Answer, Dialog, Target, CODEX_RPC};
use taskfleet_core::structured::{AttemptCandidate, AttemptSession, FixtureActivity};
use taskfleet_core::RunPaths;
use uuid::Uuid;

use super::{duplex, error, writer_fence};
use crate::error::CliError;
use crate::run::transcripts::codex_history::Entry;

const VERSION: &str = "0.156.1";
const MODEL: &str = "fixture-model";
const HOME: &str = "codex-fixture-home";
const PROVIDER: &str = "openai";
const APPROVAL: &str = "on-request";
const MAX_TOOLS: usize = 64;

pub(super) fn candidate(executable: &str, digest: String) -> AttemptCandidate {
    AttemptCandidate {
        candidate_index: 0,
        harness: "codex".into(),
        executable: executable.into(),
        executable_digest: digest,
        version: VERSION.into(),
        adapter_revision: CODEX_RPC.into(),
        model: MODEL.into(),
        settings_sources: vec![],
        trust_policy: "fixture-only-read-only-no-network-user-approval".into(),
        capabilities: [
            "correlated-delivery",
            "typed-dialog",
            "thread-usage",
            "normalized-history",
        ]
        .map(str::to_owned)
        .to_vec(),
    }
}

pub(super) fn qualified(c: &AttemptCandidate) -> bool {
    c == &candidate(&c.executable, c.executable_digest.clone())
}

pub(super) fn home(paths: &RunPaths) -> PathBuf {
    paths.root.join(HOME)
}

pub(super) fn prepare(paths: &RunPaths) -> Result<(), CliError> {
    writer_fence::open_directory(&home(paths), 4, true).map_err(error)?;
    Ok(())
}

pub(super) fn configure(cmd: &mut Command, paths: &RunPaths) -> Result<(), CliError> {
    writer_fence::open_directory(&home(paths), 4, false).map_err(error)?;
    cmd.env("HOME", home(paths))
        .env("CODEX_HOME", home(paths))
        .args(["app-server", "--listen", "stdio://"]);
    Ok(())
}

pub(super) fn check_version(cmd: Command) -> Result<(), CliError> {
    use crate::proc::{run_with_timeout, TimedOutcome};
    match run_with_timeout(cmd, Duration::from_secs(2), 128) {
        TimedOutcome::Exited { status, stdout, .. }
            if status.success()
                && !stdout.truncated
                && std::str::from_utf8(&stdout.bytes)
                    .is_ok_and(|s| s.trim() == "codex-cli 0.156.1") =>
        {
            Ok(())
        }
        _ => Err(error(
            "Codex executable did not report the pinned fixture version",
        )),
    }
}

fn text(value: &Value) -> Result<&str, CliError> {
    value
        .as_str()
        .ok_or_else(|| error("invalid Codex text field"))
}

fn identity(value: &Value) -> Result<&str, CliError> {
    text(value).and_then(|s| {
        if !s.is_empty() && s.len() <= 256 && !s.chars().any(char::is_control) {
            Ok(s)
        } else {
            Err(error("invalid Codex identity"))
        }
    })
}

fn rpc(id: Uuid, method: &str, params: Value) -> Result<Vec<u8>, CliError> {
    frame(&json!({"id":id,"method":method,"params":params}))
}

fn frame(value: &Value) -> Result<Vec<u8>, CliError> {
    super::duplex::json_line(value)
}

#[derive(Clone, Debug, Eq, Ord, PartialEq, PartialOrd, Serialize, Deserialize)]
#[serde(untagged)]
enum RequestId {
    String(String),
    Number(i64),
}

impl RequestId {
    fn parse(value: &Value) -> Result<Self, CliError> {
        if let Some(n) = value.as_i64() {
            return Ok(Self::Number(n));
        }
        Ok(Self::String(identity(value)?.to_owned()))
    }
}

#[derive(Clone, Copy, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
enum DialogKind {
    CommandApproval,
    FileApproval,
    UserInput,
}

#[derive(Serialize, Deserialize)]
struct DialogDetail {
    kind: DialogKind,
    // Never use the Taskfleet opaque ID as a JSON-RPC ID. Numeric and string
    // IDs are distinct, and the same ID in the other direction is unrelated.
    rpc_id: RequestId,
    prompt: Value,
}

impl DialogDetail {
    fn decode(bytes: &[u8]) -> Result<Self, CliError> {
        serde_json::from_slice(bytes).map_err(|_| error("invalid private Codex dialog"))
    }

    fn result(&self, body: &[u8]) -> Result<Value, CliError> {
        let answer: Value = serde_json::from_slice(body).map_err(|_| invalid_answer())?;
        match self.kind {
            DialogKind::CommandApproval | DialogKind::FileApproval => {
                let decision = answer.as_bool().ok_or_else(invalid_answer)?;
                if decision && self.prompt["can_accept"] != true {
                    return Err(invalid_answer());
                }
                Ok(json!({"decision":if decision {"accept"} else {"decline"}}))
            }
            DialogKind::UserInput => {
                let answers = answer.as_object().ok_or_else(invalid_answer)?;
                let questions = self.prompt.as_array().ok_or_else(invalid_answer)?;
                if answers.len() != questions.len() {
                    return Err(invalid_answer());
                }
                let mut mapped = serde_json::Map::new();
                for q in questions {
                    let id = identity(&q["id"])?;
                    let choice = answers
                        .get(id)
                        .and_then(Value::as_str)
                        .filter(|s| !s.trim().is_empty() && s.len() <= 4096)
                        .ok_or_else(invalid_answer)?;
                    if let Some(options) = q["options"].as_array() {
                        if q["isOther"] != true && !options.iter().any(|o| o["label"] == choice) {
                            return Err(invalid_answer());
                        }
                    }
                    mapped.insert(id.into(), json!({"answers":[choice]}));
                }
                Ok(json!({"answers":mapped}))
            }
        }
    }
}

fn invalid_answer() -> CliError {
    CliError::user(
        "invalid_dialog_answer",
        "reply does not match the Codex question or approval",
    )
}

pub(super) fn validate_reply(detail: &[u8], body: &[u8]) -> Result<(), CliError> {
    DialogDetail::decode(detail)?.result(body)?;
    Ok(())
}

pub(super) fn dialog_view(bytes: &[u8]) -> Result<Value, CliError> {
    let detail = DialogDetail::decode(bytes)?;
    Ok(json!({"kind":detail.kind,"prompt":detail.prompt}))
}

#[derive(Debug, Clone, Copy, PartialEq)]
struct Limits {
    // Only keep the unscoped account notice in memory, never publish it as
    // task usage or infer an exhausted turn from capacity measurements.
    primary: Option<f64>,
    secondary: Option<f64>,
}

impl Limits {
    fn parse(p: &Value) -> Result<Self, CliError> {
        let window = |p: &Value| {
            if p.is_null() {
                Ok(None)
            } else {
                p["usedPercent"]
                    .as_f64()
                    .filter(|n| *n >= 0.0)
                    .map(Some)
                    .ok_or_else(|| error("malformed Codex account limit"))
            }
        };
        if !p.is_object() {
            return Err(error("malformed Codex account limits"));
        }
        Ok(Self {
            primary: window(&p["primary"])?,
            secondary: window(&p["secondary"])?,
        })
    }
}

pub(super) enum Incoming {
    None,
    Bound(AttemptSession),
    Ack { id: Uuid, accepted: bool },
    Dialog { dialog: Dialog, detail: Vec<u8> },
    Resolved(Uuid),
    Entry(Entry),
}

#[derive(PartialEq, Eq)]
enum Pending {
    Initialize,
    Bind,
    Start,
    Steer(String),
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum TurnStatus {
    Running,
    Completed,
    Failed,
    Interrupted,
}

impl TurnStatus {
    fn parse(value: &Value) -> Result<Self, CliError> {
        match text(value)? {
            "inProgress" => Ok(Self::Running),
            "completed" => Ok(Self::Completed),
            "failed" => Ok(Self::Failed),
            "interrupted" => Ok(Self::Interrupted),
            _ => Err(error("unknown Codex turn status")),
        }
    }
}

struct Turn {
    id: String,
    status: TurnStatus,
    tools: BTreeMap<String, &'static str>,
    file_changes: BTreeMap<String, Value>,
    retrying: bool,
    // A non-retryable error is published immediately; the final completion
    // determines whether an interruption or recovery supersedes it.
    failure: Option<FixtureActivity>,
}

pub(super) struct Adapter {
    checkout: String,
    home: PathBuf,
    resume: Option<Uuid>,
    thread: Option<Uuid>,
    pending: Option<(Uuid, Pending)>,
    interrupt: Option<Uuid>,
    turn: Option<Turn>,
    observed_turns: BTreeSet<String>,
    // Set on start dispatch so all events before its response bind the same
    // new native turn; cannot adopt a second turn on the same pending call.
    start_observed: bool,
    dialogs: BTreeMap<RequestId, (Uuid, String)>,
    used_dialogs: BTreeSet<RequestId>,
    published_error: Option<FixtureActivity>,
    usage: Option<u64>,
    published_usage: Option<u64>,
    account_limits: Option<Limits>,
}

impl Adapter {
    pub(super) fn start(
        checkout: &str,
        home: &Path,
        resume: Option<&AttemptSession>,
        writer: &mut duplex::Writer,
    ) -> Result<Self, CliError> {
        let resume = resume
            .map(|session| {
                if session.session_id != session.resume_handle {
                    return Err(error(
                        "Codex resume requires an opaque thread ID, not a path",
                    ));
                }
                thread_id(&json!(session.resume_handle))
            })
            .transpose()?;
        let id = Uuid::new_v4();
        writer.install(
            id,
            id,
            rpc(
                id,
                "initialize",
                json!({
                    "clientInfo":{"name":"taskfleet","version":env!("CARGO_PKG_VERSION")},
                    "capabilities":{"experimentalApi":true}
                }),
            )?,
            Instant::now(),
        );
        Ok(Self {
            checkout: checkout.into(),
            home: home.into(),
            resume,
            thread: None,
            pending: Some((id, Pending::Initialize)),
            interrupt: None,
            turn: None,
            observed_turns: BTreeSet::new(),
            start_observed: false,
            dialogs: BTreeMap::new(),
            used_dialogs: BTreeSet::new(),
            published_error: None,
            usage: None,
            published_usage: None,
            account_limits: None,
        })
    }

    fn settled(&self) -> bool {
        self.turn
            .as_ref()
            .is_none_or(|t| t.status != TurnStatus::Running && !t.retrying && t.tools.is_empty())
            && self.dialogs.is_empty()
    }

    pub(super) fn can_encode(&self, target: Target) -> bool {
        self.thread.is_some()
            && (matches!(target, Target::Reply { .. })
                || (self.pending.is_none()
                    && (self.settled() || (target == Target::Message && self.running().is_some()))))
    }

    fn running(&self) -> Option<&str> {
        self.turn
            .as_ref()
            .filter(|t| t.status == TurnStatus::Running)
            .map(|t| t.id.as_str())
    }

    pub(super) fn encode(
        &mut self,
        id: Uuid,
        target: Target,
        dialog: Option<(Uuid, Answer, Vec<u8>)>,
        body: &[u8],
    ) -> Result<Vec<u8>, CliError> {
        if !self.can_encode(target) {
            return Err(error("Codex input target is not safe to dispatch"));
        }
        if matches!(target, Target::Reply { .. }) {
            let (native, _, bytes) = dialog.ok_or_else(|| error("missing Codex dialog"))?;
            let detail = DialogDetail::decode(&bytes)?;
            let (expected, turn) = self
                .dialogs
                .get(&detail.rpc_id)
                .ok_or_else(|| error("Codex dialog no longer open"))?;
            if *expected != native || self.running() != Some(turn) {
                return Err(error("Codex reply targets a stale dialog or turn"));
            }
            return frame(&json!({"id":detail.rpc_id,"result":detail.result(body)?}));
        }
        let text = std::str::from_utf8(body).map_err(|_| error("invalid private Codex input"))?;
        let mut params = json!({"threadId":self.thread,"input":[{"type":"text",
            "text":format!("Taskfleet input (literal text follows):\n\n{text}"),"text_elements":[]}]});
        let (method, pending) = if let Some(turn) = self.running() {
            params["expectedTurnId"] = json!(turn);
            ("turn/steer", Pending::Steer(turn.into()))
        } else {
            self.start_observed = false;
            ("turn/start", Pending::Start)
        };
        let bytes = rpc(id, method, params)?;
        self.pending = Some((id, pending));
        Ok(bytes)
    }

    pub(super) fn interrupt(&mut self, id: Uuid) -> Result<Option<Vec<u8>>, CliError> {
        let Some(turn) = self.running().filter(|_| self.interrupt.is_none()) else {
            return Ok(None);
        };
        let bytes = rpc(
            id,
            "turn/interrupt",
            json!({"threadId":self.thread,"turnId":turn}),
        )?;
        // An interrupt may cross an in-flight turn/start or steer. Its ack
        // must never steal the prompt receipt or stand in for turn/completed.
        self.interrupt = Some(id);
        Ok(Some(bytes))
    }

    fn response(
        &mut self,
        record: &Value,
        writer: &mut duplex::Writer,
    ) -> Result<Incoming, CliError> {
        let id = Uuid::parse_str(text(&record["id"])?)
            .map_err(|_| error("invalid Codex client RPC identity"))?;
        let accepted =
            record.get("result").is_some_and(Value::is_object) && record.get("error").is_none();
        let rejected = record.get("result").is_none() && record["error"]["code"].is_i64();
        if record["id"] != json!(id) || !(accepted || rejected) {
            return Err(error("malformed Codex response"));
        }
        if self.interrupt == Some(id) {
            if writer.ack(id, Instant::now()) != Some(id) {
                return Err(error("uncorrelated Codex interrupt response"));
            }
            self.interrupt = None;
            return Ok(Incoming::None);
        }
        let (expected, command) = self
            .pending
            .take()
            .ok_or_else(|| error("unsolicited Codex response"))?;
        if id != expected {
            return Err(error("uncorrelated Codex response"));
        }
        let result = &record["result"];
        if matches!(command, Pending::Initialize | Pending::Bind)
            && (writer.ack(id, Instant::now()) != Some(id) || !accepted)
        {
            return Err(error("Codex refused or did not acknowledge startup"));
        }
        match command {
            Pending::Initialize => self.initialized(result, writer),
            Pending::Bind => self.bind(result),
            Pending::Start => {
                if accepted {
                    let turn = identity(&result["turn"]["id"])?;
                    let status = TurnStatus::parse(&result["turn"]["status"])?;
                    self.started(turn)?;
                    if status != TurnStatus::Running
                        && self
                            .turn
                            .as_ref()
                            .is_some_and(|t| t.status == TurnStatus::Running)
                    {
                        finish_turn(
                            self.turn.as_mut().unwrap(),
                            status,
                            &result["turn"]["error"],
                        )?;
                    }
                } else if self.start_observed {
                    return Err(error("Codex refused a turn it already started"));
                }
                Ok(Incoming::Ack { id, accepted })
            }
            Pending::Steer(turn) => {
                if accepted && result["turnId"] != turn {
                    return Err(error("Codex steer acknowledged a different turn"));
                }
                Ok(Incoming::Ack { id, accepted })
            }
        }
    }

    fn initialized(
        &mut self,
        result: &Value,
        writer: &mut duplex::Writer,
    ) -> Result<Incoming, CliError> {
        let agent = text(&result["userAgent"])?;
        if agent.split_ascii_whitespace().next() != Some("taskfleet/0.156.1")
            || result["codexHome"].as_str().map(Path::new) != Some(self.home.as_path())
            || result["platformOs"] != "linux"
        {
            return Err(error("Codex startup version, platform or home mismatch"));
        }
        let mut params = json!({"cwd":self.checkout,"model":MODEL,"modelProvider":PROVIDER,
            "sandbox":"read-only","approvalPolicy":APPROVAL,"approvalsReviewer":"user",
            "runtimeWorkspaceRoots":[self.checkout]});
        let method = if let Some(thread) = self.resume {
            params["threadId"] = json!(thread);
            // Deliberately omit path/history: both can override the native ID.
            params["excludeTurns"] = json!(true);
            "thread/resume"
        } else {
            "thread/start"
        };
        let id = Uuid::new_v4();
        let mut bytes = frame(&json!({"method":"initialized"}))?;
        bytes.extend(rpc(id, method, params)?);
        writer.install(id, id, bytes, Instant::now());
        self.pending = Some((id, Pending::Bind));
        Ok(Incoming::None)
    }

    fn bind(&mut self, result: &Value) -> Result<Incoming, CliError> {
        let thread = &result["thread"];
        let id = thread_id(&thread["id"])?;
        if self.resume.is_some_and(|r| r != id)
            || thread["sessionId"] != json!(id)
            || thread["cwd"] != self.checkout
            || thread["canAcceptDirectInput"] != true
            || thread["status"]["type"] != "idle"
            || thread["parentThreadId"] != Value::Null
            || thread["forkedFromId"] != Value::Null
            || result["runtimeWorkspaceRoots"] != json!([self.checkout])
            || !self.policy_matches(result, "sandbox")
        {
            return Err(error(
                "Codex thread identity, idle state, model or policy mismatch",
            ));
        }
        self.thread = Some(id);
        Ok(Incoming::Bound(AttemptSession {
            session_id: id.to_string(),
            resume_handle: id.to_string(),
        }))
    }

    fn policy_matches(&self, result: &Value, sandbox_field: &str) -> bool {
        result["cwd"] == self.checkout
            && result["approvalPolicy"] == APPROVAL
            && result["approvalsReviewer"] == "user"
            && result[sandbox_field] == json!({"type":"readOnly","networkAccess":false})
            && result["model"] == MODEL
            && result["modelProvider"] == PROVIDER
    }

    fn started(&mut self, id: &str) -> Result<(), CliError> {
        if self.start_observed {
            if self.turn.as_ref().is_some_and(|t| t.id == id) {
                return Ok(());
            }
            return Err(error("Codex start refers to a different turn"));
        }
        if !self.settled()
            || self.observed_turns.len() >= 4096
            || !self.observed_turns.insert(id.into())
        {
            return Err(error("Codex opened overlapping or repeated turns"));
        }
        self.start_observed = true;
        self.turn = Some(Turn {
            id: id.into(),
            status: TurnStatus::Running,
            tools: BTreeMap::new(),
            file_changes: BTreeMap::new(),
            retrying: false,
            failure: None,
        });
        Ok(())
    }

    pub(super) fn receive(
        &mut self,
        record: &Value,
        writer: &mut duplex::Writer,
        began: bool,
    ) -> Result<Incoming, CliError> {
        let Some(method) = record.get("method") else {
            return self.response(record, writer);
        };
        let method = text(method)?;
        let p = &record["params"];
        if record.get("id").is_some() {
            if !began
                || thread_id(&p["threadId"])?
                    != self
                        .thread
                        .ok_or_else(|| error("Codex request before thread binding"))?
                || self.running() != Some(identity(&p["turnId"])?)
            {
                return Err(error(
                    "Codex request targets an unauthorized thread or turn",
                ));
            }
            // Unknown requests get no authority; the owner closes the pipe.
            return self.dialog(method, RequestId::parse(&record["id"])?, p);
        }
        if method == "account/rateLimits/updated" {
            self.account_limits = Some(Limits::parse(&p["rateLimits"])?);
            return Ok(Incoming::None);
        }
        let relevant = matches!(
            method,
            "turn/started"
                | "turn/completed"
                | "item/started"
                | "item/completed"
                | "thread/tokenUsage/updated"
                | "thread/settings/updated"
                | "error"
                | "serverRequest/resolved"
        );
        if !relevant {
            return Ok(Incoming::None);
        }
        if Some(thread_id(&p["threadId"])?) != self.thread {
            return Ok(Incoming::None); // Never attach foreign/subagent rows to this thread.
        }
        if method == "thread/settings/updated" {
            if !self.policy_matches(&p["threadSettings"], "sandboxPolicy") {
                return Err(error("Codex thread policy changed after binding"));
            }
            return Ok(Incoming::None);
        }
        if !began {
            return Err(error("Codex emitted work before input authorization"));
        }
        if method == "serverRequest/resolved" {
            let id = RequestId::parse(&p["requestId"])?;
            return Ok(self
                .dialogs
                .remove(&id)
                .map_or(Incoming::None, |(native, _)| Incoming::Resolved(native)));
        }
        let turn_id = if matches!(method, "turn/started" | "turn/completed") {
            identity(&p["turn"]["id"])?
        } else {
            identity(&p["turnId"])?
        };
        if method == "turn/started" {
            // Old duplicates can trail a newer turn/start dispatch. They
            // must not become the target of an approval or a steer.
            if self.observed_turns.contains(turn_id) {
                return Ok(Incoming::None);
            }
            if matches!(self.pending, Some((_, Pending::Start))) {
                if TurnStatus::parse(&p["turn"]["status"])? != TurnStatus::Running {
                    return Err(error("invalid Codex turn/started status"));
                }
                self.started(turn_id)?;
            }
            return Ok(Incoming::None);
        }
        let Some(turn) = self.turn.as_mut().filter(|t| t.id == turn_id) else {
            return Ok(Incoming::None);
        };
        match method {
            "turn/completed" => {
                let status = TurnStatus::parse(&p["turn"]["status"])?;
                finish_turn(turn, status, &p["turn"]["error"])?;
            }
            "error" if turn.status == TurnStatus::Running => {
                turn.retrying = p["willRetry"]
                    .as_bool()
                    .ok_or_else(|| error("invalid Codex retry bit"))?;
                turn.failure = (!turn.retrying).then(|| classify(&p["error"]));
            }
            "thread/tokenUsage/updated" => {
                self.usage = Some(
                    p["tokenUsage"]["total"]["totalTokens"]
                        .as_u64()
                        .ok_or_else(|| error("invalid Codex cumulative usage"))?,
                );
            }
            "item/started" | "item/completed" => return Self::item(turn, method, p),
            _ => (),
        }
        Ok(Incoming::None)
    }

    fn item(turn: &mut Turn, method: &str, p: &Value) -> Result<Incoming, CliError> {
        let item = &p["item"];
        let kind = text(&item["type"])?;
        let id = identity(&item["id"])?;
        let tool = match kind {
            "commandExecution" => Some("Command execution"),
            "fileChange" => Some("File change"),
            "mcpToolCall" => Some("MCP tool call"),
            "dynamicToolCall" => Some("Dynamic tool call"),
            "collabAgentToolCall" => Some("Agent tool call"),
            "webSearch" => Some("Web search"),
            "imageGeneration" => Some("Image generation"),
            _ => None,
        };
        if method == "item/started" {
            if let Some(tool) = tool {
                if turn
                    .tools
                    .insert(id.into(), tool)
                    .is_some_and(|before| tool != before)
                    || turn.tools.len() > MAX_TOOLS
                {
                    return Err(error("Codex open tool count or identity mismatch"));
                }
                if kind == "fileChange" {
                    if let Some(changes) = patch_summary(&item["changes"]) {
                        turn.file_changes.insert(id.into(), changes);
                    }
                }
            }
            return Ok(Incoming::None);
        }
        if turn
            .tools
            .remove(id)
            .is_some_and(|before| Some(before) != tool)
        {
            return Err(error("Codex tool completed with a different item type"));
        }
        turn.file_changes.remove(id);
        Ok(
            Entry::from_item(&turn.id, id, item, p["completedAtMs"].as_i64(), tool)
                .map_or(Incoming::None, Incoming::Entry),
        )
    }

    fn dialog(&mut self, method: &str, rpc_id: RequestId, p: &Value) -> Result<Incoming, CliError> {
        let kind = match method {
            "item/commandExecution/requestApproval"
                if p["kind"].is_null() || p["kind"] == "command" =>
            {
                DialogKind::CommandApproval
            }
            "item/fileChange/requestApproval" if p["grantRoot"].is_null() => {
                DialogKind::FileApproval
            }
            "item/tool/requestUserInput" => DialogKind::UserInput,
            _ => {
                return Err(error(
                    "unsupported Codex server request; no authority granted",
                ))
            }
        };
        if self.used_dialogs.len() >= 4096 || !self.used_dialogs.insert(rpc_id.clone()) {
            return Err(error("repeated or overflowing Codex request identity"));
        }
        let timeout = match &p["autoResolutionMs"] {
            Value::Null => 300_000,
            value => value
                .as_u64()
                .filter(|n| *n > 0)
                .ok_or_else(|| error("invalid Codex dialog deadline"))?
                .min(300_000),
        };
        let prompt = match kind {
            DialogKind::UserInput => questions(&p["questions"])?,
            DialogKind::CommandApproval => {
                if p.get("networkApprovalContext")
                    .is_some_and(|v| !v.is_null())
                    || p.get("additionalPermissions").is_some_and(|v| !v.is_null())
                {
                    return Err(error("unsupported Codex elevated command approval"));
                }
                let decisions = &p["availableDecisions"];
                let can_accept = if decisions.is_null() {
                    true
                } else {
                    let offered = decisions
                        .as_array()
                        .ok_or_else(|| error("invalid Codex approval decisions"))?;
                    if !offered.iter().any(|d| d == "decline") {
                        return Err(error("Codex did not offer a one-shot denial"));
                    }
                    offered.iter().any(|d| d == "accept")
                };
                json!({"command":text(&p["command"])?,"cwd":text(&p["cwd"])?,"reason":p["reason"].as_str(),"can_accept":can_accept})
            }
            DialogKind::FileApproval => {
                // The pinned request supplies an item ID but no patch. A
                // parent cannot approve a blind write based on model prose.
                let item = identity(&p["itemId"])?;
                let changes = self.turn.as_ref().and_then(|t| t.file_changes.get(item));
                json!({"reason":p["reason"].as_str(),"changes":changes,"can_accept":changes.is_some()})
            }
        };
        let deadline = jiff::Timestamp::now()
            .checked_add(Duration::from_millis(timeout))
            .map_err(error)?;
        let native = Uuid::new_v4();
        let turn = identity(&p["turnId"])?;
        self.dialogs.insert(rpc_id.clone(), (native, turn.into()));
        let detail = serde_json::to_vec(&DialogDetail {
            kind,
            rpc_id,
            prompt,
        })
        .map_err(error)?;
        let answer = if matches!(kind, DialogKind::UserInput) {
            Answer::Questions
        } else {
            Answer::Confirm
        };
        Ok(Incoming::Dialog {
            dialog: Dialog {
                id: Uuid::new_v4(),
                native,
                answer,
                deadline,
            },
            detail,
        })
    }

    pub(super) fn error_change(&mut self) -> Option<FixtureActivity> {
        let next = self.turn.as_ref().and_then(|t| t.failure);
        if self.published_error == next {
            return None;
        }
        self.published_error = next;
        Some(next.unwrap_or(FixtureActivity::CodexErrorCleared))
    }

    pub(super) fn usage_change(&mut self) -> Option<FixtureActivity> {
        let total_tokens = self.usage?;
        if self.published_usage == self.usage {
            return None;
        }
        self.published_usage = self.usage;
        Some(FixtureActivity::CodexThreadUsage { total_tokens })
    }

    pub(super) fn drained(&self) -> bool {
        self.pending.is_none() && self.interrupt.is_none() && self.settled()
    }
}

fn thread_id(value: &Value) -> Result<Uuid, CliError> {
    let s = text(value)?;
    Uuid::parse_str(s)
        .ok()
        .filter(|id| !id.is_nil() && id.to_string() == s)
        .ok_or_else(|| error("invalid Codex thread identity"))
}

fn finish_turn(turn: &mut Turn, status: TurnStatus, error_value: &Value) -> Result<(), CliError> {
    if status == TurnStatus::Running
        || (turn.status != TurnStatus::Running && turn.status != status)
    {
        return Err(error("invalid or conflicting Codex turn completion"));
    }
    turn.status = status;
    turn.retrying = false;
    turn.failure = if status == TurnStatus::Failed {
        Some(if error_value.is_null() {
            turn.failure.unwrap_or(FixtureActivity::CodexModelError)
        } else {
            classify(error_value)
        })
    } else {
        None
    };
    Ok(())
}

fn classify(value: &Value) -> FixtureActivity {
    let info = &value["codexErrorInfo"];
    if matches!(
        info.as_str(),
        Some("rateLimitExceeded" | "usageLimitExceeded" | "sessionBudgetExceeded")
    ) || info
        .as_object()
        .is_some_and(|i| i.values().any(|detail| detail["httpStatusCode"] == 429))
    {
        FixtureActivity::CodexRateLimit
    } else {
        FixtureActivity::CodexModelError
    }
}

fn patch_summary(value: &Value) -> Option<Value> {
    let changes = value.as_array().filter(|v| (1..=16).contains(&v.len()))?;
    let mut result = Vec::new();
    for change in changes {
        let path = identity(&change["path"]).ok()?;
        let kind @ ("add" | "delete" | "update") = change["kind"]["type"].as_str()? else {
            return None;
        };
        let move_path = &change["kind"]["move_path"];
        if !move_path.is_null() {
            identity(move_path).ok()?;
        }
        result.push(json!({"path":path,"kind":kind,"move_path":move_path}));
    }
    let summary = json!(result);
    (summary.to_string().len() <= 2048).then_some(summary)
}

fn questions(value: &Value) -> Result<Value, CliError> {
    let questions = value
        .as_array()
        .filter(|q| (1..=16).contains(&q.len()))
        .ok_or_else(invalid_answer)?;
    let mut ids = BTreeSet::new();
    let mut view = Vec::new();
    for q in questions {
        let id = identity(&q["id"])?;
        if !ids.insert(id) {
            return Err(invalid_answer());
        }
        let options = if q["options"].is_null() {
            Value::Null
        } else {
            let options = q["options"]
                .as_array()
                .filter(|o| (1..=32).contains(&o.len()))
                .ok_or_else(invalid_answer)?;
            let mut labels = BTreeSet::new();
            let mut view = Vec::new();
            for o in options {
                let label = text(&o["label"])?;
                if label.trim().is_empty() || !labels.insert(label) {
                    return Err(invalid_answer());
                }
                view.push(json!({"label":label,"description":text(&o["description"])?}));
            }
            json!(view)
        };
        view.push(
            json!({"id":id,"header":text(&q["header"])?,"question":text(&q["question"])?,
            "isOther":q["isOther"].as_bool().ok_or_else(invalid_answer)?,
            "isSecret":q["isSecret"].as_bool().ok_or_else(invalid_answer)?,"options":options}),
        );
    }
    Ok(json!(view))
}
