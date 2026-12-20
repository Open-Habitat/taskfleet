//! Read-time detection of a live Pi worker whose last model turn ended in an
//! error and that has not started another (`turn_error`).
//!
//! When a provider refuses a request, is overloaded past Pi's own retries,
//! drops the connection, or reports a subscription rate limit, Pi records the
//! assistant message with `stopReason: "error"` and an `errorMessage`, prints
//! the error, and waits at its prompt for input. The worker process and its
//! supervisor stay alive and nothing is appended to the run's event log, so
//! without this hint the run reads as a healthy `pending` worker until the
//! two-hour [`crate::run::no_progress`] interval, or longer when a parent
//! re-waits. This module surfaces that shape after a short grace so the
//! parent can resume the worker (`run message`) or retry it elsewhere at once.
//!
//! Like [`crate::run::no_progress`] it is a **computed** read-time hint, never
//! a persisted status: no event is appended and no projection is written, so
//! state-integrity invariants 1–3 are not in play and replay is unchanged. It
//! never kills or messages the worker and never changes the run's status,
//! outcome, retry, merge, or teardown. It only informs.
//!
//! ## The signal
//!
//! The evidence is the native Pi transcript Taskfleet itself wrote for the
//! current attempt (`Node::evidence`), the same file `no_progress` reads. The
//! hint holds when the transcript's last conversational message (role
//! `user` or `assistant`; tool results and bookkeeping entries such as
//! `context_edit` are skipped) is an assistant message whose `stopReason` is
//! `"error"`, and the file has not been written for the grace
//! ([`GRACE_SECS`]). A later user message is a new turn and clears it; Pi's
//! automatic retries write new records, which restart the grace, and a
//! successful retry ends with an ordinary stop reason. A tool call that
//! failed inside a continuing turn is a `toolResult` with `isError: true`
//! followed by further assistant messages, so it never matches. A turn the
//! user interrupted ends with `stopReason: "aborted"`, not `"error"`.
//!
//! Only the transcript's tail ([`TAIL_LIMIT`]) is read; a tail that holds no
//! complete conversational message reads as "no signal". So does every
//! unreadable or unexpected file state, and a worker without Taskfleet-written
//! Pi evidence (Claude, a caller-owned Pi, an interactive run): an absent
//! signal is not evidence of a healthy worker. Claude Code's transcript
//! location is not recorded by Taskfleet, for the reason given in
//! [`crate::run::no_progress`].
//!
//! ## Rate limits
//!
//! A provider rate limit leaves the same record, with an `errorMessage` such
//! as `Claude quota exceeded — rate limit (seven_day) — resets 7:00:00 AM:
//! You've hit your weekly limit · resets Dec 1, 7am (Europe/Helsinki)`. The
//! terminal warning Pi prints ("... rate limit reached ... — resets at
//! `<time>`") reaches only the pane log, which is a terminal byte stream and not
//! a reliable source, so it is not read. The message text is classified
//! ([`TurnErrorKind::RateLimit`]) and the text after its last `resets` is kept
//! verbatim as `resets_hint`. That text is provider prose in an unknown time
//! zone and format, so Taskfleet never parses it into a timestamp.
//!
//! ## Waking `run wait`
//!
//! Exactly as [`crate::run::no_progress::wakes_wait`]: a default `run wait`
//! settles on this hint once the grace has elapsed since the later of the
//! last transcript write and the wait's own start, so a re-wait is woken
//! again only after another full grace and cannot spin. `--terminal` ignores
//! it like every other attention signal.

use std::io::{Read, Seek, SeekFrom};
use std::path::Path;

use jiff::{SignedDuration, Timestamp};
use serde::Serialize;
use serde_json::Value;

use taskfleet_core::{AgentOwner, EvidenceStatus, Lifecycle, Manifest, Node, RunPaths, Status};

/// Default time a transcript ending in an errored turn must stay unchanged
/// before the run reads as stopped on it. Pi's own retries for transient
/// provider errors finish within about a minute, so five minutes clears them
/// while still surfacing a stopped worker long before a parent's check-in.
pub const GRACE_SECS: i64 = 5 * 60;
/// Operational override for [`GRACE_SECS`]. Whole seconds; invalid or
/// negative values fall back to the default.
pub const GRACE_ENV: &str = "TASKFLEET_TURN_ERROR_GRACE_SECS";
/// Stable machine reason for a model or provider error (`error` in
/// `run wait`, `reason` in the detail view).
pub const REASON: &str = "worker's last model turn ended in an error and no new turn has started; it is waiting for input";
/// Stable machine reason for a provider rate limit.
pub const RATE_LIMIT_REASON: &str = "worker's last model turn hit a provider rate limit and no new turn has started; it is waiting for input";

/// Bytes read from the end of the transcript to find its last message.
const TAIL_LIMIT: u64 = 1024 * 1024;
/// Longest error message carried on the wire, in characters.
const MESSAGE_LIMIT: usize = 500;
/// Longest reset hint carried on the wire, in characters.
const RESETS_LIMIT: usize = 120;

const WEEKLY_EXHAUSTION_GRACE_SECS: i64 = 15;

fn grace(override_secs: Option<&str>, message: &str, has_reset_hint: bool) -> SignedDuration {
    let secs = override_secs
        .and_then(|v| v.trim().parse::<i64>().ok())
        .filter(|v| *v >= 0)
        .unwrap_or_else(|| {
            let lower = message.trim().to_ascii_lowercase();
            // Recognize explicit subscription exhaustion, not a 429 or a
            // weekly/reset label that Pi could still be retrying.
            if has_reset_hint
                && lower.starts_with("claude quota exceeded")
                && lower.contains("rate limit (seven_day)")
            {
                WEEKLY_EXHAUSTION_GRACE_SECS
            } else {
                GRACE_SECS
            }
        });
    SignedDuration::from_secs(secs)
}

/// What kind of error ended the turn.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum TurnErrorKind {
    /// A provider refusal, overload, transport failure, or any other error.
    ModelError,
    /// The provider reported a rate limit or exhausted quota.
    RateLimit,
}

impl TurnErrorKind {
    /// The wire name (`model_error` or `rate_limit`).
    #[must_use]
    pub const fn wire(self) -> &'static str {
        match self {
            Self::ModelError => "model_error",
            Self::RateLimit => "rate_limit",
        }
    }
}

/// The errored last turn read from the transcript.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LastTurnError {
    pub kind: TurnErrorKind,
    /// The assistant message's `errorMessage`, bounded.
    pub error_message: String,
    /// Provider text after the message's last `resets`, when present.
    pub resets_hint: Option<String>,
    /// The errored record's own timestamp, when it carries a valid one.
    pub errored_at: Option<Timestamp>,
    /// When the transcript was last written.
    pub last_write: Timestamp,
    // Native final evidence needs no transcript quiet period.
    grace: Option<SignedDuration>,
}

impl LastTurnError {
    /// A wait re-arms from its own start if the transcript is already quiet.
    pub fn wakes_wait(&self, wait_started_at: Timestamp, now: Timestamp) -> bool {
        self.grace
            .is_none_or(|grace| now.duration_since(self.last_write.max(wait_started_at)) > grace)
    }
}

/// The current attempt's errored last turn, or `None` when there is no
/// Taskfleet-written evidence for the current attempt, the file cannot be
/// read as expected, or its last conversational message is not an errored
/// assistant turn.
#[must_use]
pub fn last_turn_error(paths: &RunPaths, node: &Node) -> Option<LastTurnError> {
    let evidence = node.evidence.as_ref()?;
    if evidence.attempt != node.retry_attempts || evidence.status != EvidenceStatus::Pending {
        return None;
    }
    let path =
        crate::supervise::evidence::checked_live_path(paths, &evidence.live_session_path).ok()?;
    read_transcript(&path)
}

fn read_transcript(path: &Path) -> Option<LastTurnError> {
    let mut options = std::fs::OpenOptions::new();
    options.read(true);
    #[cfg(unix)]
    taskfleet_core::nofollow(&mut options);
    let mut file = options.open(path).ok()?;
    let metadata = file.metadata().ok()?;
    if !metadata.is_file() {
        return None;
    }
    let last_write = Timestamp::try_from(metadata.modified().ok()?).ok()?;
    let start = metadata.len().saturating_sub(TAIL_LIMIT);
    file.seek(SeekFrom::Start(start)).ok()?;
    let mut bytes = Vec::new();
    file.take(TAIL_LIMIT).read_to_end(&mut bytes).ok()?;
    let tail = if start > 0 {
        // The first line is probably cut; it cannot be parsed and is dropped.
        let newline = bytes.iter().position(|b| *b == b'\n')?;
        &bytes[newline + 1..]
    } else {
        &bytes[..]
    };
    let record = last_conversational_message(tail)?;
    let message = record.get("message")?;
    if message.get("role").and_then(Value::as_str) != Some("assistant")
        || message.get("stopReason").and_then(Value::as_str) != Some("error")
    {
        return None;
    }
    let raw = message
        .get("errorMessage")
        .and_then(Value::as_str)
        .filter(|s| !s.trim().is_empty())
        .unwrap_or("model turn ended in an error without a message");
    let errored_at = record
        .get("timestamp")
        .and_then(Value::as_str)
        .and_then(|s| s.parse::<Timestamp>().ok());
    let resets_hint = resets_hint(raw);
    Some(LastTurnError {
        kind: classify(raw),
        grace: Some(grace(
            std::env::var(GRACE_ENV).ok().as_deref(),
            raw,
            resets_hint.is_some(),
        )),
        error_message: bounded(raw.trim(), MESSAGE_LIMIT),
        resets_hint,
        errored_at,
        last_write,
    })
}

/// The last parseable `message` record whose role is `user` or `assistant`,
/// scanning from the end. Unparseable lines (a write in progress) and other
/// records are skipped.
fn last_conversational_message(tail: &[u8]) -> Option<Value> {
    tail.split(|b| *b == b'\n')
        .rev()
        .filter(|line| !line.iter().all(u8::is_ascii_whitespace))
        .filter_map(|line| serde_json::from_slice::<Value>(line).ok())
        .find(|record| {
            record.get("type").and_then(Value::as_str) == Some("message")
                && matches!(
                    record
                        .get("message")
                        .and_then(|m| m.get("role"))
                        .and_then(Value::as_str),
                    Some("user" | "assistant")
                )
        })
}

/// Whether the provider's error text reports a rate limit or exhausted quota.
#[must_use]
pub fn classify(message: &str) -> TurnErrorKind {
    let lower = message.to_lowercase();
    let rate_limited = [
        "rate limit",
        "rate_limit",
        "rate-limit",
        "ratelimit",
        "quota",
        "usage limit",
        "too many requests",
    ]
    .iter()
    .any(|needle| lower.contains(needle));
    if rate_limited {
        TurnErrorKind::RateLimit
    } else {
        TurnErrorKind::ModelError
    }
}

/// The text after the last `resets` in the message (a leading `at` dropped),
/// up to the end of the line and bounded. Verbatim provider prose.
#[must_use]
pub fn resets_hint(message: &str) -> Option<String> {
    // ASCII lowercasing keeps byte offsets aligned with the original.
    let lower = message.to_ascii_lowercase();
    let at = lower.rfind("resets")? + "resets".len();
    let rest = message[at..].lines().next().unwrap_or_default();
    let rest = rest.trim_start_matches([' ', ':']).trim();
    let rest = rest
        .strip_prefix("at ")
        .or_else(|| rest.strip_prefix("At "))
        .unwrap_or(rest)
        .trim();
    (!rest.is_empty()).then(|| bounded(rest, RESETS_LIMIT))
}

fn bounded(s: &str, limit: usize) -> String {
    match s.char_indices().nth(limit) {
        Some((cut, _)) => format!("{}…", &s[..cut]),
        None => s.to_string(),
    }
}

/// Detect an eligible errored turn after its transcript has been quiet for
/// strictly longer than its effective grace. Check eligibility before I/O.
#[must_use]
pub fn detect(
    paths: &RunPaths,
    manifest: &Manifest,
    node: &Node,
    other_attention: bool,
    now: Timestamp,
) -> Option<LastTurnError> {
    if !manifest.transport.is_terminal() {
        return (!other_attention
            && !manifest.status.is_terminal()
            && !node.status.is_terminal()
            && node.worker_exit.is_none()
            && node.awaiting_input.is_none()
            && node.open_ask.is_none())
        .then(|| structured_turn_error(paths, node, manifest.applied_seq))
        .flatten();
    }
    let eligible = manifest.lifecycle == Lifecycle::Autonomous
        && manifest.agent_owner == AgentOwner::Taskfleet
        && manifest.node_count == 1
        && !manifest.status.is_terminal()
        && matches!(node.status, Status::Pending | Status::Running)
        && node.started_at.is_some()
        && node.agent_pid.is_some()
        && node.worker_exit.is_none()
        && node.awaiting_input.is_none()
        && node.open_ask.is_none()
        && node
            .resident
            .as_deref()
            .and_then(taskfleet_core::ResidentState::open_round)
            .is_none()
        && !other_attention;
    if !eligible {
        return None;
    }
    let error = last_turn_error(paths, node)?;
    error.wakes_wait(error.last_write, now).then_some(error)
}

// Structured adapters tell final failure rather than waiting for a quiet
// transcript. Read only observed facts of the current epoch.
fn structured_turn_error(paths: &RunPaths, node: &Node, applied_seq: u64) -> Option<LastTurnError> {
    use taskfleet_core::structured::{
        delivery, AttemptChange, AttemptControl, AttemptControlFact, AttemptTransition,
        FixtureActivity, ATTEMPT_CONTROL, ATTEMPT_TRANSITION,
    };
    let attempt = node.structured_attempt.as_deref()?;
    if attempt.contained
        || !matches!(
            attempt.candidate.adapter_revision.as_str(),
            delivery::PI_RPC | delivery::CODEX_RPC
        )
    {
        return None;
    }
    for event in taskfleet_core::read_all_events(&paths.events())
        .ok()?
        .into_iter()
        .rev()
    {
        if event.seq > applied_seq || event.node_id.as_ref() != Some(&node.node_id) {
            continue;
        }
        if event.kind == ATTEMPT_CONTROL {
            let control: AttemptControl = serde_json::from_value(event.data).ok()?;
            if control.epoch == attempt.epoch
                && matches!(
                    control.fact,
                    AttemptControlFact::Cancelled | AttemptControlFact::TransportLost
                )
            {
                return None;
            }
            continue;
        }
        if event.kind != ATTEMPT_TRANSITION {
            continue;
        }
        let t: AttemptTransition = serde_json::from_value(event.data).ok()?;
        if t.epoch != attempt.epoch {
            continue;
        }
        if let AttemptChange::Observed {
            activity,
            observation,
        } = t.change
        {
            if observation.seq > attempt.owner_seq
                || attempt.claim.as_ref().map(|c| c.invocation_id)
                    != Some(observation.invocation_id)
            {
                continue;
            }
            let (kind, message) = match activity {
                FixtureActivity::PiRateLimit => (
                    TurnErrorKind::RateLimit,
                    "Pi reported a final quota or rate limit error",
                ),
                FixtureActivity::PiModelError => {
                    (TurnErrorKind::ModelError, "Pi reported a final model error")
                }
                FixtureActivity::CodexRateLimit => (
                    TurnErrorKind::RateLimit,
                    "Codex reported a final quota or rate limit error",
                ),
                FixtureActivity::CodexModelError => (
                    TurnErrorKind::ModelError,
                    "Codex reported a final model error",
                ),
                FixtureActivity::PiErrorCleared | FixtureActivity::CodexErrorCleared => {
                    return None
                }
                _ => continue,
            };
            return Some(LastTurnError {
                kind,
                error_message: message.into(),
                resets_hint: None,
                errored_at: Some(event.ts),
                last_write: event.ts,
                grace: None,
            });
        }
    }
    None
}

/// [`detect`] rendered as the read-surface view.
#[must_use]
pub fn view(
    paths: &RunPaths,
    manifest: &Manifest,
    node: &Node,
    other_attention: bool,
    now: Timestamp,
) -> Option<TurnErrorView> {
    detect(paths, manifest, node, other_attention, now)
        .map(|error| TurnErrorView::build(manifest, node, &error, now))
}

/// Context `run show`, `run list`, and `run wait` attach to a run whose live
/// worker stopped on an errored model turn (`turn_error_detail`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct TurnErrorView {
    /// Stable machine reason ([`REASON`] or [`RATE_LIMIT_REASON`]).
    pub reason: &'static str,
    /// `model_error` or `rate_limit`.
    pub kind: TurnErrorKind,
    /// The provider's error text from the transcript, bounded to 500
    /// characters.
    pub error_message: String,
    /// Verbatim provider text saying when a rate limit resets (for example
    /// `Dec 1, 7am (Europe/Helsinki)`); omitted when the message has none.
    /// Display text, never parsed.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub resets_hint: Option<String>,
    /// The errored transcript record's own timestamp; omitted when absent.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub errored_at: Option<Timestamp>,
    /// When the worker last wrote to its native transcript.
    pub last_write_at: Timestamp,
    /// Seconds since `last_write_at`, clamped at 0.
    pub idle_secs: i64,
    /// The effective grace in seconds.
    pub grace_secs: i64,
    /// Last-observed worker pid.
    pub worker_pid: Option<i32>,
    /// One-line remedy: resume with `run message`, or cancel and retry.
    pub resume_hint: String,
}

impl TurnErrorView {
    #[must_use]
    pub fn build(manifest: &Manifest, node: &Node, error: &LastTurnError, now: Timestamp) -> Self {
        Self {
            reason: match error.kind {
                TurnErrorKind::ModelError => REASON,
                TurnErrorKind::RateLimit => RATE_LIMIT_REASON,
            },
            kind: error.kind,
            error_message: error.error_message.clone(),
            resets_hint: error.resets_hint.clone(),
            errored_at: error.errored_at,
            last_write_at: error.last_write,
            idle_secs: now.duration_since(error.last_write).as_secs().max(0),
            grace_secs: error.grace.map_or(0, |grace| grace.as_secs()),
            worker_pid: node.agent_pid,
            resume_hint: if manifest.transport.is_terminal() {
                resume_hint(manifest.run_id.as_str(), error.kind)
            } else {
                let timing = if error.kind == TurnErrorKind::RateLimit {
                    "After the limit resets, use"
                } else {
                    "Use"
                };
                format!("{timing} `taskfleet run message {} --idempotency-key <new-key> --body-file <instruction-file>` and inspect the returned request with `run receipt`", manifest.run_id)
            },
        }
    }
}

/// The copyable remedy. A rate-limited worker is resumed with `run message`
/// once the limit resets; a worker stopped on another error is resumed the
/// same way or cancelled and retried on another profile. The run id is
/// single-quoted for safe pasting.
#[must_use]
pub fn resume_hint(run_id: &str, kind: TurnErrorKind) -> String {
    let q = format!("'{}'", run_id.replace('\'', "'\\''"));
    match kind {
        TurnErrorKind::RateLimit => format!(
            "worker is alive and waiting at its prompt; after the limit resets, resume it with \
             `taskfleet run message {q} 'The rate limit has reset; continue the task.'`, or \
             `run cancel {q}` (the committed branch is kept) and retry on another profile"
        ),
        TurnErrorKind::ModelError => format!(
            "worker is alive and waiting at its prompt; resume it with \
             `taskfleet run message {q} <text>` (for example asking it to continue), or \
             `run cancel {q}` (the committed branch is kept) and retry on another profile"
        ),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ts(s: &str) -> Timestamp {
        s.parse().unwrap()
    }

    fn write(dir: &Path, lines: &[&str]) -> std::path::PathBuf {
        let path = dir.join("t.jsonl");
        let mut body = lines.join("\n");
        body.push('\n');
        std::fs::write(&path, body).unwrap();
        path
    }

    const HEADER: &str = r#"{"type":"session","version":3,"id":"s","timestamp":"2026-12-02T07:33:30Z","cwd":"/home/alice/w"}"#;
    const USER: &str = r#"{"type":"message","id":"u1","parentId":"h","timestamp":"2026-12-02T07:33:31Z","message":{"role":"user","content":[{"type":"text","text":"task"}],"timestamp":1}}"#;
    const TOOL_USE: &str = r#"{"type":"message","id":"a1","parentId":"u1","timestamp":"2026-12-02T07:33:36Z","message":{"role":"assistant","content":[{"type":"toolCall","id":"c1","name":"bash","arguments":{"command":"ls"}}],"stopReason":"toolUse","timestamp":2}}"#;
    const TOOL_ERR: &str = r#"{"type":"message","id":"r1","parentId":"a1","timestamp":"2026-12-02T07:33:37Z","message":{"role":"toolResult","toolCallId":"c1","toolName":"bash","content":[{"type":"text","text":"exit 2"}],"isError":true,"timestamp":3}}"#;
    const ERRORED: &str = r#"{"type":"message","id":"a2","parentId":"r1","timestamp":"2026-12-02T07:33:42.004Z","message":{"role":"assistant","content":[],"stopReason":"error","errorMessage":"Codex error: This content was flagged for possible risk.","timestamp":4}}"#;
    const RATE: &str = r#"{"type":"message","id":"a3","parentId":"r1","timestamp":"2026-11-29T20:24:56.300Z","message":{"role":"assistant","content":[{"type":"text","text":"You've hit your weekly limit"}],"stopReason":"error","errorMessage":"Claude quota exceeded — rate limit (seven_day) — resets 7:00:00 AM: You've hit your weekly limit · resets Dec 1, 7am (Europe/Helsinki)","timestamp":5}}"#;
    const ABORTED: &str = r#"{"type":"message","id":"a4","parentId":"r1","timestamp":"2026-12-02T07:34:00Z","message":{"role":"assistant","content":[],"stopReason":"aborted","errorMessage":"Operation aborted","timestamp":6}}"#;
    const CONTEXT_EDIT: &str = r#"{"type":"context_edit","id":"e1","parentId":"a2","timestamp":"2026-12-02T07:33:42Z","targetId":"a2","replacement":null}"#;

    #[test]
    fn errored_last_turn_is_read_with_its_message() {
        let dir = crate::run::private_fixture::private_home();
        let path = write(dir.path(), &[HEADER, USER, TOOL_USE, TOOL_ERR, ERRORED]);
        let err = read_transcript(&path).expect("errored turn");
        assert_eq!(err.kind, TurnErrorKind::ModelError);
        assert_eq!(
            err.error_message,
            "Codex error: This content was flagged for possible risk."
        );
        assert_eq!(err.resets_hint, None);
        assert_eq!(err.errored_at, Some(ts("2026-12-02T07:33:42.004Z")));
    }

    #[test]
    fn bookkeeping_after_the_error_does_not_hide_it() {
        let dir = crate::run::private_fixture::private_home();
        let path = write(
            dir.path(),
            &[
                HEADER,
                USER,
                ERRORED,
                CONTEXT_EDIT,
                "{\"type\":\"message\",\"mes",
            ],
        );
        assert!(read_transcript(&path).is_some());
    }

    #[test]
    fn tool_errors_new_turns_and_aborts_have_no_signal() {
        let dir = crate::run::private_fixture::private_home();
        // A failed tool call inside a continuing turn.
        let path = write(dir.path(), &[HEADER, USER, TOOL_USE, TOOL_ERR]);
        assert_eq!(read_transcript(&path), None);
        let path = write(dir.path(), &[HEADER, USER, TOOL_USE, TOOL_ERR, TOOL_USE]);
        assert_eq!(read_transcript(&path), None);
        // A user message after the error is a new turn.
        let path = write(dir.path(), &[HEADER, USER, ERRORED, USER]);
        assert_eq!(read_transcript(&path), None);
        // A successful retry after the error.
        let path = write(dir.path(), &[HEADER, USER, ERRORED, CONTEXT_EDIT, TOOL_USE]);
        assert_eq!(read_transcript(&path), None);
        // An interrupted turn.
        let path = write(dir.path(), &[HEADER, USER, ABORTED]);
        assert_eq!(read_transcript(&path), None);
        // Header only, and missing.
        let path = write(dir.path(), &[HEADER]);
        assert_eq!(read_transcript(&path), None);
        assert_eq!(read_transcript(&dir.path().join("missing")), None);
    }

    #[test]
    fn a_long_transcript_is_read_from_its_tail() {
        let dir = crate::run::private_fixture::private_home();
        let filler = TOOL_USE.to_string();
        let mut lines = vec![HEADER, USER];
        let n = usize::try_from(TAIL_LIMIT).unwrap() / filler.len() + 10;
        lines.extend(std::iter::repeat_n(filler.as_str(), n));
        lines.push(ERRORED);
        let path = write(dir.path(), &lines);
        assert!(read_transcript(&path).is_some());
    }

    #[test]
    fn rate_limit_is_classified_with_its_reset_text() {
        let dir = crate::run::private_fixture::private_home();
        let path = write(dir.path(), &[HEADER, USER, TOOL_USE, TOOL_ERR, RATE]);
        let err = read_transcript(&path).expect("rate limit");
        assert_eq!(err.kind, TurnErrorKind::RateLimit);
        assert_eq!(
            err.resets_hint.as_deref(),
            Some("Dec 1, 7am (Europe/Helsinki)")
        );
        assert_eq!(
            resets_hint(
                "Claude subscription rate limit reached (seven_day) — resets at 2026-12-01 07:00"
            )
            .as_deref(),
            Some("2026-12-01 07:00")
        );
        assert_eq!(resets_hint("rate limit reached"), None);
        assert_eq!(
            classify("Codex error: Our servers are currently overloaded."),
            TurnErrorKind::ModelError
        );
        assert_eq!(classify("429 Too Many Requests"), TurnErrorKind::RateLimit);
        assert_eq!(classify("WebSocket closed 1012"), TurnErrorKind::ModelError);
    }

    #[test]
    fn long_messages_are_bounded_on_a_char_boundary() {
        let s = "ä".repeat(MESSAGE_LIMIT + 5);
        let b = bounded(&s, MESSAGE_LIMIT);
        assert_eq!(b.chars().count(), MESSAGE_LIMIT + 1);
        assert!(b.ends_with('…'));
        assert_eq!(bounded("short", MESSAGE_LIMIT), "short");
    }

    #[test]
    fn wait_wakes_once_from_the_later_anchor() {
        let last = ts("2026-11-01T12:00:00Z");
        let at = |s| last + SignedDuration::from_secs(s);
        let weekly = "Claude quota exceeded — rate limit (seven_day) — resets 08:00 UTC";
        let throttled = "Claude rate limit (seven_day) — resets 08:00 UTC";
        for (message, override_secs, seconds) in [
            (weekly, None, 15),
            (weekly, Some("invalid"), 15),
            (weekly, Some("300"), 300),
            (weekly, Some("0"), 0),
            (throttled, None, 300),
            ("HTTP 429: too many requests — resets 08:00 UTC", None, 300),
            ("Claude quota exceeded — rate limit (seven_day)", None, 300),
            (
                "Claude quota exceeded — rate limit (five_hour) — resets 08:00 UTC",
                None,
                300,
            ),
            ("WebSocket closed", None, 300),
        ] {
            let resets_hint = resets_hint(message);
            let error = LastTurnError {
                kind: classify(message),
                error_message: message.into(),
                grace: Some(grace(override_secs, message, resets_hint.is_some())),
                resets_hint,
                errored_at: None,
                last_write: last,
            };
            assert_eq!(error.grace.unwrap().as_secs(), seconds, "{message}");
            assert!(!error.wakes_wait(at(-5), at(seconds)));
            assert!(error.wakes_wait(at(-5), at(seconds + 1)));
            assert_eq!(error.wakes_wait(at(-5), at(270)), seconds < 270);
            assert!(!error.wakes_wait(at(400), at(400 + seconds)));
            assert!(error.wakes_wait(at(400), at(401 + seconds)));
        }
    }

    #[test]
    fn resume_hint_names_run_message_and_quotes_the_id() {
        let hint = resume_hint("01run", TurnErrorKind::RateLimit);
        assert!(hint.contains("taskfleet run message '01run'"), "{hint}");
        assert!(hint.contains("limit resets"), "{hint}");
        assert!(hint.contains("run cancel '01run'"), "{hint}");
        let hint = resume_hint("a'b", TurnErrorKind::ModelError);
        assert!(hint.contains("run message 'a'\\''b'"), "{hint}");
    }
}
