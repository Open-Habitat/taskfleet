//! `run wait` — block until one or more runs settle (or reach terminal status
//! exclusively with `--terminal`).
//!
//! A blocking completion primitive so callers stop hand-rolling
//! `while ... run show ... case` poll loops (and re-introducing the
//! shell-portability / wrong-field bugs that motivated this issue). The
//! correct, tested loop lives here in the binary instead of in every
//! caller's shell.
//!
//! ## Implementation: thin poll (v0.1.0 first cut)
//!
//! This is the issue's "smallest viable first cut": an internal poll of
//! each run's `manifest.status` projection with bounded exponential
//! backoff. It reads the existing projections, never spawns or signals a
//! supervisor, and mutates no lifecycle state; its only write is the durable
//! `node.context_notice` claim when it delivers a context-size notice, so two
//! waiters cannot both report the same notice. The supervisor knows
//! precisely when a run goes terminal; a future revision could subscribe to
//! the event stream for zero-lag wakeups, but the poll already removes the
//! whole bug class.
//!
//! Each per-run read wraps `manifest.json` (and, at the end, the terminal
//! `node` projection) in `RunLock::with_shared_lock` so a concurrent reducer
//! can never expose a half-applied projection set (CLAUDE.md state-integrity
//! invariant 3).
//!
//! ## Stalled early-exit (stillborn + orphaned)
//!
//! A run is normally settled by reaching a terminal `manifest.status`. But a run
//! whose supervisor died can never reach one on its own and would otherwise
//! block the whole `--timeout` (a real stillborn incident waited ~6h). The poll
//! treats two such shapes as settled, via [`stall_kind`] over the manifest plus
//! a single-file supervisor-pid probe:
//!
//! - **stillborn** — supervisor died *before* creating any worker node
//!   (`node_count == 0`, no progress since creation; issue
//!   `run-wait-stillborn-run-not-detected`);
//! - **orphaned** — supervisor died *mid-run*, after creating ≥1 node
//!   (`node_count > 0`, `pending`/`running`, idle past a grace window; issue
//!   `run-wait-still`).
//!
//! Either way the run cannot become terminal on its own, so counting it as
//! settled lets the wait return promptly instead of blocking; the outcome
//! carries `stalled: true` with a per-kind `error` reason and, under
//! `--fail-on-error`, grades as a failure (exit `3`). The remediation both point
//! at is `run reattach`, which revives the supervisor.
//!
//! ## Questions from the worker (ADR 0004)
//!
//! An open `node ask` question on the default node that is neither escalated
//! nor past its deadline settles a default wait at once, with no grace: the
//! worker is blocked and the reader is its parent agent. The outcome carries
//! `asked: true` and `open_ask` (with a copyable `run answer` hint); it is not
//! an error and never grades as one. An escalated, answered, timed-out, or
//! expired question does not return the wait, and `--terminal` ignores
//! questions as it ignores other attention. A structured native dialog also
//! wakes a default wait without error, independently of `node ask`. Transport
//! loss or failed owner reconnect wake with error attention, not a lifecycle
//! change. Unresolved request IDs remain inspectable after the attempt stops.
//!
//! ## Startup-blocked workers
//!
//! A live autonomous Pi worker that has not reached its first turn within the
//! startup grace ([`crate::run::startup`]) settles a default wait with
//! `startup_blocked: true` and a `run attach` hint. The grace is measured from
//! the later of the attempt start and this wait's start, so a wait wakes on it
//! at most once and a re-wait does not return at once. It grades as an error
//! under `--fail-on-error`; `--terminal` ignores it.
//!
//! ## Live workers with no progress
//!
//! A live autonomous Pi worker past its first turn whose native transcript
//! has not changed for the no-progress interval ([`crate::run::no_progress`])
//! settles a default wait with `no_progress: true`, since when no progress
//! has been seen, and a look/steer/cancel hint. It is anchored like the
//! startup-blocked wake (later of the last transcript write and this wait's
//! start), grades as an error under `--fail-on-error`, never changes the
//! run's status, and `--terminal` ignores it.
//!
//! ## Workers stopped on an errored turn
//!
//! A live autonomous Pi worker whose last model turn ended in an error (a
//! provider refusal, overload past Pi's retries, transport failure, or a
//! provider rate limit) and that started no new turn within the grace
//! ([`crate::run::turn_error`]) settles a default wait with
//! `turn_error: true` and `turn_error_detail` carrying `kind`
//! (`model_error` or `rate_limit`), the error message, the provider's reset
//! text when it gave one, and a `run message` resume hint. It ranks below
//! startup-blocked and suppresses `no_progress`, is anchored like it, grades
//! as an error under `--fail-on-error`, never changes the run's status, and
//! `--terminal` ignores it.
//!
//! ## Exit codes
//!
//! By default, a run counts as *settled* when it reaches a terminal status OR when it is
//! stalled (supervisor dead — stillborn before any node, or orphaned mid-run —
//! so it can never become terminal on its own and settles the wait rather than
//! blocking the whole timeout; see the "Stalled early-exit" section).
//!
//! - `0` — wait condition satisfied (`--all` → every run settled; `--any`
//!   → ≥1 settled). `--terminal` limits the condition to terminal status only.
//!   With `--fail-on-error`, every settled run finished `done`.
//! - `1` — usage / unknown run id / internal error (a `CliError`).
//! - `2` — `--timeout` reached before the wait condition was met.
//! - `4` — explicit `--check-in` interval reached; condition still unmet.
//! - `5` — a live worker passed an unreported context-size notice (a size
//!   threshold or the last notice at 85% of a known window); the normal data
//!   envelope carries `data.outcome: "context-size"` and the notice in the run
//!   outcome. Not completion, not an error, and not graded by
//!   `--fail-on-error`. With `--ignore-context-notices` a notice never ends
//!   the wait: it is claimed durably, written to stderr as a JSONL event when
//!   it arrives, collected in the run outcome's `context_size_notices`, and
//!   the wait continues to its normal condition, timeout or check-in.
//! - `3` — `--fail-on-error` and the wait condition was met but ≥1 settled
//!   run was `failed`/`cancelled`/stalled/attention-required. A stalled or
//!   attention-required run is still `pending`/`running`, so exit `3` can
//!   accompany a non-terminal status.
//!
//! Exit codes `2` and `3` still emit the normal success-shaped data
//! envelope on stdout (the summary is the answer); they cannot ride the
//! shared `Result<(), CliError>` path (which emits an *error* envelope on
//! stderr), so they flush logs and `std::process::exit` directly, mirroring
//! `event tail`'s signal-exit precedent.

use std::time::{Duration, Instant};

use serde::Serialize;
use serde_json::Value;

use taskfleet_core::{
    read_manifest_opt, read_node_opt,
    schema::{AgentOwner, CallerPiLifecycle, CallerPiState, ModelRefusal},
    AwaitingInput, NodeId, RunLock, RunPaths, Status, WorkerExit,
};

use crate::error::CliError;
use crate::output::{self, OutputFormat, OutputSpec};
use crate::run::context::{self, ContextNotice};
use crate::run::dto::SupervisorView;
use crate::run::stalled::{stall_kind, StallKind};
use crate::run::{from_core, run_paths_from_cli_arg};

/// Reporting node whose terminal `node.report` carries the run's outcome
/// summary. Every single-worker worktree kind has exactly one node
/// (`n-0001`); mirrors `run merge`'s `DEFAULT_NODE_ID`.
const DEFAULT_NODE_ID: &str = "n-0001";

/// Backoff cadence (documented at the call site in [`wait_loop`]): start at
/// 100ms and double each idle poll up to a 2s ceiling. Snappy for the common
/// case (a run that settles within a second or two of the call) without
/// hammering the filesystem on a long wait.
const BACKOFF_START: Duration = Duration::from_millis(100);
const BACKOFF_CAP: Duration = Duration::from_secs(2);

/// Which settle condition ends the wait.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Condition {
    /// Return once *every* listed run is settled (terminal or stalled).
    All,
    /// Return as soon as *one* listed run is settled (terminal or stalled).
    Any,
}

impl Condition {
    fn wire(self) -> &'static str {
        match self {
            Condition::All => "all",
            Condition::Any => "any",
        }
    }
}

/// Whether non-terminal attention can satisfy the wait condition.
#[derive(Clone, Copy, PartialEq, Eq)]
pub enum WaitMode {
    AttentionOrTerminal,
    TerminalOnly,
}

#[allow(clippy::struct_excessive_bools)] // independent CLI invocation flags
pub struct Args<'a> {
    pub run_ids: Vec<String>,
    /// `--any` was passed (return on the first terminal run). When false the
    /// default `--all` applies.
    pub any: bool,
    /// Wait budget. The CLI now supplies a `6h` default (see `run::mod`'s
    /// `--timeout` arg) so a stuck run can't block an orchestrator forever;
    /// `None` (only reachable by a library caller that omits it) keeps the
    /// original block-until-terminal behaviour.
    pub timeout: Option<Duration>,
    pub check_in: Option<Duration>,
    /// Ignore non-terminal attention verdicts when deciding whether to return.
    pub mode: WaitMode,
    /// Do not let context-size notices end the wait; deliver them to stderr
    /// and collect them in the final envelope while the wait continues.
    pub ignore_context_notices: bool,
    pub fail_on_error: bool,
    pub progress: bool,
    /// `--poll-interval` override. When set, the fixed cadence replaces the
    /// default exponential backoff (callers shouldn't normally need it).
    pub poll_interval: Option<Duration>,
    pub spec: &'a OutputSpec,
    pub warnings: &'a [String],
}

/// One run's settle outcome (`data.runs[]`).
///
/// The four booleans (`merged`, `landed`, `stalled`, `attention_required`) are
/// each an independent, orthogonal fact about the settle — a landing signal, two
/// git-verification-vs-marker distinctions, and two non-terminal "why it settled
/// without finishing" verdicts — not a state that would collapse into one enum
/// (a run can be `landed` yet not `merged`; `stalled` and `attention_required`
/// are mutually exclusive but distinct remediations). They are the stable wire
/// contract a JSON consumer branches on, so `struct_excessive_bools` is allowed
/// here deliberately.
#[allow(clippy::struct_excessive_bools)]
#[derive(Serialize)]
struct RunOutcome {
    #[serde(skip_serializing_if = "Option::is_none")]
    progress_evidence: Option<ProgressEvidence>,
    run_id: String,
    status: &'static str,
    #[serde(skip_serializing_if = "Option::is_none")]
    model_refusal: Option<ModelRefusal>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    model_refusal_history: Vec<ModelRefusal>,
    /// Report-based landing marker: the terminal `node.report` is a confirmed
    /// `run merge` — a typed `ReportOrigin::RunMerge` origin, or (for a legacy
    /// report with no origin field) `via: "explicit-merge"` (issue
    /// `retire-via-string`). Retained for backward compatibility — prefer
    /// [`Self::landed`], which is git-verified and robust to a caller-side
    /// rebase (issue `landing-signal-reliable-after-rebase`).
    merged: bool,
    /// Done via a success report rather than a recorded run merge. This can be
    /// intentional (external delivery); it is not proof of landing in source.
    report_only: bool,
    /// Current retained resources, including those owned by a Done run.
    preserved_work: Vec<crate::run::retained::PreservedWork>,
    /// Rebase-robust landing signal: true when the worker's committed work has
    /// landed in the target, confirmed by patch-id equivalence against the
    /// *current* target tip (`git cherry`) — NOT by branch-ref ancestry, which a
    /// caller-side `git rebase` invalidates. Falls back to the durable merge
    /// marker when git verification is unavailable. See [`landed_method`] for
    /// which. This is the flag callers should trust instead of running
    /// `git merge-base --is-ancestor <branch> <target>` by hand.
    ///
    /// [`landed_method`]: RunOutcome::landed_method
    landed: bool,
    /// How [`Self::landed`] was decided: `git-verified` | `report-marker` |
    /// `unverified`.
    landed_method: &'static str,
    /// Computed hint (never persisted): true when this run's supervisor died and
    /// it can never progress on its own — either *stillborn* (died before any
    /// node; issue `run-wait-stillborn-run-not-detected`) or *orphaned* (died
    /// mid-run with ≥1 node, idle past the grace; issue `run-wait-still`). Either
    /// way it is `pending`/`running` yet stranded. The poll counts such a run as
    /// settled (it returns promptly instead of blocking the whole `--timeout`);
    /// under `--fail-on-error` a stalled run grades as a failure (exit `3`), and
    /// the per-kind reason is in `error`.
    ///
    /// This folds in both supervisor-death shapes but NOT the
    /// undriven-orchestrate-driver hint (`is_stalled`) that `run show`/`run list`
    /// OR in: `run wait` is a single-worker completion primitive, so the
    /// driver-stall shape (a `--kind orchestrate` concern) stays out of it.
    stalled: bool,
    /// Computed hint (never persisted): the reporting node exited cleanly but is
    /// still non-terminal — it skipped `run merge` (design.md §2.5 / A5, issue
    /// `attention-required-run-surface`). Distinct from [`Self::stalled`]: the
    /// supervisor is not necessarily dead; the *worker* finished without merging,
    /// so the run needs a manual finish (`run merge` from the worktree) or
    /// `run cancel`, NOT `run reattach`. Like `stalled`, an attention-required run
    /// settles the wait (it returns promptly instead of blocking the whole
    /// `--timeout`) and — because it did not finish `done` — grades as a settled
    /// error under `--fail-on-error` (exit `3`). The run status is still
    /// `pending`/`running`; this classification NEVER mutates it terminal. The
    /// machine reason rides in [`Self::error`]; the full resume context (worktree
    /// path, resume hint, pid, age) rides in [`Self::attention`].
    attention_required: bool,
    /// Durable open human-decision request. `run wait` settles on this only
    /// after its propagation grace has elapsed.
    awaiting_input: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    awaiting_input_detail: Option<crate::run::awaiting_input::AwaitingInputView>,
    /// True only when the post-grace request itself satisfied the wait, not
    /// merely when an un-escalated sibling is visible in an `--any` outcome.
    #[serde(skip)]
    settled_awaiting_input: bool,
    /// Computed hint (never persisted): the live worker has not reached its
    /// first turn within the startup grace and may be stopped at an
    /// interactive startup prompt (see [`crate::run::startup`]). Visible
    /// whenever it holds; it wakes a default wait at most once per wait.
    startup_blocked: bool,
    /// Context for [`Self::startup_blocked`], including the `run attach` hint.
    #[serde(skip_serializing_if = "Option::is_none")]
    startup_blocked_detail: Option<crate::run::startup::StartupBlockedView>,
    /// True only when the startup-blocked hint itself satisfied the wait.
    #[serde(skip)]
    settled_startup_blocked: bool,
    /// Computed hint (never persisted): the live worker passed its first turn
    /// but its native transcript has been silent for the no-progress interval
    /// (see [`crate::run::no_progress`]). Visible whenever it holds; it wakes a
    /// default wait at most once per wait.
    no_progress: bool,
    /// Context for [`Self::no_progress`], including `last_progress_at`.
    #[serde(skip_serializing_if = "Option::is_none")]
    no_progress_detail: Option<crate::run::no_progress::NoProgressView>,
    /// True only when the no-progress hint itself satisfied the wait.
    #[serde(skip)]
    settled_no_progress: bool,
    /// Computed hint (never persisted): the live Pi worker's last model turn
    /// ended in an error or a provider rate limit and no new turn started
    /// within the grace (see [`crate::run::turn_error`]). Visible whenever it
    /// holds; it wakes a default wait at most once per wait.
    turn_error: bool,
    /// Context for [`Self::turn_error`]: `kind`, the error message, the
    /// provider's reset text when known, and the `run message` resume hint.
    #[serde(skip_serializing_if = "Option::is_none")]
    turn_error_detail: Option<crate::run::turn_error::TurnErrorView>,
    /// True only when the turn-error hint itself satisfied the wait.
    #[serde(skip)]
    settled_turn_error: bool,
    /// Resume context for an attention-required run — worktree path, source
    /// branch, worker pid, pending age, and a one-line resume hint — so an AI
    /// caller that unblocks on `attention_required` can drive `run merge` from the
    /// worktree WITHOUT a second `run show` call (the AI-first contract). `None`
    /// (omitted from the wire) unless [`Self::attention_required`] is true. The
    /// same `AttentionView` shape `run show` / `run list` expose.
    #[serde(skip_serializing_if = "Option::is_none")]
    attention: Option<crate::run::attention::AttentionView>,
    #[serde(skip_serializing_if = "Option::is_none")]
    summary: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    error: Option<String>,
    /// The `recoverable_work` block a supervisor stamps into an `agent-died`
    /// FAILED report when the dead agent's branch has unmerged commits ahead of
    /// source (issue `agent-death-strands-recoverable-work`). Surfaced verbatim
    /// so a caller can detect stranded, salvageable work without hand-rolling
    /// `git log <source>..<branch>`. Absent on any other outcome.
    #[serde(skip_serializing_if = "Option::is_none")]
    recoverable_work: Option<Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    caller_agent: Option<CallerAgentView>,
    /// Resident only (ADR 0003): an open round report satisfied the wait. The
    /// worker finished its round and waits for the next `run message`; this is
    /// not an error and never grades as a failure under `--fail-on-error`.
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    round_reported: bool,
    /// Resident only: the open round that satisfied the wait was ended by the
    /// parent's `run interrupt`, not reported by the worker. Implies
    /// `round_reported`; equally not an error.
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    round_interrupted: bool,
    /// Resident round view (name, `round_state`, latest report summary).
    #[serde(skip_serializing_if = "Option::is_none")]
    resident: Option<crate::run::resident::ResidentView>,
    /// The worker's open question (ADR 0004) satisfied the wait: answer it with
    /// `run answer` or pass it on with `run escalate`. Not an error; never
    /// grades as a failure under `--fail-on-error`.
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    asked: bool,
    /// Context-size threshold notice delivered by this wait. Absent unless
    /// this wait returned `context-size` for this run.
    #[serde(skip_serializing_if = "Option::is_none")]
    context_size_notice: Option<ContextNotice>,
    /// Every context-size notice delivered during this wait under
    /// `--ignore-context-notices`, in the order they arrived. Empty (omitted
    /// from the wire) for a default wait; the singular field above remains
    /// the notice that ended a default wait.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    context_size_notices: Vec<ContextNotice>,
    /// The default node's open question, whether or not it woke the wait.
    #[serde(skip_serializing_if = "Option::is_none")]
    open_ask: Option<crate::run::ask::OpenAskView>,
    #[serde(flatten, skip_serializing_if = "Option::is_none")]
    controls: Option<super::controls::ControlView>,
    #[serde(skip)]
    settled_control_error: bool,
    /// How the default node's most recent question ended.
    #[serde(skip_serializing_if = "Option::is_none")]
    last_ask: Option<crate::run::ask::LastAskView>,
}

#[derive(Serialize)]
struct CallerAgentView {
    state: &'static str,
    generation: u64,
    pi_session_id: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    session_path: Option<String>,
    reason: Option<String>,
    settled_generation: Option<u64>,
    settled_state: Option<&'static str>,
    current_generation: u64,
    control: &'static str,
}

fn caller_view(
    current: &CallerPiLifecycle,
    latched: Option<&CallerPiLifecycle>,
) -> CallerAgentView {
    let settled = latched.filter(|v| v.state.needs_attention());
    let state = match current.state {
        CallerPiState::Reserved => "reserved",
        CallerPiState::Started => "started",
        CallerPiState::Exited => "stopped-unmerged",
        CallerPiState::LaunchFailed => "launch-failed",
        CallerPiState::ControlUncertain => "control-unknown",
    };
    CallerAgentView {
        state,
        generation: current.generation,
        pi_session_id: current.pi_session_id.clone(),
        session_path: current.session_path.clone(),
        reason: settled
            .and_then(|v| v.reason.clone())
            .or_else(|| current.reason.clone()),
        settled_generation: settled.map(|v| v.generation),
        settled_state: settled.map(|v| match v.state {
            CallerPiState::Exited => "stopped-unmerged",
            CallerPiState::LaunchFailed => "launch-failed",
            CallerPiState::ControlUncertain => "control-unknown",
            CallerPiState::Started | CallerPiState::Reserved => unreachable!(),
        }),
        current_generation: current.generation,
        // A told exit describes that child; it is not a writer fence.
        control: if current.state == CallerPiState::Exited {
            "stopped"
        } else {
            "unknown"
        },
    }
}

#[derive(Serialize)]
struct WaitData {
    waited_ms: u64,
    condition: &'static str,
    /// The authoritative reason the wait loop returned. This is intentionally
    /// serialized from `Stop` itself rather than re-derived from run outcomes.
    outcome: Stop,
    runs: Vec<RunOutcome>,
}

/// Cheap recorded observations, never a claim that the worker is making progress.
/// Node timestamps describe projection writes, NOT file/commit/pane activity.
#[derive(Serialize)]
struct ProgressEvidence {
    run_age_secs: i64,
    node_updated_at: Option<jiff::Timestamp>,
    attempt: Option<u32>,
    prompt_signal: &'static str,
    telemetry: Option<taskfleet_core::TelemetryView>,
    telemetry_error: Option<String>,
    worktree_file_change: &'static str,
    last_commit: &'static str,
    pane: &'static str,
}

fn progress_evidence(paths: &RunPaths) -> Result<ProgressEvidence, CliError> {
    let node_id = NodeId::parse_str(DEFAULT_NODE_ID).expect("valid node id");
    let (manifest, node) = RunLock::with_shared_lock(&paths.lock(), || {
        Ok((read_manifest_opt(paths)?, read_node_opt(paths, &node_id)?))
    })
    .map_err(from_core)?;
    let manifest = manifest
        .ok_or_else(|| CliError::system("io_error", "manifest disappeared during check-in"))?;
    let (telemetry, telemetry_error) = match taskfleet_core::read_telemetry(paths, &node_id) {
        Ok(v) => (Some(v), None),
        Err(e) => (None, Some(e.to_string())),
    };
    Ok(ProgressEvidence {
        run_age_secs: jiff::Timestamp::now()
            .duration_since(manifest.created_at)
            .as_secs()
            .max(0),
        node_updated_at: node.as_ref().map(|n| n.updated_at),
        attempt: node.as_ref().map(|n| n.retry_attempts),
        prompt_signal: if node.as_ref().is_some_and(|n| n.awaiting_input.is_some()) {
            "awaiting-input-reported"
        } else if manifest
            .agent_selection
            .as_ref()
            .is_some_and(|s| s.selected.harness == "claude")
        {
            "not-observed-unknown"
        } else {
            "no-claude-hook-signal-unsupported"
        },
        telemetry,
        telemetry_error,
        worktree_file_change: "unavailable-not-sampled",
        last_commit: "unavailable-not-sampled",
        pane: "unavailable-not-sampled",
    })
}

/// Why the poll loop stopped.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "kebab-case")]
enum Stop {
    /// The wait condition (`--all`/`--any`) was satisfied.
    ConditionMet,
    /// `--timeout` elapsed first.
    TimedOut,
    /// Explicit interval return: the requested condition is still unmet.
    CheckIn,
    /// A live worker reached an unreported context-size notice.
    ContextSize,
}

impl Stop {
    const fn wire(self) -> &'static str {
        match self {
            Self::ConditionMet => "condition-met",
            Self::TimedOut => "timed-out",
            Self::CheckIn => "check-in",
            Self::ContextSize => "context-size",
        }
    }
}

pub fn run(args: Args<'_>) -> Result<(), CliError> {
    let condition = if args.any {
        Condition::Any
    } else {
        Condition::All
    };

    let root = crate::home::root_dir()?;

    // Validate + resolve every run up front so a malformed or unknown id is a
    // fast exit-1, never something we discover mid-poll. `run_paths_from_cli_arg` rejects a
    // malformed ULID (`invalid_run_id`); a well-formed id naming no run on disk
    // surfaces as `unknown_run` here.
    let mut runs: Vec<(String, RunPaths)> = Vec::with_capacity(args.run_ids.len());
    for run_id in &args.run_ids {
        let paths = if let Some(stores) = crate::store::active() {
            let (owner, id) = stores.selector(run_id, true)?;
            crate::run::run_paths_exact(stores.root(owner), &id)?
        } else {
            run_paths_from_cli_arg(&root, run_id)?
        };
        if current_status(&paths)?.is_none() {
            return Err(
                CliError::user("unknown_run", format!("no run with id {run_id}"))
                    .with_invalid_value(run_id),
            );
        }
        runs.push((run_id.clone(), paths));
    }

    let config = crate::config::Config::load()?;
    let context_thresholds = config.context.validated_thresholds()?.to_vec();
    let context_windows = config.context.windows.clone();

    let start = Instant::now();
    // `latched_stall[i]` is run `i`'s stall verdict AT THE POLL THAT ENDED THE
    // WAIT — the decision `wait_loop` actually acted on. `read_outcome` reuses it
    // rather than recomputing from a fresh probe, so the reported outcome (and
    // the exit code derived from it) can never disagree with the stop decision. A
    // stall verdict is not monotonic like a terminal status — a `run reattach` in
    // the gap between the settling poll and the outcome read could revive the
    // supervisor — so recomputing there would let the wait exit `0` on a
    // `pending` run it had just settled as stalled (a hole every reviewer
    // flagged).
    let (stop, latched_settle, delivered_notices) = wait_loop(
        &runs,
        condition,
        args.timeout,
        args.check_in,
        args.poll_interval,
        args.progress,
        args.mode == WaitMode::TerminalOnly,
        args.ignore_context_notices,
        &context_thresholds,
        &context_windows,
    )?;
    let waited_ms = start.elapsed().as_millis() as u64;

    // Build the final per-run summary, folding in each terminal node report and
    // the latched stall / attention verdict.
    let mut outcomes = Vec::with_capacity(runs.len());
    for (i, (run_id, paths)) in runs.iter().enumerate() {
        let mut latched = latched_settle[i].clone();
        if args.mode == WaitMode::TerminalOnly {
            // Keep current hints visible in the outcome, but do not call an
            // attention signal the reason this terminal-only wait settled.
            latched.awaiting_input = None;
            latched.caller = None;
            latched.ask = None;
            latched.control_error = None;
            latched.startup_woke = false;
            if let Some(hint) = latched.no_progress.as_mut() {
                hint.woke = false;
            }
            if let Some(hint) = latched.turn_error.as_mut() {
                hint.woke = false;
            }
            latched.context = None;
            latched.context_notice = None;
        }
        let mut outcome = read_outcome(&root, run_id, paths, latched)?;
        outcome
            .context_size_notices
            .clone_from(&delivered_notices[i]);
        if args.check_in.is_some() {
            outcome.progress_evidence = Some(progress_evidence(paths)?);
        }
        outcomes.push(outcome);
    }

    // Decide the exit code from the assembled outcomes:
    //   timeout                                     → 2
    //   --fail-on-error & any settled run
    //     failed/cancelled/stalled/attention        → 3
    //   otherwise                                   → 0
    // A timeout takes precedence over fail-on-error: the condition was never
    // met, so there is nothing to grade. A stalled run (stillborn or orphaned) or
    // an attention-required run (clean exit, no `run merge`) settled the wait
    // without ever finishing `done`, so each grades as a failure too.
    let exit_code: u8 = match stop {
        Stop::TimedOut => 2,
        Stop::CheckIn => 4,
        Stop::ContextSize => 5,
        Stop::ConditionMet
            if args.fail_on_error
                && any_settled_error(&outcomes, args.mode == WaitMode::TerminalOnly) =>
        {
            3
        }
        Stop::ConditionMet => 0,
    };

    let data = WaitData {
        waited_ms,
        condition: condition.wire(),
        outcome: stop,
        runs: outcomes,
    };
    emit(&data, args.spec, args.warnings)?;

    if exit_code == 0 {
        return Ok(());
    }
    // Non-zero-but-not-an-error: the data envelope is already on stdout. Flush
    // this process's buffered logs (process::exit skips the LogGuard's Drop)
    // then exit with the graded code.
    crate::cli::flush_logs();
    std::process::exit(i32::from(exit_code));
}

/// Poll until the condition is met or `--timeout` elapses. Returns the reason
/// the loop stopped **and** the per-run stall verdict from the poll that
/// ended the wait (`Vec` indexed like `runs`), so the caller can build outcomes
/// consistent with the decision the loop acted on (see [`run`]).
///
/// Cadence: the sleep between idle polls starts at [`BACKOFF_START`] (100ms)
/// and doubles each round up to [`BACKOFF_CAP`] (2s), unless `--poll-interval`
/// pins a fixed cadence. Every sleep is clamped to the remaining timeout
/// budget so the loop wakes right at the deadline rather than overshooting it
/// (keeps the reported `waited_ms` ≈ the requested timeout).
type DeliveredNotices = Vec<Vec<ContextNotice>>;
type WaitLoopReturn = (Stop, Vec<LatchedSettle>, DeliveredNotices);
type ProgressKey = (
    Status,
    Option<StallKind>,
    bool,
    Option<u64>,
    Option<u64>,
    Option<(u64, bool)>,
    Option<u64>,
    bool,
    bool,
    bool,
    Option<(Option<uuid::Uuid>, bool, bool)>,
);

#[allow(clippy::too_many_arguments)] // the poll options are existing independent CLI flags
fn wait_loop(
    runs: &[(String, RunPaths)],
    condition: Condition,
    timeout: Option<Duration>,
    check_in: Option<Duration>,
    poll_interval: Option<Duration>,
    progress: bool,
    terminal_only: bool,
    ignore_context_notices: bool,
    context_thresholds: &[u64],
    context_windows: &std::collections::BTreeMap<String, u64>,
) -> Result<WaitLoopReturn, CliError> {
    let start = Instant::now();
    // Wall-clock anchor for the startup-blocked wake: a wait wakes on that hint
    // only once a full grace has passed since the later of the attempt start
    // and this instant, so a re-wait never returns immediately on it.
    let wait_started_at = jiff::Timestamp::now();
    let mut backoff = poll_interval.unwrap_or(BACKOFF_START);
    // Progress transitions key on `(status, stall, attention)` so a healthy
    // `pending` run going stillborn/orphaned OR attention-required (status
    // unchanged) still emits one progress line.
    let mut prev: Vec<Option<ProgressKey>> = vec![None; runs.len()];
    let mut delivered_notices: DeliveredNotices = vec![Vec::new(); runs.len()];

    loop {
        let mut settled = 0usize;
        let mut settle_now: Vec<LatchedSettle> = vec![LatchedSettle::default(); runs.len()];
        // Sample the clock ONCE per poll and share it across every run in this
        // iteration, so a multi-run wait grades all runs' grace windows against
        // the same `now` (rather than a per-run drift as the loop walks the
        // list). Passed into `current_settle` so the settle predicate stays
        // deterministic and test-injectable through `stall_kind`.
        let now = jiff::Timestamp::now();
        for (i, (run_id, paths)) in runs.iter().enumerate() {
            let settle = current_settle(
                paths,
                now,
                wait_started_at,
                context_thresholds,
                context_windows,
            )?
            .ok_or_else(|| {
                // A run dir validated at entry but its manifest vanished
                // mid-poll: report it rather than spin forever.
                CliError::system(
                    "io_error",
                    format!("run {run_id} manifest disappeared while waiting"),
                )
            })?;
            settle_now[i] = LatchedSettle {
                stall: settle.stall,
                attention: settle.attention,
                attention_reason: settle.attention_reason,
                awaiting_input: settle.awaiting_input.clone(),
                caller: settle.caller.clone(),
                round: settle.round,
                round_interrupted: settle.round_interrupted,
                ask: settle.ask,
                startup: settle.startup.clone(),
                startup_woke: settle.startup_woke,
                no_progress: settle.no_progress.clone(),
                turn_error: settle.turn_error.clone(),
                control_error: settle
                    .controls
                    .as_ref()
                    .and_then(super::controls::ControlView::wake_error),
                controls: settle.controls.clone(),
                context: settle.context.clone(),
                context_notice: None,
                context_only: false,
                other_settled: false,
            };
            // A run is settled when it reaches a terminal status, OR when it is
            // stalled (a supervisor that died — before creating any node, or
            // mid-run — can never make the run terminal on its own), OR when it is
            // attention-required (the worker exited cleanly but skipped `run
            // merge`, so nothing will drive it terminal either). Waiting for
            // `is_terminal()` alone would block the whole timeout in every one of
            // those cases (issues `run-wait-stillborn-run-not-detected`,
            // `run-wait-still`, `attention-required-run-surface`).
            let other_settled = settle.status.is_terminal()
                || (!terminal_only
                    && (settle.stall.is_some()
                        || settle.attention
                        || settle.round.is_some()
                        || settle.ask.is_some()
                        || settle_now[i].control_error.is_some()
                        || settle
                            .controls
                            .as_ref()
                            .is_some_and(|c| c.pending_dialog.is_some())
                        || settle.startup_woke
                        || settle.no_progress.as_ref().is_some_and(|h| h.woke)
                        || settle.turn_error.as_ref().is_some_and(|h| h.woke)
                        || settle.awaiting_input.is_some()
                        || settle
                            .caller
                            .as_ref()
                            .is_some_and(|c| c.state.needs_attention())));
            let context_settled =
                !ignore_context_notices && !terminal_only && settle.context.is_some();
            if other_settled || context_settled {
                settled += 1;
            }
            settle_now[i].context_only = context_settled && !other_settled;
            settle_now[i].other_settled = other_settled;
            let key = (
                settle.status,
                settle.stall,
                settle.attention,
                settle.round,
                settle.awaiting_input.as_ref().map(|v| v.event_seq),
                settle
                    .caller
                    .as_ref()
                    .map(|c| (c.generation, c.state.needs_attention())),
                settle.ask,
                settle.startup.is_some(),
                settle.no_progress.is_some(),
                settle.turn_error.is_some(),
                settle.controls.as_ref().map(|c| {
                    (
                        c.pending_dialog.as_ref().map(|d| d.id),
                        c.transport_lost,
                        c.reconnect_unverified,
                    )
                }),
            );
            if progress && prev[i] != Some(key) {
                emit_progress(run_id, &settle);
            }
            prev[i] = Some(key);
        }

        // With `--ignore-context-notices` every pending notice is claimed and
        // told now, even when another run or the same run settles this poll:
        // the wait continues, and a notice must neither end it nor be lost
        // beside a settlement. Each claim is durable, so a restarted wait
        // cannot tell the same threshold again.
        if ignore_context_notices {
            for (i, (run_id, paths)) in runs.iter().enumerate() {
                let Some(pending) = settle_now[i].context.clone() else {
                    continue;
                };
                if let Some(notice) =
                    claim_context_notice(paths, &pending, context_thresholds, context_windows)?
                {
                    emit_context_notice(run_id, &notice);
                    delivered_notices[i].push(notice);
                }
            }
        }
        let mut met = match condition {
            Condition::All => settled == runs.len(),
            Condition::Any => settled >= 1,
        };
        let context_wins = !ignore_context_notices
            && met
            && match condition {
                Condition::Any => {
                    !settle_now.iter().any(|latched| latched.other_settled)
                        && settle_now.iter().any(|latched| latched.context_only)
                }
                Condition::All => settle_now.iter().any(|latched| latched.context_only),
            };
        if context_wins {
            let mut claimed_any = false;
            for (i, (_, paths)) in runs.iter().enumerate() {
                if !settle_now[i].context_only {
                    continue;
                }
                let Some(pending) = settle_now[i].context.clone() else {
                    continue;
                };
                if let Some(notice) =
                    claim_context_notice(paths, &pending, context_thresholds, context_windows)?
                {
                    settle_now[i].context_notice = Some(notice);
                    claimed_any = true;
                } else {
                    settle_now[i].context_only = false;
                    settle_now[i].context = None;
                }
            }
            if claimed_any {
                return Ok((Stop::ContextSize, settle_now, delivered_notices));
            }
            // Another waiter claimed the threshold between this poll and our
            // exclusive claim. Re-poll rather than reporting an empty notice.
            met = false;
        }
        if met {
            return Ok((Stop::ConditionMet, settle_now, delivered_notices));
        }
        if let Some(stop) = deadline_stop(timeout, check_in, start.elapsed()) {
            return Ok((stop, settle_now, delivered_notices));
        }

        // Clamp to both deadlines; timeout is checked first on an equal deadline.
        let deadline = match (timeout, check_in) {
            (Some(a), Some(b)) => Some(a.min(b)),
            (a, b) => a.or(b),
        };
        let sleep_dur = match deadline {
            Some(t) => backoff.min(t.saturating_sub(start.elapsed())),
            None => backoff,
        };
        if sleep_dur.is_zero() {
            // Sub-millisecond budget left: yield briefly so we don't busy-spin
            // before the next iteration trips the timeout check above.
            std::thread::sleep(Duration::from_millis(1));
        } else {
            std::thread::sleep(sleep_dur);
        }
        if poll_interval.is_none() {
            backoff = (backoff * 2).min(BACKOFF_CAP);
        }
    }
}

// Choose by requested deadlines, not which elapsed check runs first: a delayed
// poll that overshoots both must still report the earlier check-in correctly.
fn deadline_stop(
    timeout: Option<Duration>,
    check_in: Option<Duration>,
    elapsed: Duration,
) -> Option<Stop> {
    if timeout.is_some_and(|t| elapsed >= t && check_in.is_none_or(|c| t <= c)) {
        Some(Stop::TimedOut)
    } else if check_in.is_some_and(|c| elapsed >= c) {
        Some(Stop::CheckIn)
    } else {
        None
    }
}

/// Read a run's current `manifest.status` under the shared lock. `None` when
/// the run dir holds no manifest (unknown/uninitialized run). Holding
/// `LOCK_SH` keeps the single-file read consistent with a concurrent reducer.
fn current_status(paths: &RunPaths) -> Result<Option<Status>, CliError> {
    RunLock::with_shared_lock(&paths.lock(), || {
        Ok(read_manifest_opt(paths)?.map(|m| m.status))
    })
    .map_err(from_core)
}

/// One poll's settle snapshot: the run's `manifest.status`, its read-time stall
/// verdict — [`StallKind::Stillborn`] (supervisor dead before any node) or
/// [`StallKind::Orphaned`] (supervisor died mid-run, ≥1 node, idle past the
/// grace), or `None` for a healthy run — and whether the reporting node is
/// *attention-required* (a clean worker exit that skipped `run merge`,
/// design.md §2.5 / A5). All decided as ONE consistent snapshot under the shared
/// lock — the supervisor-pid probe and the node read do not participate in the
/// projection guards, but reading them inside the lock keeps `status`, the stall
/// verdict, and the attention verdict from disagreeing (mirrors `run show`).
struct Settle {
    status: Status,
    /// Effective wire status (`handed-over` for a completed handover whose
    /// on-disk terminal status stays `done`).
    effective_status: &'static str,
    stall: Option<StallKind>,
    /// The reporting node exited cleanly but is still non-terminal — it skipped
    /// `run merge`. A durable told fact ([`taskfleet_core::Node::worker_exit`]), not a
    /// timing guess, so it settles the wait immediately rather than blocking the
    /// whole `--timeout`. Checked with precedence OVER `stall`: a clean-exited
    /// worker is attention-required (manual finish) even if its supervisor later
    /// died, which would otherwise read as `orphaned` (`run reattach`).
    attention: bool,
    /// Why the node needs attention (see [`crate::run::attention::node_attention`]).
    attention_reason: Option<&'static str>,
    /// Exact explicit decision generation whose durable grace has elapsed.
    awaiting_input: Option<AwaitingInput>,
    caller: Option<CallerPiLifecycle>,
    /// Resident only: event seq of the open round report (ADR 0003). Settles
    /// the wait immediately, with no awaiting-input grace.
    round: Option<u64>,
    /// Whether that open round was ended by `run interrupt`.
    round_interrupted: bool,
    /// Id of an open question that is neither escalated nor past its
    /// deadline (ADR 0004). Settles the wait immediately, with no grace: the
    /// worker is blocked and the reader is its parent.
    ask: Option<u64>,
    /// The live worker has not reached its first turn (see
    /// [`crate::run::startup`]); lowest precedence.
    startup: Option<crate::run::startup::StartupBlockedView>,
    /// Whether that hint wakes this wait now ([`crate::run::startup::wakes_wait`]).
    startup_woke: bool,
    /// The live worker has made no observable progress for the interval (see
    /// [`crate::run::no_progress`]); below startup-blocked and turn-error.
    no_progress: Option<NoProgress>,
    /// The live worker stopped on an errored model turn (see
    /// [`crate::run::turn_error`]); below startup-blocked.
    turn_error: Option<TurnError>,
    controls: Option<super::controls::ControlView>,
    context: Option<PendingContext>,
}

/// A live worker's highest unreported context notice observed in one poll.
#[derive(Clone)]
struct PendingContext {
    threshold: context::EffectiveThreshold,
    window: Option<u64>,
}

/// A visible turn-error hint and whether it wakes this wait now
/// ([`crate::run::turn_error::LastTurnError::wakes_wait`]).
#[derive(Clone)]
struct TurnError {
    view: crate::run::turn_error::TurnErrorView,
    woke: bool,
}

/// A visible no-progress hint and whether it wakes this wait now
/// ([`crate::run::no_progress::wakes_wait`]).
#[derive(Clone)]
struct NoProgress {
    view: crate::run::no_progress::NoProgressView,
    woke: bool,
}

/// The two non-terminal settle verdicts a poll can latch for a run — the stall
/// kind (if any) and whether it is attention-required — carried from the poll
/// that ended the wait through to [`read_outcome`], so the reported outcome
/// reflects the decision [`wait_loop`] acted on rather than a fresh probe a
/// concurrent `run reattach` / `run merge` could have flipped.
#[allow(clippy::struct_excessive_bools)] // independent latched settle facts
#[derive(Clone, Default)]
struct LatchedSettle {
    stall: Option<StallKind>,
    attention: bool,
    attention_reason: Option<&'static str>,
    awaiting_input: Option<AwaitingInput>,
    caller: Option<CallerPiLifecycle>,
    round: Option<u64>,
    round_interrupted: bool,
    ask: Option<u64>,
    startup: Option<crate::run::startup::StartupBlockedView>,
    startup_woke: bool,
    no_progress: Option<NoProgress>,
    turn_error: Option<TurnError>,
    controls: Option<super::controls::ControlView>,
    control_error: Option<&'static str>,
    context: Option<PendingContext>,
    context_notice: Option<ContextNotice>,
    context_only: bool,
    other_settled: bool,
}

/// Read a run's [`Settle`] snapshot under the shared lock. `None` when the run
/// dir holds no manifest (unknown/uninitialized run). `now` is passed in (one
/// value per poll — see [`wait_loop`]) rather than sampled here, so the settle
/// decision is deterministic and every run in a multi-run poll shares one clock.
///
/// The shared lock gives a consistent *manifest/projection* snapshot; it does
/// NOT make the supervisor liveness probe transactionally consistent with the
/// manifest (the pid file is removed without the lock, and process death is
/// unsynchronized). The probe is read here so it is as fresh as the manifest it
/// sits beside — a best-effort point-in-time hint, not a welded pairing.
fn current_settle(
    paths: &RunPaths,
    now: jiff::Timestamp,
    wait_started_at: jiff::Timestamp,
    context_thresholds: &[u64],
    context_windows: &std::collections::BTreeMap<String, u64>,
) -> Result<Option<Settle>, CliError> {
    RunLock::with_shared_lock(&paths.lock(), || {
        let Some(m) = read_manifest_opt(paths)? else {
            return Ok(None);
        };
        let supervisor = SupervisorView::probe(paths);
        // Read the reporting node in the same shared-lock window so its
        // `worker_exit` fact and the manifest `status` form one consistent
        // snapshot (state-integrity invariant 3). A run with no `n-0001` node
        // yet, or a node still running, simply is not attention-required.
        let node_id =
            NodeId::parse_str(DEFAULT_NODE_ID).expect("DEFAULT_NODE_ID is a valid node id");
        let node = read_node_opt(paths, &node_id)?;
        let open = node.as_ref().and_then(|n| n.awaiting_input.as_deref());
        let awaiting_input = open
            .filter(|open| crate::run::awaiting_input::is_escalated(open.opened_at, now))
            .cloned();
        let caller = if m.agent_owner == AgentOwner::Caller {
            node.as_ref().and_then(|n| n.caller_pi_lifecycle.clone())
        } else {
            None
        };
        let attention_reason = node
            .as_ref()
            .and_then(crate::run::attention::node_attention)
            .map(|(reason, _)| reason);
        let attention = attention_reason.is_some();
        let open_round = node
            .as_ref()
            .filter(|n| !n.status.is_terminal())
            .and_then(|n| n.resident.as_deref())
            .and_then(taskfleet_core::ResidentState::open_round);
        let round = open_round.map(|r| r.event_seq);
        let round_interrupted = open_round.is_some_and(|r| r.interrupted);
        let ask = node
            .as_ref()
            .filter(|n| !n.status.is_terminal())
            .and_then(|n| n.open_ask.as_deref())
            .filter(|o| o.escalated_at.is_none() && now < o.expires_at)
            .map(|o| o.ask_id);
        // Resolve attention-over-stall precedence HERE (design.md §2.5), at snapshot
        // construction — not only in `read_outcome` — so the `--progress` JSONL and
        // the settled-count decision agree with the final outcome. A clean-exited
        // worker whose supervisor also died must read attention (manual finish), not
        // orphaned (`run reattach`), on every surface. A caller Pi stop is
        // different: retain a concurrent supervisor stall alongside the told
        // stop, so the waiting agent also sees recovery context.
        let stall = if attention {
            None
        } else {
            stall_kind(
                m.status,
                // Indeterminate supervisor states must not settle a wait as
                // stalled — see `SupervisorView::presumed_working`.
                supervisor.presumed_working(),
                m.node_count,
                m.created_at,
                m.updated_at,
                now,
            )
        };
        // Startup-blocked, lowest precedence: never alongside attention, a
        // stall, a confirmed-dead supervisor, an open round, or a caller stop.
        let startup_since = node.as_ref().and_then(|n| {
            crate::run::startup::detect(
                paths,
                &m,
                n,
                attention
                    || stall.is_some()
                    || !supervisor.presumed_working()
                    || round.is_some()
                    || caller.is_some(),
                now,
            )
        });
        let startup_woke = startup_since
            .is_some_and(|since| crate::run::startup::wakes_wait(since, wait_started_at, now));
        let startup = startup_since.zip(node.as_ref()).map(|(since, n)| {
            crate::run::startup::StartupBlockedView::build(m.run_id.as_str(), n, since, now)
        });
        // Turn error: the same exclusions as startup-blocked, and never
        // alongside it.
        let errored = node.as_ref().and_then(|n| {
            crate::run::turn_error::detect(
                paths,
                &m,
                n,
                attention
                    || stall.is_some()
                    || !supervisor.presumed_working()
                    || round.is_some()
                    || caller.is_some()
                    || startup_since.is_some(),
                now,
            )
        });
        let turn_error = errored.zip(node.as_ref()).map(|(error, n)| TurnError {
            view: crate::run::turn_error::TurnErrorView::build(&m, n, &error, now),
            woke: error.wakes_wait(wait_started_at, now),
        });
        // No progress, lowest precedence of all: the same exclusions as
        // startup-blocked, and never alongside it or a turn error.
        let silent_since = node.as_ref().and_then(|n| {
            crate::run::no_progress::detect(
                paths,
                &m,
                n,
                attention
                    || stall.is_some()
                    || !supervisor.presumed_working()
                    || round.is_some()
                    || caller.is_some()
                    || startup_since.is_some()
                    || turn_error.is_some(),
                now,
            )
        });
        let no_progress = silent_since
            .zip(node.as_ref())
            .map(|(since, n)| NoProgress {
                view: crate::run::no_progress::NoProgressView::build(&m, n, since, now),
                woke: crate::run::no_progress::wakes_wait(since, wait_started_at, now),
            });
        let controls = super::controls::view(paths, &m, node.as_ref(), now)?;
        let effective_status = crate::run::effective_status_kebab(
            m.status,
            node.as_ref().and_then(|n| n.last_report.as_ref()),
        );
        let context = node
            .as_ref()
            .filter(|n| {
                !m.status.is_terminal()
                    && matches!(n.status, Status::Pending | Status::Running)
                    && n.worker_exit.is_none()
            })
            .and_then(|n| {
                let stored = n
                    .context
                    .as_deref()
                    .filter(|context| context.attempt == n.retry_attempts)?;
                let window = context::context_window(stored, |model| {
                    context::window_from_map(context_windows, model)
                });
                let threshold =
                    context::next_pending_threshold(stored, context_thresholds, window)?;
                Some(PendingContext { threshold, window })
            });
        Ok(Some(Settle {
            status: m.status,
            effective_status,
            context,
            controls,
            stall,
            attention,
            attention_reason,
            awaiting_input,
            caller,
            round,
            round_interrupted,
            ask,
            startup,
            startup_woke,
            no_progress,
            turn_error,
        }))
    })
    .map_err(from_core)
}

/// Durably claim every pending context notice under the exclusive run lock.
/// Rechecks the current node so a concurrent waiter or a compaction that
/// already occurred cannot duplicate a notice. The highest pending notice is
/// returned; lower pending thresholds are claimed as given with it. Returns
/// the built notice only when this call recorded a claim.
fn claim_context_notice(
    paths: &RunPaths,
    pending: &PendingContext,
    thresholds: &[u64],
    windows: &std::collections::BTreeMap<String, u64>,
) -> Result<Option<ContextNotice>, CliError> {
    let guard = RunLock::acquire(&paths.lock()).map_err(from_core)?;
    let lock = guard.witness();
    taskfleet_core::replay_unapplied_unlocked(&lock, paths).map_err(from_core)?;
    let manifest = read_manifest_opt(paths).map_err(from_core)?;
    let node_id = context::default_node_id();
    let node = read_node_opt(paths, &node_id).map_err(from_core)?;
    let (Some(manifest), Some(node)) = (manifest, node) else {
        return Ok(None);
    };
    if manifest.status.is_terminal() || node.status.is_terminal() || node.worker_exit.is_some() {
        return Ok(None);
    }
    let Some(stored) = node
        .context
        .as_deref()
        .filter(|context| context.attempt == node.retry_attempts)
    else {
        return Ok(None);
    };
    let window = context::context_window(stored, |model| context::window_from_map(windows, model))
        .or(pending.window);
    let pending_thresholds = context::pending_thresholds(stored, thresholds, window);
    if !pending_thresholds
        .iter()
        .any(|entry| entry.threshold == pending.threshold.threshold)
    {
        return Ok(None);
    }
    let highest = *pending_thresholds
        .last()
        .expect("checked that the latched threshold is pending");
    for entry in &pending_thresholds {
        let key = format!(
            "context-notice:{}:{}:{}:{}",
            paths.run_id.as_str(),
            node.node_id.as_str(),
            node.retry_attempts,
            entry.threshold
        );
        taskfleet_core::append_and_apply_unlocked(
            &lock,
            paths,
            "node.context_notice",
            Some(&node_id),
            Some(&key),
            serde_json::json!({
                "attempt": node.retry_attempts,
                "threshold": entry.threshold,
            }),
        )
        .map_err(from_core)?;
    }
    let context_snapshot = stored.clone();
    let worktree = node.worktree_path.clone();
    let base_sha = node.base_sha.clone();
    drop(guard);
    let notice = context::notice(
        &context_snapshot,
        highest.threshold,
        highest.kind,
        window,
        context::last_commit_at(worktree.as_deref(), base_sha.as_deref()),
    );
    Ok(Some(notice))
}

/// Assemble one run's terminal outcome: its `manifest.status` plus the
/// outcome fields folded from the default node's terminal `node.report`
/// (`summary`, the confirmed-`run merge` marker via the typed report origin,
/// and — for a failed/cancelled settle — a best-effort `error` reason). The manifest and
/// node projections are read in a single shared-lock window so the status and
/// the report it implies cannot disagree (state-integrity invariant 3).
///
/// `latched` is the stall + attention verdict from the poll that ended the wait
/// — the caller passes it in rather than having this function recompute it, so
/// the outcome (and the exit code) reflect the decision `wait_loop` acted on, not
/// a fresh probe that a concurrent `run reattach` / `run merge` could have
/// flipped.
fn read_outcome(
    home_root: &std::path::Path,
    run_id: &str,
    paths: &RunPaths,
    latched: LatchedSettle,
) -> Result<RunOutcome, CliError> {
    let node_id = NodeId::parse_str(DEFAULT_NODE_ID).expect("DEFAULT_NODE_ID is a valid node id");
    // Read every field the outcome needs — status, the terminal report, and the
    // git-verification inputs (source repo/branch, worker branch/base_sha) — in
    // ONE shared-lock window so the status and the projections that explain it
    // cannot disagree (state-integrity invariant 3). The git shell-out that
    // computes `landed` runs AFTER the lock is released (below): holding the
    // flock across a subprocess would serialize every reader behind git.
    let git_inputs = RunLock::with_shared_lock(&paths.lock(), || {
        let manifest = read_manifest_opt(paths)?;
        let node = read_node_opt(paths, &node_id)?;
        let retained_nodes = if manifest.as_ref().is_some_and(|m| m.status.is_terminal()) {
            crate::run::retained::read_nodes(paths, crate::run::retained::MissingNodesDir::Empty)?
        } else {
            Vec::new()
        };
        let resident = manifest
            .as_ref()
            .and_then(|m| crate::run::resident::view(m, node.as_ref()));
        let ask_views = node.as_ref().map_or_default(|n| {
            crate::run::ask::views(paths.run_id.as_str(), n, jiff::Timestamp::now())
        });
        Ok(GitInputs {
            resident,
            ask_views,
            retained_manifest: manifest.clone(),
            retained_nodes,
            status: manifest.as_ref().map(|m| m.status),
            source_repo: manifest.as_ref().and_then(|m| m.source_repo.clone()),
            source_branch: manifest.as_ref().and_then(|m| m.source_branch.clone()),
            worktree_path: node.as_ref().and_then(|n| n.worktree_path.clone()),
            branch: node.as_ref().and_then(|n| n.branch.clone()),
            base_sha: node.as_ref().and_then(|n| n.base_sha.clone()),
            // Attention resume-context inputs, read in the SAME shared-lock window
            // so the told clean-exit fact is consistent with the status above.
            worker_exit: node.as_ref().and_then(|n| n.worker_exit),
            agent_pid: node.as_ref().and_then(|n| n.agent_pid),
            caller: if manifest
                .as_ref()
                .is_some_and(|m| m.agent_owner == AgentOwner::Caller)
            {
                node.as_ref().and_then(|n| n.caller_pi_lifecycle.clone())
            } else {
                None
            },
            awaiting_input: node
                .as_ref()
                .and_then(|n| n.awaiting_input.as_deref().cloned()),
            report: node.and_then(|n| n.last_report),
        })
    })
    .map_err(from_core)?;

    let status = git_inputs.status.ok_or_else(|| {
        CliError::system(
            "io_error",
            format!("run {run_id} manifest disappeared while waiting"),
        )
    })?;
    let report = git_inputs.report.clone();
    let git = crate::git::repo::Git::with_bin(crate::supervise::cleanup::git_bin());
    let preserved_work = git_inputs
        .retained_manifest
        .as_ref()
        .map_or_else(Vec::new, |manifest| {
            git_inputs
                .retained_nodes
                .iter()
                .filter_map(|node| crate::run::retained::observe_terminal(manifest, node, &git))
                .map(|observation| observation.view)
                .collect()
        });

    // Git-verified `landed` (issue `landing-signal-reliable-after-rebase`): the
    // rebase-robust signal the caller should trust instead of hand-rolling
    // `git merge-base --is-ancestor`. Computed outside the shared lock.
    let manifest_for_landing = git_inputs.retained_manifest.as_ref();
    let signal = manifest_for_landing.map_or_else(
        || {
            crate::run::landed::landing_signal(
                &crate::run::landed::LandingInputs {
                    source_repo: git_inputs.source_repo.as_deref(),
                    source_branch: git_inputs.source_branch.as_deref(),
                    worktree_path: git_inputs.worktree_path.as_deref(),
                    branch: git_inputs.branch.as_deref(),
                    base_sha: git_inputs.base_sha.as_deref(),
                    report: report.as_ref(),
                },
                &crate::supervise::cleanup::git_bin(),
            )
        },
        |manifest| {
            crate::run::landed::landing_signal_for_run(
                home_root,
                manifest,
                &crate::run::landed::LandingInputs {
                    source_repo: git_inputs.source_repo.as_deref(),
                    source_branch: git_inputs.source_branch.as_deref(),
                    worktree_path: git_inputs.worktree_path.as_deref(),
                    branch: git_inputs.branch.as_deref(),
                    base_sha: git_inputs.base_sha.as_deref(),
                    report: report.as_ref(),
                },
                &crate::supervise::cleanup::git_bin(),
            )
        },
    );
    let effective_status = crate::run::effective_status_kebab(status, report.as_ref());
    let handed_over = effective_status == "handed-over";

    // `merged` reads the same confirmed-merge truth as the reducer, the `landed`
    // fallback, and the supervisor teardown gate: the typed `ReportOrigin::RunMerge`
    // (issue `retire-via-string`), with the legacy `via: "explicit-merge"` string
    // honored only for a legacy report carrying no `origin` field. An agent-authored
    // report (normalized to an `Agent` origin by `node report`) can no longer flip
    // `merged` on a forged `via` string alone.
    let merged = report
        .as_ref()
        .is_some_and(taskfleet_core::ReportOrigin::report_is_confirmed_merge);
    let summary = report
        .as_ref()
        .and_then(|r| r.get("summary"))
        .and_then(Value::as_str)
        .map(str::to_string);
    // A non-terminal verdict (stall / attention) is only reported if the run did
    // NOT reach a terminal status: if a `run reattach` / `run merge` terminalized
    // the run in the gap between the settling poll and this read, its real
    // terminal status is the truth and the hint must not contradict it. In the
    // common case the run is still `pending`/`running` and the latched verdict
    // stands. Attention-required takes precedence over a stall: a worker that
    // exited cleanly needs a manual finish (`run merge`), not `run reattach`, even
    // if its supervisor also died (which would otherwise read as `orphaned`).
    let attention_required = !status.is_terminal() && latched.attention;
    let stall = if status.is_terminal() || attention_required {
        None
    } else {
        latched.stall
    };
    let stalled = stall.is_some();
    let settled_caller = !status.is_terminal()
        && latched
            .caller
            .as_ref()
            .is_some_and(|c| c.state.needs_attention());
    let caller_agent = git_inputs.caller.as_ref().map(|c| {
        caller_view(
            c,
            if status.is_terminal() {
                None
            } else {
                latched.caller.as_ref()
            },
        )
    });
    let settled_awaiting_input = !status.is_terminal() && latched.awaiting_input.is_some();
    // Preserve the exact generation that woke the wait. On timeout or when an
    // unrelated `--any` sibling settled, still expose the current open request
    // immediately even if its grace has not elapsed.
    let open = if status.is_terminal() {
        None
    } else {
        latched
            .awaiting_input
            .as_ref()
            .or(git_inputs.awaiting_input.as_ref())
    };
    let awaiting_input = open.is_some();
    // Startup-blocked: visible whenever the settling poll saw it on a
    // non-terminal run, and the reason for the settle only when it woke it.
    let startup_blocked_detail = if status.is_terminal() {
        None
    } else {
        latched.startup.clone()
    };
    let settled_startup_blocked = startup_blocked_detail.is_some() && latched.startup_woke;
    let (no_progress_detail, settled_no_progress) = match &latched.no_progress {
        Some(hint) if !status.is_terminal() => (Some(hint.view.clone()), hint.woke),
        _ => (None, false),
    };
    let (turn_error_detail, settled_turn_error) = match &latched.turn_error {
        Some(hint) if !status.is_terminal() => (Some(hint.view.clone()), hint.woke),
        _ => (None, false),
    };
    // `error` explains a non-`done` settle. For failed/cancelled the §7.3 report
    // has no dedicated error field, so surface the cancel `reason` when present;
    // for a stalled settle (a `pending`/`running` run graded as a failure under
    // `--fail-on-error`) synthesize a structured reason — distinct per stall
    // kind — so a JSON grader can tell "supervisor never started" from
    // "supervisor died mid-run" from "worker skipped run merge" without
    // re-deriving it.
    let report_only = status == Status::Done && !merged;
    let mut controls = latched.controls;
    if let Some(view) = controls.as_mut().filter(|_| status.is_terminal()) {
        view.close_dialogs();
    }
    let control_error = latched.control_error.filter(|_| !status.is_terminal());
    let error = if handed_over {
        None
    } else if report_only && !preserved_work.is_empty() {
        Some(
            "done run still owns worktree or branch; inspect preserved_work in run show/wait, then remove it with run discard"
                .to_string(),
        )
    } else if settled_caller {
        latched.caller.as_ref().and_then(|c| c.reason.clone())
    } else if attention_required {
        Some(
            latched
                .attention_reason
                .unwrap_or(crate::run::attention::ATTENTION_REASON)
                .to_string(),
        )
    } else if let Some(kind) = stall {
        Some(stall_reason(kind).to_string())
    } else if settled_awaiting_input {
        Some(crate::run::awaiting_input::AWAITING_INPUT_REASON.to_string())
    } else if settled_startup_blocked {
        Some(crate::run::startup::REASON.to_string())
    } else if let Some(detail) = turn_error_detail.as_ref().filter(|_| settled_turn_error) {
        Some(detail.reason.to_string())
    } else if settled_no_progress {
        Some(crate::run::no_progress::REASON.to_string())
    } else if let Some(reason) = control_error {
        Some(reason.to_string())
    } else if matches!(status, Status::Failed | Status::Cancelled) {
        report
            .as_ref()
            .and_then(|r| r.get("reason"))
            .and_then(Value::as_str)
            .map(str::to_string)
    } else {
        None
    };
    // The full resume context for an attention-required outcome, so an AI caller
    // that unblocks on `attention_required` drives `run merge` from the worktree
    // without a second `run show` (design.md §2.5, AI-first contract). The told
    // clean exit that SET `attention_required` is normally still present; if a
    // race cleared it, degrade to no block (the `error` reason still explains the
    // outcome). Uses the run's resolved id so the hint's `run merge <id>` is exact.
    let attention = if attention_required {
        git_inputs.worker_exit.as_ref().map(|exit| {
            crate::run::attention::AttentionView::build_for(
                latched
                    .attention_reason
                    .unwrap_or(crate::run::attention::ATTENTION_REASON),
                paths.run_id.as_str(),
                jiff::Timestamp::now(),
                exit,
                git_inputs.agent_pid,
                git_inputs.worktree_path.clone(),
                git_inputs.source_branch.clone(),
            )
        })
    } else {
        None
    };
    // Surface the supervisor's stranded-work signal verbatim (present only on an
    // `agent-died` failed report whose branch has unmerged commits ahead of
    // source). A caller reads `recoverable_work.recoverable` to decide whether to
    // salvage; the block is otherwise absent. Gated on a `failed` status: the
    // supervisor only ever stamps it on the failed-synthesis path, so a block on
    // a `done`/`cancelled` report is stale or spoofed and must not be surfaced (a
    // regular agent report can carry unknown fields — the validator permits them).
    let awaiting_input_detail = open.map(|open| {
        crate::run::awaiting_input::AwaitingInputView::build(open, jiff::Timestamp::now())
    });
    let recoverable_work = if matches!(status, Status::Failed) {
        report
            .as_ref()
            .and_then(|r| r.get("recoverable_work"))
            .filter(|v| v.is_object())
            .cloned()
    } else {
        None
    };

    let model_launch = git_inputs
        .retained_manifest
        .map_or_default(|m| m.model_launch);
    Ok(RunOutcome {
        progress_evidence: None,
        run_id: run_id.to_string(),
        status: effective_status,
        model_refusal: model_launch.refusal,
        model_refusal_history: model_launch.refusal_history,
        merged,
        report_only,
        preserved_work,
        landed: signal.landed,
        landed_method: signal.method.wire(),
        stalled,
        attention_required,
        awaiting_input,
        awaiting_input_detail,
        settled_awaiting_input,
        startup_blocked: startup_blocked_detail.is_some(),
        startup_blocked_detail,
        settled_startup_blocked,
        no_progress: no_progress_detail.is_some(),
        no_progress_detail,
        settled_no_progress,
        turn_error: turn_error_detail.is_some(),
        turn_error_detail,
        settled_turn_error,
        attention,
        summary,
        error,
        recoverable_work,
        caller_agent,
        round_reported: !status.is_terminal() && latched.round.is_some(),
        // Latched with the round that settled the wait, so a resume that
        // closes it before this read cannot relabel the wake.
        round_interrupted: !status.is_terminal()
            && latched.round.is_some()
            && latched.round_interrupted,
        resident: git_inputs.resident,
        controls,
        context_size_notice: if status.is_terminal() {
            None
        } else {
            latched.context_notice.clone()
        },
        context_size_notices: Vec::new(),
        settled_control_error: control_error.is_some(),
        asked: !status.is_terminal() && latched.ask.is_some(),
        open_ask: if status.is_terminal() {
            None
        } else {
            git_inputs.ask_views.0
        },
        last_ask: git_inputs.ask_views.1,
    })
}

/// The structured `error` reason for a stalled outcome, distinct per stall kind
/// so a JSON grader (and the human text line) can tell the two supervisor-death
/// shapes apart. Both point the caller at `run reattach` to revive the
/// supervisor, which then rolls the run up or fails it via the no-worker /
/// agent-death backstops.
fn stall_reason(kind: StallKind) -> &'static str {
    match kind {
        StallKind::Stillborn => "supervisor died before creating any worker node",
        StallKind::Orphaned => "supervisor died mid-run; work is stranded and cannot be rolled up",
    }
}

/// The run/node fields `read_outcome` reads under the shared lock before
/// computing `landed` outside it. Bundling them keeps the single consistent
/// snapshot (invariant 3) explicit and lets the git shell-out run lock-free.
struct GitInputs {
    resident: Option<crate::run::resident::ResidentView>,
    ask_views: (
        Option<crate::run::ask::OpenAskView>,
        Option<crate::run::ask::LastAskView>,
    ),
    retained_manifest: Option<taskfleet_core::Manifest>,
    retained_nodes: Vec<taskfleet_core::Node>,
    status: Option<Status>,
    source_repo: Option<String>,
    source_branch: Option<String>,
    worktree_path: Option<String>,
    branch: Option<String>,
    base_sha: Option<String>,
    /// The reporting node's told worker exit — the fact that drives the attention
    /// verdict, read in the same shared-lock window as `status`.
    worker_exit: Option<WorkerExit>,
    /// The reporting node's last-observed worker pid, for the attention resume
    /// context.
    agent_pid: Option<i32>,
    awaiting_input: Option<taskfleet_core::AwaitingInput>,
    caller: Option<CallerPiLifecycle>,
    report: Option<Value>,
}

/// True iff any *settled* run did not finish cleanly `done` — i.e. it is
/// `failed`, `cancelled`, `stalled` (a `pending`/`running` run that settled the
/// wait only because its supervisor died — stillborn before starting, or orphaned
/// mid-run), or `attention_required` (a `pending`/`running` run whose worker
/// exited cleanly but skipped `run merge`). Non-settled runs (a still-progressing
/// run under `--any`) are not graded: they never settled.
fn any_settled_error(outcomes: &[RunOutcome], terminal_only: bool) -> bool {
    outcomes.iter().any(|o| {
        // With --terminal --any, a sibling can still be awaiting input (or
        // stalled). It did not satisfy the condition and must not grade it.
        if terminal_only
            && !matches!(o.status, "done" | "failed" | "cancelled" | "handed-over")
        {
            return false;
        }
        if o.status == "handed-over" {
            return false;
        }
        matches!(o.status, "failed" | "cancelled")
            || o.stalled
            || o.attention_required
            || o.settled_awaiting_input
            || o.settled_startup_blocked
            || o.settled_no_progress
            || o.settled_turn_error
            || o.settled_control_error
            || o.caller_agent.as_ref().is_some_and(|v| v.settled_generation.is_some() && !matches!(o.status, "done" | "failed" | "cancelled" | "handed-over"))
            // A confirmed merge may still be in the supervisor's teardown window.
            // A report-only success has no merge authority and must be reviewed.
            || (o.report_only && !o.preserved_work.is_empty())
    })
}

/// Emit one compact JSONL transition line to **stderr** for `--progress`, so a
/// live UI can follow state changes while the machine summary still lands on
/// stdout at the end. `stalled` / `attention_required` carry the non-terminal
/// verdicts so a run that goes stillborn/orphaned OR attention-required without a
/// status change (it stays `pending`) still surfaces one line. Best-effort: a
/// serialization failure is swallowed rather than aborting the wait.
fn emit_progress(run_id: &str, settle: &Settle) {
    let stalled = settle.stall.is_some();
    let attention_required = settle.attention;
    let awaiting_input = settle.awaiting_input.is_some();
    let startup_blocked = settle.startup.is_some();
    let no_progress = settle.no_progress.is_some();
    let turn_error = settle.turn_error.as_ref().map(|h| h.view.kind);
    let ask = settle.ask;
    let caller = settle
        .caller
        .as_ref()
        .map(|c| (c.generation, c.state.needs_attention()));
    let mut event = serde_json::json!({
        "run_id": run_id,
        "status": settle.effective_status,
        "stalled": stalled,
        "attention_required": attention_required,
        "awaiting_input": awaiting_input,
        "startup_blocked": startup_blocked,
        "no_progress": no_progress,
        "turn_error": turn_error.is_some(),
    });
    if let Some(kind) = turn_error {
        event["turn_error_kind"] = serde_json::json!(kind);
    }
    if let Some(ask_id) = ask {
        event["ask_id"] = serde_json::json!(ask_id);
    }
    if let Some(controls) = &settle.controls {
        event["pending_dialog_id"] =
            serde_json::json!(controls.pending_dialog.as_ref().map(|d| d.id));
        event["transport_lost"] = serde_json::json!(controls.transport_lost);
        event["reconnect_unverified"] = serde_json::json!(controls.reconnect_unverified);
    }
    if let Some((generation, needs_attention)) = caller {
        event["caller_agent"] =
            serde_json::json!({"generation": generation, "needs_attention": needs_attention});
    }
    if let Ok(line) = serde_json::to_string(&event) {
        eprintln!("{line}");
    }
}

/// Tell one context-size notice to stderr as a JSONL event while the wait
/// continues under `--ignore-context-notices`. Best-effort like progress: a
/// serialization failure must never abort the wait.
fn emit_context_notice(run_id: &str, notice: &ContextNotice) {
    let event = serde_json::json!({
        "event": "context-size-notice",
        "run_id": run_id,
        "context_size_notice": notice,
    });
    if let Ok(line) = serde_json::to_string(&event) {
        eprintln!("{line}");
    }
}

/// Render a one-line human summary of a `recoverable_work` block for text
/// output (`run wait`, `run show`). `None` when the block is absent or malformed
/// (its presence is optional and best-effort). Shared so both surfaces phrase
/// the stranded-work signal identically.
pub(crate) fn recoverable_summary(block: Option<&Value>) -> Option<String> {
    let obj = block?.as_object()?;
    let unmerged = obj.get("unmerged_commits").and_then(Value::as_u64)?;
    let recoverable = obj
        .get("recoverable")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let branch = obj.get("branch").and_then(Value::as_str).unwrap_or("?");
    // Agree the noun AND the verb in number so "1 unmerged commit merges" reads
    // correctly alongside "3 unmerged commits merge".
    let (noun, merge_verb, not_merge_verb) = if unmerged == 1 {
        ("commit", "merges", "does NOT merge")
    } else {
        ("commits", "merge", "do NOT merge")
    };
    if recoverable {
        Some(format!(
            "recoverable={unmerged} unmerged {noun} {merge_verb} cleanly on {branch}"
        ))
    } else {
        Some(format!(
            "recoverable=false ({unmerged} unmerged {noun} on {branch} {not_merge_verb} cleanly)"
        ))
    }
}

fn emit(data: &WaitData, spec: &OutputSpec, warnings: &[String]) -> Result<(), CliError> {
    match spec.format {
        OutputFormat::Json | OutputFormat::Jsonl => {
            output::emit_envelope(data, spec, warnings)?;
        }
        OutputFormat::Text => {
            println!("condition:  {}", data.condition);
            println!("outcome:    {}", data.outcome.wire());
            println!("waited_ms:  {}", data.waited_ms);
            for r in &data.runs {
                print!(
                    "{}  status={} landed={} ({}) merged={} report_only={} retained={}",
                    r.run_id,
                    r.status,
                    r.landed,
                    r.landed_method,
                    r.merged,
                    r.report_only,
                    r.preserved_work.len()
                );
                if let Some(e) = &r.progress_evidence {
                    print!("  age_secs={} node_updated_at={:?} prompt_signal={} worktree_evidence=unavailable",
                        e.run_age_secs, e.node_updated_at, e.prompt_signal);
                }
                if let Some(c) = &r.caller_agent {
                    print!(
                        "  caller_agent={} generation={} settled_generation={:?}",
                        c.state, c.current_generation, c.settled_generation
                    );
                }
                if r.stalled {
                    // A remediation hint only; the specific per-kind reason is
                    // carried in the `error=` field below, printed unconditionally
                    // so a `grep error=` scraper finds a stalled run's reason the
                    // same way it finds a failed/cancelled one.
                    print!(
                        "  stalled=true (`run reattach {id}` or `run cancel {id}`)",
                        id = r.run_id
                    );
                }
                if r.round_interrupted {
                    print!(
                        "  round_interrupted=true (`run message {}` resumes it)",
                        r.run_id
                    );
                } else if r.round_reported {
                    print!("  round_reported=true");
                }
                if let Some(controls) = &r.controls {
                    controls.print(&r.run_id);
                }
                if let Some(a) = &r.open_ask {
                    print!(
                        "  open_ask={} state={} (answer: {})",
                        a.ask_id, a.state, a.answer_hint
                    );
                }
                if r.awaiting_input {
                    let count = r
                        .awaiting_input_detail
                        .as_ref()
                        .map_or(0, |v| v.open_discussion_count);
                    print!("  awaiting_input=true ({count} open decision(s))");
                }
                if r.attention_required {
                    // Non-terminal, deliberate: the worker finished but skipped
                    // `run merge`. The manual finish (not `run reattach`) is the
                    // fix; name the worktree when known so the PO can `cd` to it.
                    // The reason rides in `error=` below.
                    match r
                        .attention
                        .as_ref()
                        .and_then(|a| a.worktree_path.as_deref())
                    {
                        Some(wt) => print!(
                            "  attention_required=true (worktree {wt}; \
                             `run merge {id}` there, or `run cancel {id}`)",
                            id = r.run_id
                        ),
                        None => print!(
                            "  attention_required=true (`run merge {id}` from its worktree, \
                             or `run cancel {id}`)",
                            id = r.run_id
                        ),
                    }
                }
                if r.startup_blocked {
                    print!(
                        "  startup_blocked=true (`run attach {id}` to see the prompt, \
                         or `run cancel {id}`)",
                        id = r.run_id
                    );
                }
                if let Some(err) = &r.turn_error_detail {
                    let resets = err
                        .resets_hint
                        .as_deref()
                        .map_or_else(String::new, |r| format!("; resets {r}"));
                    print!(
                        "  turn_error=true (kind={kind}, error: {msg}{resets}; \
                         `run message {id} <text>` to resume it, or `run cancel {id}`)",
                        kind = err.kind.wire(),
                        msg = output::escape_one_line(&err.error_message),
                        resets = output::escape_one_line(&resets),
                        id = r.run_id
                    );
                }
                if let Some(silent) = &r.no_progress_detail {
                    print!(
                        "  no_progress=true (no transcript write since {at}; `run attach {id}` \
                         to look, `run message {id} <text>` to steer, or `run cancel {id}`)",
                        at = silent.last_progress_at,
                        id = r.run_id
                    );
                }
                for notice in &r.context_size_notices {
                    print!(
                        "\n  context_size_notice kind={} threshold={} tokens={}",
                        match notice.kind {
                            context::NoticeKind::Size => "size",
                            context::NoticeKind::WindowEnd => "window-end",
                        },
                        notice.threshold,
                        notice.tokens
                    );
                }
                if !r.preserved_work.is_empty() {
                    print!(
                        "  retained work: inspect `run show {}` before handoff",
                        r.run_id
                    );
                }
                if let Some(s) = &r.summary {
                    print!("  summary={}", output::escape_one_line(s));
                }
                if let Some(e) = &r.error {
                    print!("  error={}", output::escape_one_line(e));
                }
                if let Some(line) = recoverable_summary(r.recoverable_work.as_ref()) {
                    print!("  {line}");
                }
                println!();
            }
            output::emit_text_warnings(warnings);
        }
    }
    Ok(())
}

/// A check-in is an interval, not an immediate observation.
pub fn parse_check_in(s: &str) -> Result<Duration, String> {
    let d = parse_duration(s)?;
    if d.is_zero() {
        return Err(format!("invalid check-in '{s}': interval must be positive"));
    }
    Ok(d)
}

/// clap value parser for `--timeout` / `--poll-interval`. Accepts humanly
/// written durations (`30s`, `5m`, `1h`, `2h 30m`); a malformed value is
/// rejected up front by clap as `invalid_arguments` (AGENTS-AI-FIRST-CLI §4),
/// never silently coerced.
///
/// A **bare unsigned integer** (all ASCII digits, e.g. `2400`) is interpreted
/// as **seconds** — so `--timeout 2400` == `--timeout 2400sec`. This closes a
/// silent-instant-exit trap: the unit-aware parser alone rejects a unit-less integer, and
/// a backgrounded `run wait` that exits on that error looks "completed" to the
/// wrapping shell (exit 0) even though it never waited. Any value carrying a
/// unit falls through to the existing unit-aware parse unchanged.
pub fn parse_duration(s: &str) -> Result<Duration, String> {
    let trimmed = s.trim();
    // Bare integer → seconds. Gate on an explicit all-ASCII-digits check rather
    // than trusting `u64::from_str`: the latter also accepts a leading `+`
    // (`+30`), which would diverge from the unit-bearing form (`+30s`, which
    // the unit-aware parser rejects) and from the "unit-less integer" grammar we advertise.
    // A digit-only string that overflows `u64` is still unambiguously a bare
    // count, so report the range explicitly instead of letting it fall through
    // to a confusing "time unit needed" from the unit-aware parser.
    if !trimmed.is_empty() && trimmed.bytes().all(|b| b.is_ascii_digit()) {
        let secs = trimmed
            .parse::<u64>()
            .map_err(|_| format!("invalid duration '{s}': bare seconds exceed {}", u64::MAX))?;
        return Ok(Duration::from_secs(secs));
    }
    // Anything with a unit (or otherwise non-numeric) defers to the unit-aware
    // parse. Use `trimmed` so surrounding whitespace is normalized on both
    // paths, not just the bare-integer one.
    crate::duration::parse(trimmed).map_err(|e| format!("invalid duration '{s}': {e}"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn deadlines_remain_ordered_after_scheduler_overshoot() {
        let s = Duration::from_secs;
        assert_eq!(
            deadline_stop(Some(s(10)), Some(s(5)), s(20)),
            Some(Stop::CheckIn)
        );
        assert_eq!(
            deadline_stop(Some(s(5)), Some(s(10)), s(20)),
            Some(Stop::TimedOut)
        );
        assert_eq!(
            deadline_stop(Some(s(5)), Some(s(5)), s(5)),
            Some(Stop::TimedOut)
        );
        assert_eq!(deadline_stop(None, Some(s(5)), s(4)), None);
        assert_eq!(deadline_stop(None, Some(s(5)), s(5)), Some(Stop::CheckIn));
        assert_eq!(deadline_stop(Some(s(5)), None, s(5)), Some(Stop::TimedOut));
        assert_eq!(deadline_stop(None, None, s(20)), None);
    }

    #[test]
    fn parse_duration_accepts_human_units() {
        assert_eq!(parse_duration("30s").unwrap(), Duration::from_secs(30));
        assert_eq!(parse_duration("5m").unwrap(), Duration::from_secs(300));
        assert_eq!(parse_duration("1h").unwrap(), Duration::from_secs(3600));
        assert_eq!(parse_duration("2400sec").unwrap(), Duration::from_mins(40));
        assert_eq!(parse_duration("40min").unwrap(), Duration::from_mins(40));
        assert_eq!(parse_duration("500ms").unwrap(), Duration::from_millis(500));
    }

    #[test]
    fn parse_duration_bare_integer_is_seconds() {
        // The unit-less-integer trap: `--timeout 2400` now waits 2400 seconds
        // instead of erroring out and letting a backgrounded wait exit instantly.
        assert_eq!(parse_duration("2400").unwrap(), Duration::from_mins(40));
        assert_eq!(parse_duration("0").unwrap(), Duration::from_secs(0));
        // Leading zeros are decimal (not octal) and carry no unit ambiguity.
        assert_eq!(parse_duration("00030").unwrap(), Duration::from_secs(30));
        // A bare integer is exactly equivalent to its explicit-`sec` form.
        assert_eq!(
            parse_duration("30").unwrap(),
            parse_duration("30sec").unwrap()
        );
        // Surrounding whitespace is tolerated and normalized on both paths.
        assert_eq!(parse_duration("  30  ").unwrap(), Duration::from_secs(30));
        assert_eq!(parse_duration("  30s  ").unwrap(), Duration::from_secs(30));
    }

    #[test]
    fn parse_duration_bare_integer_overflow_is_a_clear_error() {
        // Digit-only but > u64::MAX: report the range explicitly rather than
        // deferring to the unit-aware parser's misleading "time unit needed".
        let err = parse_duration("18446744073709551616").unwrap_err();
        assert!(err.contains("bare seconds exceed"), "got: {err}");
    }

    #[test]
    fn parse_duration_rejects_garbage() {
        assert!(parse_duration("soon").is_err());
        assert!(parse_duration("").is_err());
        assert!(parse_duration("   ").is_err());
        assert!(parse_duration("-5s").is_err());
        // A bare negative integer is not a valid unsigned count and has no unit,
        // so it stays an error rather than silently coercing.
        assert!(parse_duration("-5").is_err());
        // A leading `+` is not part of the advertised digits-only grammar, so it
        // is rejected (it is NOT silently read as `+30` == 30) — keeping the
        // bare and unit-bearing (`+30s`, also rejected) forms consistent.
        assert!(parse_duration("+30").is_err());
        // Internal whitespace does not make a bare integer.
        assert!(parse_duration("2 400").is_err());
    }

    #[test]
    fn any_settled_error_only_counts_terminal_failures() {
        let mk = |status: &'static str| RunOutcome {
            progress_evidence: None,
            run_id: "r".into(),
            status,
            model_refusal: None,
            model_refusal_history: vec![],
            merged: false,
            report_only: false,
            preserved_work: vec![],
            landed: false,
            landed_method: "unverified",
            stalled: false,
            attention_required: false,
            awaiting_input: false,
            awaiting_input_detail: None,
            settled_awaiting_input: false,
            startup_blocked: false,
            startup_blocked_detail: None,
            settled_startup_blocked: false,
            no_progress: false,
            no_progress_detail: None,
            settled_no_progress: false,
            turn_error: false,
            turn_error_detail: None,
            settled_turn_error: false,
            attention: None,
            context_size_notice: None,
            context_size_notices: vec![],
            summary: None,
            error: None,
            recoverable_work: None,
            caller_agent: None,
            round_reported: false,
            round_interrupted: false,
            resident: None,
            asked: false,
            open_ask: None,
            controls: None,
            settled_control_error: false,
            last_ask: None,
        };
        let mk_round = || RunOutcome {
            round_reported: true,
            ..mk("pending")
        };
        // A resident round report is a normal wake, never a settled error.
        assert!(!any_settled_error(&[mk_round()], false));
        let mk_stalled = || RunOutcome {
            stalled: true,
            ..mk("pending")
        };
        let mk_attention = || RunOutcome {
            attention_required: true,
            ..mk("pending")
        };
        let mk_awaiting = || RunOutcome {
            awaiting_input: true,
            settled_awaiting_input: true,
            ..mk("pending")
        };
        assert!(!any_settled_error(&[mk("done"), mk("done")], false));
        assert!(any_settled_error(&[mk("done"), mk("failed")], false));
        assert!(any_settled_error(&[mk("cancelled")], false));
        // A still-running run under --any is not a settled error.
        assert!(!any_settled_error(&[mk("done"), mk("running")], false));
        // A stillborn (stalled) run grades as a settled error even though its
        // status is still `pending`.
        assert!(any_settled_error(&[mk_stalled()], false));
        assert!(any_settled_error(&[mk("done"), mk_stalled()], false));
        // An attention-required run (clean exit, no `run merge`) also grades as a
        // settled error even though its status stays `pending`.
        assert!(any_settled_error(&[mk_attention()], false));
        assert!(any_settled_error(&[mk("done"), mk_attention()], false));
        assert!(any_settled_error(&[mk_awaiting()], false));
        assert!(!any_settled_error(&[mk("done"), mk_awaiting()], true));
        assert!(any_settled_error(&[mk("failed"), mk_awaiting()], true));
        // A startup-blocked wake grades as a settled error; the hint merely
        // being visible on an outcome that settled otherwise does not.
        assert!(any_settled_error(
            &[RunOutcome {
                startup_blocked: true,
                settled_startup_blocked: true,
                ..mk("pending")
            }],
            false
        ));
        assert!(!any_settled_error(
            &[
                mk("done"),
                RunOutcome {
                    startup_blocked: true,
                    ..mk("running")
                }
            ],
            false
        ));
        // Visible but pre-grace awaiting input on an unsettled `--any` sibling
        // does not grade the completed sibling as an error.
        assert!(!any_settled_error(
            &[RunOutcome {
                awaiting_input: true,
                ..mk("running")
            }],
            false
        ));
    }

    #[test]
    fn recoverable_summary_phrasing() {
        // Absent / non-object → no line.
        assert_eq!(recoverable_summary(None), None);
        assert_eq!(recoverable_summary(Some(&serde_json::json!("x"))), None);

        // Clean, singular.
        let clean = serde_json::json!({
            "recoverable": true,
            "unmerged_commits": 1,
            "merges_cleanly": true,
            "branch": "wt/foo",
        });
        assert_eq!(
            recoverable_summary(Some(&clean)).as_deref(),
            Some("recoverable=1 unmerged commit merges cleanly on wt/foo"),
        );

        // Clean, plural.
        let many = serde_json::json!({
            "recoverable": true, "unmerged_commits": 3, "merges_cleanly": true, "branch": "wt/bar",
        });
        assert_eq!(
            recoverable_summary(Some(&many)).as_deref(),
            Some("recoverable=3 unmerged commits merge cleanly on wt/bar"),
        );

        // Unmerged but conflicting → flagged, not recoverable.
        let dirty = serde_json::json!({
            "recoverable": false, "unmerged_commits": 2, "merges_cleanly": false, "branch": "wt/baz",
        });
        assert_eq!(
            recoverable_summary(Some(&dirty)).as_deref(),
            Some("recoverable=false (2 unmerged commits on wt/baz do NOT merge cleanly)"),
        );

        // Singular conflicting → the negative verb agrees in number too.
        let dirty1 = serde_json::json!({
            "recoverable": false, "unmerged_commits": 1, "merges_cleanly": false, "branch": "wt/q",
        });
        assert_eq!(
            recoverable_summary(Some(&dirty1)).as_deref(),
            Some("recoverable=false (1 unmerged commit on wt/q does NOT merge cleanly)"),
        );
    }
}
