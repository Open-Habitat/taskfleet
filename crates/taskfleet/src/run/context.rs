//! Worker model-context size: bounded session reading, persisted observations,
//! threshold notices, and the `run show` / `run list` wire view.
//!
//! The supervisor observes the live native session on its existing tick and
//! records `worker.context` events, so read surfaces only inspect the node
//! projection and never walk session files per run. `run wait` reads that
//! persisted observation, finds unreported notices (configured token sizes and
//! one last notice at 85% of any known window), reports the highest and claims
//! all of them durably with `node.context_notice` so each is delivered once
//! per worker across waits, concurrent waiters and supervisor restarts.
//!
//! Session files can be very large (the observed maximum is 149 MB) and single
//! JSON lines can be tens of kilobytes. Reads seek to a bounded tail window and
//! never load the whole file. The current context is the last model call's
//! input, cache read, cache write and output together, not a sum over calls.

use std::collections::BTreeSet;
use std::io::{Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};

use jiff::{SignedDuration, Timestamp};
use serde::Serialize;
use serde_json::Value;

use taskfleet_core::schema::NodeContext;
use taskfleet_core::{EvidenceStatus, Node, NodeId, RunPaths};

/// Thresholds used when `[context].thresholds` is absent.
pub const DEFAULT_THRESHOLDS: [u64; 3] = [300_000, 500_000, 700_000];
/// Bounded tail window read from a native session file.
pub const TAIL_LIMIT: u64 = 1024 * 1024;
/// Upper bound on a session file's size that this reader will inspect.
const MAX_SESSION_BYTES: u64 = 512 * 1024 * 1024;
/// Growth is reported over at most this recent window.
const GROWTH_WINDOW_SECS: i64 = 15 * 60;

/// One parsed observation of the current context size from a native session.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ContextRead {
    /// Last model call's input + cache read + cache write + output.
    pub tokens: u64,
    /// Window recorded in the session when the harness supplies one.
    pub window: Option<u64>,
    /// Model identifier reported by the session.
    pub model: Option<String>,
    /// Valid assistant turns found in the bounded tail.
    pub turns: Option<u64>,
    /// Timestamp of the model call, or the read time when absent.
    pub observed_at: Timestamp,
    /// Explicit pre-compaction size when the session records one.
    pub compacted_from: Option<u64>,
}

/// Wire view of the worker's context size for `run show` and `run list`.
/// Unknown is explicit (`known: false`, null tokens), never zero.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct ContextSizeView {
    pub known: bool,
    pub tokens: Option<u64>,
    pub window: Option<u64>,
    pub model: Option<String>,
    pub turns: Option<u64>,
    pub observed_at: Option<Timestamp>,
    pub compacted: bool,
    pub compacted_from: Option<u64>,
}

impl ContextSizeView {
    #[must_use]
    pub fn unknown() -> Self {
        Self {
            known: false,
            tokens: None,
            window: None,
            model: None,
            turns: None,
            observed_at: None,
            compacted: false,
            compacted_from: None,
        }
    }

    #[must_use]
    pub fn from_node(node: &Node) -> Self {
        let Some(context) = node
            .context
            .as_deref()
            .filter(|context| context.attempt == node.retry_attempts)
        else {
            return Self::unknown();
        };
        Self {
            known: true,
            tokens: Some(context.tokens),
            window: context.window,
            model: context.model.clone(),
            turns: context.turns,
            observed_at: Some(context.observed_at),
            compacted: context.compacted_from.is_some(),
            compacted_from: context.compacted_from,
        }
    }
}

/// What kind of context notice a threshold represents.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "kebab-case")]
pub enum NoticeKind {
    /// A configured token-size threshold.
    Size,
    /// The one last notice at 85% of a known window.
    WindowEnd,
}

/// One effective notice threshold and its kind.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct EffectiveThreshold {
    pub threshold: u64,
    pub kind: NoticeKind,
}

/// A threshold notice delivered by `run wait`. Every field is present; null
/// means the harness or worktree did not provide that fact.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct ContextNotice {
    pub kind: NoticeKind,
    pub threshold: u64,
    pub tokens: u64,
    pub window: Option<u64>,
    pub model: Option<String>,
    pub turns: Option<u64>,
    pub growth_tokens: Option<i64>,
    pub growth_secs: Option<i64>,
    pub growth_tokens_per_minute: Option<i64>,
    pub observed_at: Timestamp,
    pub last_commit_at: Option<Timestamp>,
    pub compacted: bool,
    pub compacted_from: Option<u64>,
    pub hint: String,
}

/// Effective notices for the worker's window. Any known window always gets one
/// last notice at 85% of it, besides the configured thresholds below that
/// point; thresholds at or above it are replaced by the last notice.
#[must_use]
pub fn effective_thresholds(configured: &[u64], window: Option<u64>) -> Vec<EffectiveThreshold> {
    let mut out = std::collections::BTreeMap::new();
    if let Some(window) = window.filter(|window| *window > 0) {
        let last = (window.saturating_mul(85) / 100).max(1);
        for threshold in configured
            .iter()
            .copied()
            .filter(|threshold| *threshold < last)
        {
            out.insert(threshold, NoticeKind::Size);
        }
        out.insert(last, NoticeKind::WindowEnd);
    } else {
        for threshold in configured.iter().copied() {
            out.insert(threshold, NoticeKind::Size);
        }
    }
    out.into_iter()
        .map(|(threshold, kind)| EffectiveThreshold { threshold, kind })
        .collect()
}

/// Window for this context, preferring the recorded session value and falling
/// back to configured model windows.
#[must_use]
pub fn context_window(
    context: &NodeContext,
    configured_window: impl FnOnce(Option<&str>) -> Option<u64>,
) -> Option<u64> {
    context
        .window
        .or_else(|| configured_window(context.model.as_deref()))
}

/// Every effective threshold the worker has passed that no wait has yet
/// delivered, ascending. `window` is the resolved window (`context.window` or
/// configured).
#[must_use]
pub fn pending_thresholds(
    context: &NodeContext,
    configured: &[u64],
    window: Option<u64>,
) -> Vec<EffectiveThreshold> {
    effective_thresholds(configured, window)
        .into_iter()
        .filter(|entry| {
            context.tokens >= entry.threshold
                && !context.notified_thresholds.contains(&entry.threshold)
        })
        .collect()
}

/// The highest pending threshold a wait reports, marking every lower pending
/// one as given too. `window` is the resolved window (`context.window` or
/// configured).
#[must_use]
pub fn next_pending_threshold(
    context: &NodeContext,
    configured: &[u64],
    window: Option<u64>,
) -> Option<EffectiveThreshold> {
    pending_thresholds(context, configured, window).pop()
}

/// Which native format a session path carries.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SessionKind {
    Pi,
    Claude,
}

/// Resolve the node's current-attempt native session path and format.
#[must_use]
pub fn node_session(paths: &RunPaths, node: &Node) -> Option<(SessionKind, PathBuf)> {
    if let Some(attempt) = node.structured_attempt.as_deref() {
        if attempt.candidate.harness == "pi"
            && attempt.candidate.adapter_revision == taskfleet_core::structured::delivery::PI_RPC
            && attempt.session.is_some()
            && !attempt.contained
        {
            return Some((
                SessionKind::Pi,
                paths.root.join(crate::run::transcripts::STRUCTURED_PI_FILE),
            ));
        }
    }
    if let Some(evidence) = node.evidence.as_ref().filter(|evidence| {
        evidence.attempt == node.retry_attempts && evidence.status == EvidenceStatus::Pending
    }) {
        if let Ok(path) =
            crate::supervise::evidence::checked_live_path(paths, &evidence.live_session_path)
        {
            return Some((SessionKind::Pi, path));
        }
    }
    let transcript = node.claude_transcript.as_ref()?;
    if transcript.attempt != node.retry_attempts
        || node.claude_session_id.as_deref() != Some(transcript.session_id.as_str())
        || !valid_claude_path(&transcript.path)
    {
        return None;
    }
    Some((SessionKind::Claude, PathBuf::from(&transcript.path)))
}

/// Read one session path according to its native format.
#[must_use]
pub fn read_session(kind: SessionKind, path: &Path, now: Timestamp) -> Option<ContextRead> {
    match kind {
        SessionKind::Pi => read_pi_transcript(path, now),
        SessionKind::Claude => read_claude_transcript(path, now),
    }
}

#[must_use]
pub fn window_from_map(
    windows: &std::collections::BTreeMap<String, u64>,
    model: Option<&str>,
) -> Option<u64> {
    let model = model?;
    windows.get(model).copied().or_else(|| {
        model
            .rsplit_once('/')
            .and_then(|(_, bare)| windows.get(bare).copied())
    })
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct SessionStamp {
    path: PathBuf,
    len: u64,
    modified: Option<std::time::SystemTime>,
}

/// Per-supervisor cache so unchanged session files are not re-read every tick.
#[derive(Debug, Default)]
pub struct ContextCache {
    entries: std::collections::HashMap<NodeId, (SessionStamp, Option<ContextRead>)>,
}

fn stamp(path: &Path) -> Option<SessionStamp> {
    let metadata = std::fs::symlink_metadata(path).ok()?;
    if !metadata.is_file() {
        return None;
    }
    Some(SessionStamp {
        path: path.to_path_buf(),
        len: metadata.len(),
        modified: metadata.modified().ok(),
    })
}

fn observation_unchanged(context: &NodeContext, attempt: u32, sample: &ContextRead) -> bool {
    let hint = sample.compacted_from.filter(|from| *from > sample.tokens);
    context.attempt == attempt
        && context.tokens == sample.tokens
        && context.window == sample.window
        && context.model == sample.model
        && context.turns == sample.turns
        && hint.is_none_or(|from| context.compacted_from == Some(from))
}

/// One supervisor tick: observe the default worker's native session when it
/// changed and persist a `worker.context` event. Returns Ok even when nothing
/// is readable; context observation is advisory and never blocks supervision.
pub fn supervisor_tick(
    paths: &RunPaths,
    cache: &mut ContextCache,
    windows: &crate::config::ContextConfig,
) -> Result<(), crate::error::CliError> {
    let node_id = default_node_id();
    let (manifest, node) = taskfleet_core::RunLock::with_shared_lock(&paths.lock(), || {
        Ok((
            taskfleet_core::read_manifest_opt(paths)?,
            taskfleet_core::read_node_opt(paths, &node_id)?,
        ))
    })
    .map_err(crate::run::from_core)?;
    let (Some(manifest), Some(node)) = (manifest, node) else {
        return Ok(());
    };
    if manifest.status.is_terminal() || node.status.is_terminal() || node.worker_exit.is_some() {
        return Ok(());
    }
    let Some((kind, path)) = node_session(paths, &node) else {
        return Ok(());
    };
    let Some(current_stamp) = stamp(&path) else {
        return Ok(());
    };
    let cached = cache.entries.get(&node_id);
    let read = if let Some((_, prior_read)) = cached.filter(|(prior, _)| *prior == current_stamp) {
        prior_read.clone()
    } else {
        let mut read = read_session(kind, &path, Timestamp::now());
        if let Some(sample) = read.as_mut() {
            if sample.window.is_none() {
                sample.window = windows.window_for(sample.model.as_deref());
            }
        }
        cache
            .entries
            .insert(node_id.clone(), (current_stamp.clone(), read.clone()));
        read
    };
    let Some(sample) = read else {
        return Ok(());
    };
    let unchanged = node
        .context
        .as_deref()
        .is_some_and(|context| observation_unchanged(context, node.retry_attempts, &sample));
    if unchanged {
        return Ok(());
    }
    let mut data = serde_json::json!({
        "attempt": node.retry_attempts,
        "tokens": sample.tokens,
        "window": sample.window,
        "model": sample.model,
        "turns": sample.turns,
        "observed_at": sample.observed_at,
    });
    if let Some(from) = sample.compacted_from {
        data["compacted_from"] = serde_json::json!(from);
    }
    taskfleet_core::append_and_apply_event(paths, "worker.context", Some(&node_id), None, data)
        .map_err(crate::run::from_core)?;
    Ok(())
}

fn valid_claude_path(path: &str) -> bool {
    path.starts_with('/')
        && Path::new(path)
            .extension()
            .is_some_and(|extension| extension.eq_ignore_ascii_case("jsonl"))
        && path.len() <= 4096
        && !path.chars().any(char::is_control)
}

fn read_tail_lines(path: &Path) -> Option<(Vec<Vec<u8>>, bool)> {
    let mut options = std::fs::OpenOptions::new();
    options.read(true);
    #[cfg(unix)]
    taskfleet_core::nofollow(&mut options);
    let mut file = options.open(path).ok()?;
    let metadata = file.metadata().ok()?;
    if !metadata.is_file() || metadata.len() == 0 || metadata.len() > MAX_SESSION_BYTES {
        return None;
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt as _;
        if metadata.uid() != unsafe { libc::geteuid() } {
            return None;
        }
    }
    let len = metadata.len();
    let start = len.saturating_sub(TAIL_LIMIT);
    file.seek(SeekFrom::Start(start)).ok()?;
    let mut bytes = Vec::with_capacity((len - start) as usize);
    file.take(len - start).read_to_end(&mut bytes).ok()?;
    let bytes = if start > 0 {
        let newline = bytes.iter().position(|byte| *byte == b'\n')?;
        &bytes[newline + 1..]
    } else {
        &bytes[..]
    };
    Some((
        bytes
            .split(|byte| *byte == b'\n')
            .filter(|line| !line.iter().all(u8::is_ascii_whitespace))
            .map(<[u8]>::to_vec)
            .collect(),
        start > 0,
    ))
}

/// Read the current context from a Pi session JSONL tail. Returns `None` when
/// the tail has no valid assistant usage.
#[must_use]
pub fn read_pi_transcript(path: &Path, now: Timestamp) -> Option<ContextRead> {
    let (lines, truncated) = read_tail_lines(path)?;
    let mut seen = BTreeSet::new();
    let mut anonymous_turns = 0u64;
    let mut latest: Option<ContextRead> = None;
    let mut compaction_before: Option<u64> = None;
    for line in &lines {
        let Ok(record) = serde_json::from_slice::<Value>(line) else {
            continue;
        };
        match record.get("type").and_then(Value::as_str) {
            Some("compaction") => {
                compaction_before = record.get("tokensBefore").and_then(Value::as_u64);
            }
            Some("message") => {
                let message = &record["message"];
                if message.get("role").and_then(Value::as_str) != Some("assistant") {
                    continue;
                }
                if matches!(
                    message.get("stopReason").and_then(Value::as_str),
                    Some("error" | "aborted")
                ) {
                    continue;
                }
                let Some(usage) = message.get("usage") else {
                    continue;
                };
                let Some(tokens) = pi_usage_tokens(usage) else {
                    continue;
                };
                match record.get("id").and_then(Value::as_str) {
                    Some(id) => {
                        seen.insert(id.to_owned());
                    }
                    None => anonymous_turns += 1,
                }
                let model = pi_model(message);
                let observed_at = record
                    .get("timestamp")
                    .and_then(Value::as_str)
                    .and_then(|raw| raw.parse::<Timestamp>().ok())
                    .or_else(|| message_timestamp_millis(message))
                    .unwrap_or(now);
                let window = window_field(message).or_else(|| window_field(&record));
                latest = Some(ContextRead {
                    tokens,
                    window,
                    model,
                    turns: None,
                    observed_at,
                    compacted_from: compaction_before.filter(|before| *before > tokens),
                });
            }
            _ => {}
        }
    }
    let mut latest = latest?;
    latest.turns = (!truncated).then(|| seen.len() as u64 + anonymous_turns);
    Some(latest)
}

/// Read the current context from a Claude Code session JSONL tail. Returns
/// `None` when the tail has no assistant usage.
#[must_use]
pub fn read_claude_transcript(path: &Path, now: Timestamp) -> Option<ContextRead> {
    let (lines, truncated) = read_tail_lines(path)?;
    let mut seen = BTreeSet::new();
    let mut anonymous_turns = 0u64;
    let mut latest: Option<ContextRead> = None;
    let mut previous_tokens: Option<u64> = None;
    let mut compaction_from: Option<u64> = None;
    for line in &lines {
        let Ok(record) = serde_json::from_slice::<Value>(line) else {
            continue;
        };
        if record.get("type").and_then(Value::as_str) == Some("system")
            && record.get("subtype").and_then(Value::as_str) == Some("compact_boundary")
            || record.get("isCompactSummary").and_then(Value::as_bool) == Some(true)
        {
            compaction_from = previous_tokens;
            continue;
        }
        let message = record.get("message").unwrap_or(&record);
        let is_assistant = message.get("role").and_then(Value::as_str) == Some("assistant")
            || record.get("type").and_then(Value::as_str) == Some("assistant");
        if !is_assistant
            || matches!(
                message.get("stopReason").and_then(Value::as_str),
                Some("error" | "aborted")
            )
            || record.get("isApiErrorMessage").and_then(Value::as_bool) == Some(true)
        {
            continue;
        }
        let usage = message.get("usage").or_else(|| record.get("usage"));
        let Some(usage) = usage else {
            continue;
        };
        let Some(tokens) = claude_usage_tokens(usage) else {
            continue;
        };
        match message
            .get("id")
            .or_else(|| record.get("id"))
            .and_then(Value::as_str)
        {
            Some(id) => {
                seen.insert(id.to_owned());
            }
            None => anonymous_turns += 1,
        }
        previous_tokens = Some(tokens);
        let model = message
            .get("model")
            .or_else(|| record.get("model"))
            .and_then(Value::as_str)
            .filter(|model| !model.is_empty() && model.len() <= 256)
            .map(str::to_owned);
        let observed_at = record
            .get("timestamp")
            .and_then(Value::as_str)
            .and_then(|raw| raw.parse::<Timestamp>().ok())
            .unwrap_or(now);
        let window = window_field(message).or_else(|| window_field(&record));
        latest = Some(ContextRead {
            tokens,
            window,
            model,
            turns: None,
            observed_at,
            compacted_from: compaction_from.filter(|from| *from > tokens),
        });
    }
    let mut latest = latest?;
    latest.turns = (!truncated).then(|| seen.len() as u64 + anonymous_turns);
    Some(latest)
}

fn number_field(value: &Value, names: &[&str]) -> Option<u64> {
    names
        .iter()
        .find_map(|name| value.get(*name).and_then(Value::as_u64))
}

fn pi_usage_tokens(usage: &Value) -> Option<u64> {
    let components = [
        number_field(usage, &["input", "input_tokens"]).unwrap_or(0),
        number_field(usage, &["output", "output_tokens"]).unwrap_or(0),
        number_field(
            usage,
            &["cacheRead", "cache_read", "cache_read_input_tokens"],
        )
        .unwrap_or(0),
        number_field(
            usage,
            &["cacheWrite", "cache_write", "cache_creation_input_tokens"],
        )
        .unwrap_or(0),
    ];
    let total = components.into_iter().fold(0u64, u64::saturating_add);
    if total > 0 {
        Some(total)
    } else {
        number_field(usage, &["totalTokens", "total_tokens"]).filter(|total| *total > 0)
    }
}

fn claude_usage_tokens(usage: &Value) -> Option<u64> {
    let components = [
        number_field(usage, &["input_tokens", "input"]).unwrap_or(0),
        number_field(usage, &["output_tokens", "output"]).unwrap_or(0),
        number_field(
            usage,
            &[
                "cache_creation_input_tokens",
                "cache_creation",
                "cacheWrite",
            ],
        )
        .unwrap_or(0),
        number_field(
            usage,
            &["cache_read_input_tokens", "cache_read", "cacheRead"],
        )
        .unwrap_or(0),
    ];
    let total = components.into_iter().fold(0u64, u64::saturating_add);
    (total > 0).then_some(total)
}

fn pi_model(message: &Value) -> Option<String> {
    let model = message
        .get("model")
        .and_then(Value::as_str)
        .filter(|model| !model.is_empty() && model.len() <= 256)?;
    let provider = message
        .get("provider")
        .and_then(Value::as_str)
        .filter(|provider| !provider.is_empty() && provider.len() <= 128);
    Some(match provider {
        Some(provider) if !model.contains('/') => format!("{provider}/{model}"),
        _ => model.to_owned(),
    })
}

fn message_timestamp_millis(message: &Value) -> Option<Timestamp> {
    let millis = message.get("timestamp").and_then(Value::as_i64)?;
    Timestamp::from_millisecond(millis).ok()
}

fn window_field(value: &Value) -> Option<u64> {
    number_field(
        value,
        &["contextWindow", "context_window", "context_window_tokens"],
    )
    .filter(|window| *window > 0 && *window <= 10_000_000_000)
}

/// Build the notice for one threshold from the persisted context.
#[must_use]
pub fn notice(
    context: &NodeContext,
    threshold: u64,
    kind: NoticeKind,
    window: Option<u64>,
    last_commit_at: Option<Timestamp>,
) -> ContextNotice {
    let (growth_tokens, growth_secs, growth_tokens_per_minute) = growth(context);
    ContextNotice {
        kind,
        threshold,
        tokens: context.tokens,
        window,
        model: context.model.clone(),
        turns: context.turns,
        growth_tokens,
        growth_secs,
        growth_tokens_per_minute,
        observed_at: context.observed_at,
        last_commit_at,
        compacted: context.compacted_from.is_some(),
        compacted_from: context.compacted_from,
        hint: "worker is still running and was not stopped; weigh the remaining work, the room left in the window and the model's price before letting it finish, steering it to commit and close, or replacing it from its commits".to_owned(),
    }
}

fn growth(context: &NodeContext) -> (Option<i64>, Option<i64>, Option<i64>) {
    let floor = context.compacted_at.map_or_else(
        || {
            context
                .observed_at
                .checked_sub(SignedDuration::from_secs(GROWTH_WINDOW_SECS))
                .unwrap_or(context.observed_at)
        },
        |at| {
            at.max(
                context
                    .observed_at
                    .checked_sub(SignedDuration::from_secs(GROWTH_WINDOW_SECS))
                    .unwrap_or(at),
            )
        },
    );
    let base = context
        .observations
        .iter()
        .filter(|observation| observation.at >= floor && observation.at < context.observed_at)
        .min_by_key(|observation| observation.at);
    let Some(base) = base else {
        return (None, None, None);
    };
    let secs = context.observed_at.duration_since(base.at).as_secs().max(1);
    let tokens = i64::try_from(context.tokens)
        .unwrap_or(i64::MAX)
        .saturating_sub(i64::try_from(base.tokens).unwrap_or(i64::MAX));
    let per_minute = tokens.saturating_mul(60) / secs;
    (Some(tokens), Some(secs), Some(per_minute))
}

/// Last commit time in the recorded worktree after `base_sha`, if any. A worker
/// with no commit after its fork point reports null instead of the base commit.
#[must_use]
pub fn last_commit_at(worktree_path: Option<&str>, base_sha: Option<&str>) -> Option<Timestamp> {
    let worktree = worktree_path?;
    let mut command = std::process::Command::new(crate::supervise::cleanup::git_bin());
    command.args(["-C", worktree, "log", "-1", "--format=%cI"]);
    let valid_base = base_sha.filter(|base| {
        (4..=64).contains(&base.len()) && base.bytes().all(|byte| byte.is_ascii_hexdigit())
    });
    if let Some(base) = valid_base {
        command.arg(format!("{base}..HEAD"));
    }
    let output = command.output().ok()?;
    if !output.status.success() {
        return None;
    }
    let raw = String::from_utf8_lossy(&output.stdout);
    raw.trim().parse::<Timestamp>().ok()
}

/// Keep the default-node lookup used by the supervisor and wait paths.
#[must_use]
pub fn default_node_id() -> NodeId {
    NodeId::parse_str("n-0001").expect("valid default node id")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn now() -> Timestamp {
        "2026-12-24T12:00:00Z".parse().unwrap()
    }

    fn write(name: &str, body: &[u8]) -> (tempfile::TempDir, PathBuf) {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(name);
        std::fs::write(&path, body).unwrap();
        (dir, path)
    }

    #[test]
    fn pi_context_is_last_call_components_not_a_sum_over_calls() {
        let body = [
            r#"{"type":"session","version":3,"id":"s","cwd":"/w"}"#,
            r#"{"type":"message","id":"a1","timestamp":"2026-12-24T11:00:00Z","message":{"role":"assistant","provider":"p","model":"m","usage":{"input":1000,"output":100,"cacheRead":2000,"cacheWrite":300,"totalTokens":3400},"stopReason":"stop"}}"#,
            r#"{"type":"message","id":"a2","timestamp":"2026-12-24T11:05:00Z","message":{"role":"assistant","provider":"p","model":"m","usage":{"input":400,"output":50,"cacheRead":2500,"cacheWrite":25,"totalTokens":2975},"stopReason":"toolUse"}}"#,
        ]
        .join("\n");
        let (_dir, path) = write("pi.jsonl", body.as_bytes());
        let read = read_pi_transcript(&path, now()).unwrap();
        assert_eq!(read.tokens, 2975);
        assert_eq!(read.model.as_deref(), Some("p/m"));
        assert_eq!(read.turns, Some(2));
        assert_eq!(read.observed_at, "2026-12-24T11:05:00Z".parse().unwrap());
    }

    #[test]
    fn claude_context_uses_last_usage_and_ignores_errors() {
        let body = [
            r#"{"type":"session","version":3,"id":"s","cwd":"/w"}"#,
            r#"{"type":"message","id":"a1","timestamp":"2026-12-24T11:00:00Z","message":{"role":"assistant","provider":"p","model":"m","usage":{"input":1000,"output":100,"cacheRead":2000,"cacheWrite":300,"totalTokens":3400},"stopReason":"stop"}}"#,
            r#"{"type":"message","id":"bad","timestamp":"2026-12-24T11:02:00Z","message":{"role":"assistant","provider":"p","model":"m","usage":{"input":9999,"output":9999,"cacheRead":0,"cacheWrite":0},"stopReason":"error"}}"#,
            r#"{"type":"message","id":"a2","timestamp":"2026-12-24T11:05:00Z","message":{"role":"assistant","provider":"p","model":"m","usage":{"input":400,"output":50,"cacheRead":2500,"cacheWrite":25,"totalTokens":2975},"stopReason":"toolUse"}}"#,
        ]
        .join("\n");
        let (_dir, path) = write("claude.jsonl", body.as_bytes());
        let read = read_claude_transcript(&path, now()).unwrap();
        assert_eq!(read.tokens, 2975);
        assert_eq!(read.model.as_deref(), Some("m"));
        assert_eq!(read.turns, Some(2));
    }

    #[test]
    fn bounded_tail_handles_large_files_and_long_lines() {
        let mut body = Vec::new();
        body.extend_from_slice(br#"{"type":"session","version":3,"id":"s","cwd":"/w"}"#);
        body.push(b'\n');
        // A long line larger than the tail limit sits before the latest call.
        body.extend_from_slice(br#"{"type":"message","id":"a1","timestamp":"2026-12-24T10:00:00Z","message":{"role":"assistant","model":"m","stopReason":"stop","usage":{"input":1,"output":1,"cacheRead":0,"cacheWrite":0}}}"#);
        body.push(b'\n');
        body.extend_from_slice(b"{\"type\":\"custom\",\"pad\":\"");
        body.extend(std::iter::repeat_n(b'x', (TAIL_LIMIT + 64) as usize));
        body.extend_from_slice(b"\"}\n");
        body.extend_from_slice(br#"{"type":"message","id":"a2","timestamp":"2026-12-24T11:05:00Z","message":{"role":"assistant","model":"m","stopReason":"stop","usage":{"input":400,"output":50,"cacheRead":2500,"cacheWrite":25}}}"#);
        body.push(b'\n');
        let (_dir, path) = write("large.jsonl", &body);
        let read = read_pi_transcript(&path, now()).unwrap();
        assert_eq!(read.tokens, 2975);
        assert_eq!(read.turns, None);
    }

    #[test]
    fn compaction_reports_reduced_size_and_never_repeats_notified_threshold() {
        let body = [
            r#"{"type":"session","version":3,"id":"s","cwd":"/w"}"#,
            r#"{"type":"message","id":"a1","timestamp":"2026-12-24T11:00:00Z","message":{"role":"assistant","model":"m","stopReason":"stop","usage":{"input":400000,"output":1000,"cacheRead":0,"cacheWrite":0}}}"#,
            r#"{"type":"compaction","id":"c1","timestamp":"2026-12-24T11:01:00Z","tokensBefore":401000}"#,
            r#"{"type":"message","id":"a2","timestamp":"2026-12-24T11:05:00Z","message":{"role":"assistant","model":"m","stopReason":"stop","usage":{"input":100000,"output":1000,"cacheRead":0,"cacheWrite":0}}}"#,
        ]
        .join("\n");
        let (_dir, path) = write("pi.jsonl", body.as_bytes());
        let read = read_pi_transcript(&path, now()).unwrap();
        assert_eq!(read.tokens, 101_000);
        assert_eq!(read.compacted_from, Some(401_000));
        let context = NodeContext {
            attempt: 0,
            tokens: 101_000,
            window: None,
            model: Some("m".into()),
            turns: Some(1),
            observed_at: now(),
            observations: Vec::new(),
            compacted_from: Some(401_000),
            compacted_at: Some(now()),
            notified_thresholds: vec![300_000],
        };
        assert_eq!(next_pending_threshold(&context, &[300_000], None), None);
    }

    #[test]
    fn a_known_window_gets_a_last_notice_at_85_percent_beside_lower_thresholds() {
        let size = |threshold| EffectiveThreshold {
            threshold,
            kind: NoticeKind::Size,
        };
        let last = |threshold| EffectiveThreshold {
            threshold,
            kind: NoticeKind::WindowEnd,
        };
        assert_eq!(
            effective_thresholds(&DEFAULT_THRESHOLDS, Some(1_000_000)),
            vec![size(300_000), size(500_000), size(700_000), last(850_000)]
        );
        assert_eq!(
            effective_thresholds(&DEFAULT_THRESHOLDS, Some(500_000)),
            vec![size(300_000), last(425_000)]
        );
        assert_eq!(
            effective_thresholds(&DEFAULT_THRESHOLDS, Some(200_000)),
            vec![last(170_000)]
        );
        // A configured threshold at or above the last notice is replaced by it.
        assert_eq!(
            effective_thresholds(&[850_000, 900_000], Some(1_000_000)),
            vec![last(850_000)]
        );
        assert_eq!(
            effective_thresholds(&DEFAULT_THRESHOLDS, None),
            vec![size(300_000), size(500_000), size(700_000)]
        );
    }

    #[test]
    fn claude_duplicate_blocks_of_one_call_count_as_one_turn() {
        let body = [
            r#"{"type":"assistant","timestamp":"2026-12-24T11:05:00Z","message":{"id":"msg_1","role":"assistant","model":"claude-fixture","usage":{"input_tokens":400,"output_tokens":50,"cache_read_input_tokens":2500,"cache_creation_input_tokens":25}}}"#,
            r#"{"type":"assistant","timestamp":"2026-12-24T11:05:00Z","message":{"id":"msg_1","role":"assistant","model":"claude-fixture","usage":{"input_tokens":400,"output_tokens":50,"cache_read_input_tokens":2500,"cache_creation_input_tokens":25}}}"#,
        ]
        .join("\n");
        let (_dir, path) = write("claude-dup.jsonl", body.as_bytes());
        let read = read_claude_transcript(&path, now()).unwrap();
        assert_eq!(read.tokens, 2975);
        assert_eq!(read.turns, Some(1));
    }

    #[test]
    fn unchanged_observation_ignores_reducer_inferred_compaction() {
        let context = NodeContext {
            attempt: 2,
            tokens: 100_000,
            window: None,
            model: Some("m".into()),
            turns: None,
            observed_at: now(),
            observations: Vec::new(),
            compacted_from: Some(400_000),
            compacted_at: Some(now()),
            notified_thresholds: Vec::new(),
        };
        let sample = ContextRead {
            tokens: 100_000,
            window: None,
            model: Some("m".into()),
            turns: None,
            observed_at: now(),
            compacted_from: None,
        };
        assert!(observation_unchanged(&context, 2, &sample));
    }

    #[test]
    fn notice_reports_growth_and_unknown_fields_without_zeroes() {
        let context = NodeContext {
            attempt: 0,
            tokens: 420_000,
            window: Some(1_000_000),
            model: Some("m".into()),
            turns: Some(7),
            observed_at: "2026-12-24T12:10:00Z".parse().unwrap(),
            observations: vec![
                taskfleet_core::ContextObservation {
                    at: "2026-12-24T12:00:00Z".parse().unwrap(),
                    tokens: 300_000,
                },
                taskfleet_core::ContextObservation {
                    at: "2026-12-24T12:10:00Z".parse().unwrap(),
                    tokens: 420_000,
                },
            ],
            compacted_from: None,
            compacted_at: None,
            notified_thresholds: Vec::new(),
        };
        let notice = notice(&context, 300_000, NoticeKind::Size, Some(1_000_000), None);
        assert_eq!(notice.kind, NoticeKind::Size);
        assert_eq!(notice.tokens, 420_000);
        assert_eq!(notice.growth_tokens, Some(120_000));
        assert_eq!(notice.growth_secs, Some(600));
        assert_eq!(notice.growth_tokens_per_minute, Some(12_000));
        assert_eq!(notice.last_commit_at, None);
        let unknown = ContextSizeView::unknown();
        assert!(!unknown.known);
        assert_eq!(unknown.tokens, None);
    }
}
