//! `run` subcommand — top-level lifecycle for taskfleet runs.
//!
//! Sets the noun-module pattern that `node`, `event`, `discussion`,
//! `spinoff` will follow: one file per verb, shared types in `mod.rs`,
//! single `dispatch` entry point called from `cli.rs`.

mod admission;
pub(crate) use admission::guard_unpartitioned_writer;
pub mod ask;
pub mod attach;
pub mod attention;
pub mod awaiting_input;
mod caller_create;
pub(crate) mod caller_discard;
pub mod cancel;
pub mod context;
pub(crate) mod control_files;
mod controls;
pub mod create;
mod direct;
pub mod discard;
pub mod dto;
pub mod false_failed;
pub mod interrupt;
pub mod land;
pub mod landed;
pub mod list;
pub mod merge;
pub mod merge_recovery;
pub mod message;
pub(crate) mod message_journal;
pub(crate) mod model_resolver;
pub mod no_progress;
pub mod ownership;
pub mod reattach;
pub mod resident;
pub mod resume;
pub mod retained;
pub mod salvage;
pub mod session;
pub mod show;
pub mod spawn;
pub mod stalled;
pub mod startup;
#[cfg(target_os = "linux")]
pub(crate) mod structured_owner;
pub mod supervisor_readiness;
pub mod supervisor_spawn;
pub mod telemetry;
pub mod transcripts;
pub mod turn_error;
mod upgrade_home;
mod upgrade_survey;
pub mod wait;
pub mod worker;
mod writer_fence;

use std::path::{Path, PathBuf};
use std::time::Duration;

use clap::{Subcommand, ValueEnum};
use taskfleet_core::{
    is_run_id_prefix, IdValidationError, Kind, Lifecycle, NodeId, RunId, RunPaths,
};

use crate::error::CliError;
use crate::output::OutputSpec;

/// The creatable run kinds accepted by `run create --kind`. The 0.2 cut removed
/// `code` / `orchestrate` / `orchestrated` / `bugfix` / `make-skill`; the
/// read-only [`Kind::Unknown`] catch-all is deliberately not an input.
#[derive(Debug, Clone, Copy, ValueEnum)]
#[clap(rename_all = "kebab-case")]
pub enum KindArg {
    Spinoff,
    Research,
    TechnicalDecision,
    FanOut,
    Conversation,
}

impl From<KindArg> for Kind {
    fn from(k: KindArg) -> Self {
        match k {
            KindArg::Spinoff => Kind::Spinoff,
            KindArg::Research => Kind::Research,
            KindArg::TechnicalDecision => Kind::TechnicalDecision,
            KindArg::FanOut => Kind::FanOut,
            KindArg::Conversation => Kind::Conversation,
        }
    }
}

#[derive(Debug, Clone, Copy, ValueEnum)]
#[clap(rename_all = "kebab-case")]
pub enum AgentOwnerArg {
    Taskfleet,
    Caller,
}

impl From<AgentOwnerArg> for taskfleet_core::AgentOwner {
    fn from(value: AgentOwnerArg) -> Self {
        match value {
            AgentOwnerArg::Taskfleet => Self::Taskfleet,
            AgentOwnerArg::Caller => Self::Caller,
        }
    }
}

/// The state-only structured implementation grants no terminal command authority.
pub(crate) fn require_terminal_transport(
    manifest: &taskfleet_core::Manifest,
) -> Result<(), CliError> {
    if manifest.kind == Kind::Conversation {
        return Err(CliError::user(
            "conversation_inactive",
            format!(
                "run {} borrows its directory; worker commands have no authority over it",
                manifest.run_id
            ),
        ));
    }
    if !manifest.transport.is_terminal() {
        return Err(CliError::user(
            "structured_transport_inactive",
            format!(
                "run {} uses dormant structured transport; leave its state and worktree intact",
                manifest.run_id
            ),
        )
        .with_invalid_value(manifest.run_id.to_string()));
    }
    Ok(())
}

/// Guard legacy callers that have not entered the fenced settlement path.
pub fn require_writer_fence(manifest: &taskfleet_core::Manifest) -> Result<(), CliError> {
    require_terminal_transport(manifest)?;
    if manifest.agent_owner == taskfleet_core::AgentOwner::Caller {
        return Err(CliError::user("writer_fence_unavailable", format!(
            "caller-owned run {} requires a fenced settlement path; preserve its checkout and inspect it manually",
            manifest.run_id
        )).with_invalid_value(manifest.run_id.to_string()));
    }
    Ok(())
}

#[derive(Debug, Clone, Copy, ValueEnum)]
pub enum ConversationOperation {
    Send,
    Reply,
    Stop,
    End,
    Resume,
    ReplaceSupervisor,
}

// The `Create` variant is a wide clap arg-bag (~300 bytes of flags) next to
// small verb variants — the classic `large_enum_variant` shape. It is parsed
// exactly once per process and immediately destructured in `dispatch`; it is
// never stored in a collection or moved on a hot path, so the size gap costs
// nothing. Boxing a clap `#[derive(Subcommand)]` struct-variant is not
// expressible without splitting it into a separate `Args` struct, which buys no
// runtime benefit here — allow the lint deliberately.
#[allow(clippy::large_enum_variant)]
#[derive(Subcommand, Debug)]
pub enum RunAction {
    /// Create a new run. Top-level when `--parent-*` flags are absent,
    /// child-spawn when both are set (mutually required).
    Create {
        /// Provision a Git-only worktree without launching an agent. Caller-owned JSON
        /// returns persistent lock identities, NOT Pi launch admission: host-held
        /// launch gate and inherited writer lease are not integrated yet. Caller-owned
        /// Fenced merge, cancel, salvage and force discard are separate settlement commands.
        #[arg(long, value_enum, default_value = "taskfleet")]
        agent_owner: AgentOwnerArg,
        #[arg(long, value_enum, required_unless_present = "continue_from")]
        kind: Option<KindArg>,
        #[arg(long, required_unless_present = "continue_from")]
        title: Option<String>,
        /// Create this run as the successor of a worker run: start a new
        /// worktree branch from the predecessor's last commit, merge into the
        /// predecessor's source branch, and compose the brief from the original
        /// brief, the predecessor's handoff message, its branch and uncommitted
        /// leftovers, and its session file. Refuses while the predecessor's
        /// worker is alive; repeating returns the same successor. Use --task or
        /// --prompt-file to add the parent's own text, and --profile to choose
        /// another profile.
        #[arg(long, value_name = "RUN_ID")]
        continue_from: Option<String>,
        #[arg(long)]
        source_repo: Option<String>,
        #[arg(long)]
        source_branch: Option<String>,
        #[arg(long, conflicts_with = "prompt_file")]
        task: Option<String>,
        /// Path to a prompt file (instead of inlining via --task). Used
        /// as-is and handed to native materializer.
        #[arg(long)]
        prompt_file: Option<String>,
        /// Workmux layout name; forwarded to native materializer as `-l <name>`.
        #[arg(long)]
        layout: Option<String>,
        /// Override `tmux.worker_launch`: workmux (default) or direct (local argv launch without Workmux).
        #[arg(long, value_enum)]
        worker_launch: Option<crate::config::WorkerLaunch>,
        /// Agent runtime to launch the worker under: `pi` (built-in default) |
        /// `claude` (non-default opt-in). Overrides `TASKFLEET_HARNESS`,
        /// the `config.toml` `[harness]` default, and the built-in default (in
        /// that precedence order). Without an executable profile, Taskfleet
        /// records and launches the corresponding `pi` or `claude` executable
        /// from PATH through its private generated launcher. Recorded
        /// on the run and shown by `run show` / `run list --json`.
        #[arg(long)]
        harness: Option<String>,
        /// Select a user-owned executable profile from
        /// `$TASKFLEET_HOME/config.toml`.
        /// Overrides environment and
        /// repository/user defaults. Conflicts with the legacy `--harness`
        /// alias at the same precedence level. Manual Pi conversations only
        /// load extensions explicitly pinned in this profile.
        #[arg(long)]
        profile: Option<String>,
        /// Per-run workspace default for a Taskfleet worker whose selected
        /// command does not select a model. Pi accepts provider/model; Claude
        /// accepts anthropic/model or claude-bridge/model. If omitted or
        /// incompatible, the selected command is unchanged. Recorded on the
        /// run and shown by `run show`.
        #[arg(long, value_name = "PROVIDER/MODEL")]
        model_fallback: Option<String>,
        /// Trust default for unattended Pi only when the source has no saved decision (approve or no-approve). Overrides `TASKFLEET_PI_TRUST_DEFAULT`. An unreadable or invalid store still fails closed.
        #[arg(long, value_parser = parse_pi_trust_default)]
        pi_trust_default: Option<taskfleet_core::schema::PiTrustDefault>,
        /// Mark this run **interactive** (human-driven). The supervisor then
        /// never auto-terminalizes or auto-tears-down from a dead pid or a worker
        /// exit — it waits for an explicit `run merge` (→ teardown) or `run
        /// cancel`; the human owns the whole lifecycle (design.md §6). Opt-in;
        /// omit it (the default) for an autonomous fire-and-forget worker. This is
        /// the explicit how-run state that replaced the removed `code` kind —
        /// orthogonal to `--kind`, so any topology can be interactive.
        #[arg(long)]
        interactive: bool,
        /// Skip post-create setup hooks.
        #[arg(long)]
        no_hooks: bool,
        /// Spawn the worker's tmux window in a detached "headless"
        /// session instead of the foreground one on terminal profiles.
        /// On a structured Pi profile this is optional: no display exists.
        #[arg(long)]
        headless: bool,
        /// Explicit tmux session name for the worker's window. Implies
        /// headless placement and overrides `--headless`'s default
        /// session name. Forwarded to native materializer / workmux as
        /// `--parent-session <name>`.
        #[arg(long)]
        tmux_session: Option<String>,
        /// Seconds Taskfleet waits for the freshly launched candidate's private
        /// PID handshake before rolling materialization back. Range 1–600.
        /// Defaults to 90 because Taskfleet spawns are frequently part of
        /// high-fan-out batches that
        /// self-load the host; bump it further on an already-loaded box. A
        /// launcher not entered within 5 seconds (or this timeout, if smaller)
        /// is fenced and cleaned up, and the launch is retried once when
        /// cleanup is verified; the handshake timeout then starts at launcher
        /// entry.
        #[arg(long, value_parser = clap::value_parser!(u32).range(1..=600), default_value_t = 90)]
        agent_startup_timeout: u32,
        #[arg(long, requires = "parent_node_id")]
        parent_run_id: Option<String>,
        #[arg(long, requires = "parent_run_id")]
        parent_node_id: Option<String>,
        /// Shell command the supervisor runs when this run reaches a terminal
        /// state (`done | failed | cancelled`), BEFORE teardown. Runs via
        /// `sh -c <cmd>` with `TASKFLEET_RUN_ID`, `TASKFLEET_STATUS`, `TASKFLEET_SUMMARY`,
        /// `TASKFLEET_RUN_KIND`, and `TASKFLEET_RUN_TITLE` in the environment — so a
        /// spawning session can learn of completion without polling (e.g.
        /// append a line to a file the harness watches, or post a desktop
        /// notification). The detached supervisor runs in the run directory,
        /// not the caller's; use absolute paths in the hook. At-least-once:
        /// deduped on a durable `run.notified`
        /// marker (so the healthy path fires once), but a supervisor crash in
        /// the window between firing and recording the marker re-fires on
        /// restart — a duplicate is preferred over a missed notification, so
        /// the command should tolerate running more than once.
        #[arg(long)]
        notify: Option<String>,
        /// Make this a named resident worker (ADR 0003): it works in rounds,
        /// ends each with `taskfleet node round-report`, and its process exits
        /// while its worktree, branch, and native session stay. The next
        /// `run message <name>` resumes the same session in the same worktree
        /// (Pi and Claude); `run land <name>` merges a round without ending the
        /// run. Autonomous single-worker kinds only. Requires `--name`.
        #[arg(long, requires = "name")]
        resident: bool,
        /// Resident name (`[a-z][a-z0-9-]*`, at most 48 bytes), scoped by
        /// repository and creator session (`TASKFLEET_CREATOR_SESSION`):
        /// refused only while a live run of this repository created by the
        /// same session has it. A name resolves among this repository's live
        /// runs, the caller's own session first; an attributed caller never
        /// reaches another session's run by name (use its run id).
        #[arg(long, requires = "resident")]
        name: Option<String>,
        /// Idle expiry after an open round report with the worker exited
        /// (default `24h`). Then a wholly landed round's worktree is removed
        /// (the session is kept and the next message recreates it); unlanded
        /// work is preserved and raises attention. Never merges.
        #[arg(long, requires = "resident", value_parser = wait::parse_duration)]
        idle_expiry: Option<Duration>,
        /// Declare that nobody answers this run's questions or pushes its
        /// landing: a run created by a program with no parent agent watching.
        /// The generated worker context then says so (the brief and repository
        /// policy decide; an undecidable security or authority question ends
        /// in a `success: false` report) and `node ask` refuses at once
        /// instead of waiting out its timeout. Recorded on the run as
        /// `no_parent`. Omit it (the default) whenever an agent or a person
        /// will answer with `run answer`.
        #[arg(long, conflicts_with_all = ["parent_run_id", "resident"])]
        no_parent: bool,
        #[arg(long)]
        idempotency_key: Option<String>,
        /// Require the reviewed launch JSON object from `run capabilities` (manual Pi conversations only).
        #[arg(long)]
        expected_launch: Option<String>,
        /// Independently approved canonical checkout identity JSON (manual Pi only).
        #[arg(long, requires = "expected_launch")]
        expected_checkout: Option<String>,
        /// Operator only: recover the exact existing unpublished create under its original lease.
        #[arg(long, requires = "expected_checkout", conflicts_with = "dry_run")]
        recover_reservation: bool,
        #[arg(long)]
        dry_run: bool,
        /// **Test-only.** Skip the native materializer shell-out and supervisor
        /// spawn; produce only the on-disk run skeleton (manifest +
        /// run.created event). Hidden from `--help`. Never set this in
        /// production — the run will be missing its worktree, tmux
        /// window, and supervisor.
        #[arg(long, hide = true)]
        skip_materialize: bool,
    },
    /// Select isolated schema 5 for an empty logical home on Linux, without a predecessor.
    InitIsolated {
        /// Maximum seconds to wait for in-flight admissions (0–600).
        #[arg(long, value_parser = clap::value_parser!(u64).range(0..=600), default_value_t = 10)]
        wait_secs: u64,
    },
    /// Preview or complete a Linux home upgrade without moving run state.
    UpgradeHome {
        /// Absolute path to the installer's authenticated upgrade plan (strict v1 JSON).
        #[arg(long)]
        plan: PathBuf,
        /// Preview only; does not admit the home for new work.
        #[arg(long)]
        dry_run: bool,
    },
    /// Exclude new worker admissions and run a trusted fleet activation only when quiescent.
    ///
    /// A named resident waiting between rounds does not block. A single-store
    /// gate stops its supervisor. A partitioned gate stops native waiting
    /// supervisors and leaves legacy ones to their retained writer. Neither
    /// changes the worktree or the native session.
    UpgradeLock {
        /// Maximum seconds to wait for in-flight creations (0–600).
        #[arg(long, value_parser = clap::value_parser!(u64).range(0..=600), default_value_t = 10)]
        wait_secs: u64,
        /// Maximum seconds for the activation program before it is terminated (1–3600).
        #[arg(long, value_parser = clap::value_parser!(u64).range(1..=3600), default_value_t = 600)]
        command_timeout_secs: u64,
        /// Trusted activation executable and arguments; no shell interpretation.
        #[arg(required = true, last = true, num_args = 1..)]
        command: Vec<String>,
        /// Recover an inhibited upgrade under EX after stopping/identifying all
        /// previous activation writers. Command must synchronously reconcile
        /// the installation and return success only when safe for admissions.
        #[arg(long, requires = "confirm_quiescent")]
        recover: bool,
        /// Explicit operator attestation that prior activation descendants
        /// cannot mutate the installation; not inferred from the parent PID.
        #[arg(long, requires = "recover")]
        confirm_quiescent: bool,
        /// Accept live, awaiting-input, or merge-pending runs. Their old
        /// supervisors and workers keep running across the activation, so this
        /// is refused unless --target-state-schema equals this binary's state
        /// schema and every accepted run matches its store's continuation
        /// writer. Each accepted run is recorded in an override receipt.
        #[arg(long, requires = "target_state_schema")]
        allow_live_runs: bool,
        /// State schema of the release being activated: `data.state_schema_version`
        /// from the staged binary's `taskfleet version --json`.
        #[arg(long, requires = "allow_live_runs", value_parser = clap::value_parser!(u32).range(1..))]
        target_state_schema: Option<u32>,
        /// Canonical retained 0.29.1 executable for first schema-5 activation; 0.28.x only for enrolling late legacy work after activation.
        #[arg(long, requires = "predecessor_sha256")]
        legacy_predecessor: Option<std::path::PathBuf>,
        /// Authenticated artifact SHA-256 for --legacy-predecessor.
        #[arg(long, requires = "legacy_predecessor")]
        predecessor_sha256: Option<String>,
        /// Move unpublished staged creations whose creator is provably gone
        /// (staging lock free, materializer lease released, no live recorded
        /// pid or Pi socket) to the owning store's archive instead of refusing.
        /// A creation that may still be written refuses `upgrade_creation_live`.
        #[arg(long)]
        abandon_stale_creations: bool,
    },
    /// List runs on disk.
    List {
        #[arg(long)]
        status: Option<String>,
        #[arg(long)]
        kind: Option<String>,
        /// Include only runs whose recorded source repository belongs to the git
        /// repository containing this path. Accepts `.` and paths inside linked
        /// worktrees. Runs without recorded repository identity do not match.
        #[arg(long)]
        repo: Option<PathBuf>,
        /// Include only runs whose recorded creator session
        /// (`created_by_session`) is this one: `pi:<session uuid>`, or
        /// `current` for this process's `TASKFLEET_CREATOR_SESSION`.
        /// Unattributed runs never match.
        /// Example: taskfleet run list --repo . --creator-session current --json
        #[arg(long)]
        creator_session: Option<String>,
    },
    /// Show one run's manifest and counters. Pass an id, or use `--current`
    /// inside a worker worktree to resolve its exact owning run from durable
    /// node ownership metadata (never from the branch's short run-id prefix).
    Show {
        /// Run id, unambiguous prefix, or resident name (this repository).
        #[arg(required_unless_present = "current", conflicts_with = "current")]
        run_id: Option<String>,
        /// Resolve the exact run whose node records the current git worktree and
        /// checked-out branch. Missing, duplicate, stale, or malformed evidence
        /// is an error; this never falls back to a run-id prefix.
        #[arg(long)]
        current: bool,
    },
    /// View the exact recorded worker display read-only (outside tmux only).
    /// Default: native terminal client. --json or --output json|jsonl validates
    /// and returns a descriptor without attaching. Never creates a tmux server.
    /// Example: taskfleet run attach 01arz3ndektsv4rrffq69g5fav --json
    Attach { run_id: String },
    /// Send a message to a worker. A live Taskfleet-launched Pi worker gets it
    /// through its acknowledged extension adapter; a live Claude worker gets it
    /// through its recorded cross-session inbox socket, where a socket write is
    /// not proof the model received it until the `UserPromptSubmit` hook records
    /// its receipt. A resident worker between rounds (ADR 0003) is resumed: its
    /// branch is rebased onto the source tip (conflicts become the round's
    /// first task), then its next attempt starts from the same native session
    /// (Pi `--session`, Claude `--resume`) in the same worktree with the message
    /// as first input, closing the open round. Acceptance does not prove the
    /// message was read or acted on. Claude messages accept --idempotency-key so
    /// repeating a request, including after an uncertain result, does not
    /// deliver twice. Structured workers require --idempotency-key and return a
    /// durable request ID; use `run receipt` to inspect native delivery.
    Message {
        /// Run id, unambiguous prefix, or resident name (this repository).
        run_id: String,
        #[arg(long, default_value = "n-0001")]
        node: String,
        #[arg(conflicts_with = "body_file")]
        text: Option<String>,
        #[arg(long, conflicts_with = "text")]
        body_file: Option<PathBuf>,
        /// Resident only: how long to wait for the told exit of a worker that
        /// reported its round but is still stopping.
        #[arg(long, value_parser = wait::parse_duration, default_value = "2m")]
        wait_exit: Duration,
        /// Stable request key for structured delivery, a live Claude worker, or a new resident round; reuse only for the same input.
        #[arg(long)]
        idempotency_key: Option<String>,
        /// Terminal Pi residents only: exact provider/model for the new round, checked by the model resolver.
        #[arg(long, value_name = "PROVIDER/MODEL", conflicts_with_all = ["follow_up", "target", "origin"])]
        round_model: Option<String>,
        /// Structured only: queue after active work instead of steering it.
        #[arg(long, requires = "idempotency_key")]
        follow_up: bool,
        /// Conversation only: complete target object from run show.
        #[arg(long)]
        target: Option<String>,
        /// Conversation only: declared origin (person).
        #[arg(long)]
        origin: Option<String>,
    },
    /// Inspect a structured request by ID without sending input again.
    Receipt { run: String, request_id: uuid::Uuid },
    /// Reconcile a private conversation operation without repeating its write.
    ConversationOperation {
        run: String,
        #[arg(value_enum)]
        operation: ConversationOperation,
        /// Original complete target used for the operation.
        #[arg(long)]
        target: String,
        /// Original caller key; omit only for resume.
        #[arg(long)]
        idempotency_key: Option<String>,
        /// Original private dialog ID (reply only).
        #[arg(long)]
        dialog_id: Option<uuid::Uuid>,
    },
    /// Read private details of an open native dialog; do not log the output.
    Dialog { run: String, dialog_id: uuid::Uuid },
    /// Reply to one native dialog with a typed JSON value from stdin or a private file.
    Reply {
        run: String,
        dialog_id: uuid::Uuid,
        /// Stable key for this reply; a different key cannot answer a closed dialog.
        #[arg(long)]
        idempotency_key: String,
        /// Owner-only JSON file (0600 in a 0700 directory); otherwise read stdin.
        #[arg(long)]
        body_file: Option<PathBuf>,
        /// Conversation only: complete target object from run dialog.
        #[arg(long)]
        target: Option<String>,
        /// Conversation only: declared origin (person).
        #[arg(long)]
        origin: Option<String>,
    },
    /// Reopen a parked conversation on its exact native session, without sending input.
    ResumeConversation {
        run: String,
        /// Complete parked target object from run show.
        #[arg(long)]
        target: String,
    },
    /// Adopt a drained Antigravity conversation without sending a prompt.
    AdoptConversation {
        #[arg(long)]
        profile: String,
        /// Private v1 binding JSON; the command's cwd is the borrowed workspace.
        #[arg(long)]
        binding_file: PathBuf,
        /// Declared origin (person).
        #[arg(long)]
        origin: String,
    },
    /// Read a private native conversation window or follow its replacements as JSONL.
    Conversation {
        run: String,
        /// Emit bounded private snapshots as JSONL until the run ends or the reader disconnects.
        #[arg(long)]
        follow: bool,
    },
    /// Preview an explicit profile's qualified roles, policy and native sign-in probe.
    Capabilities {
        #[arg(long)]
        profile: String,
    },
    /// Land a resident worker's committed rounds (ADR 0003): rebase its branch
    /// onto the source tip and fast-forward the source, recorded and
    /// recoverable like `run merge`, but non-terminal: worktree, branch, and
    /// native session stay. Only while no worker process runs (waits up to
    /// --wait-exit after a round report). A conflict lands nothing and leaves
    /// the worktree unchanged; message the worker to resolve it.
    /// Example: taskfleet run land proto-m365 --json
    Land {
        /// Run id, unambiguous prefix, or resident name (this repository).
        run: String,
        #[arg(long, default_value = "n-0001")]
        node: String,
        /// How long to wait for the told exit after an open round report.
        #[arg(long, value_parser = wait::parse_duration, default_value = "2m")]
        wait_exit: Duration,
        /// Report how many commits would land without moving anything.
        #[arg(long)]
        dry_run: bool,
    },
    /// Answer a worker's open question (`node ask`, ADR 0004) and release it.
    /// Use --choice, --text, or --body-file. If the option asks for a value,
    /// pass --choice and --text together: the worker receives one text answer
    /// (a `Choice: <option>` line, a blank line, then the supplied text), not a
    /// separate choice. The complete answer is limited to 16 KiB.
    /// A closed question is refused (`ask_closed`) with how it ended and any
    /// default the worker took; repeating the same recorded answer with the
    /// same --decided-by is a replay.
    /// Example: taskfleet run answer <run-id> --ask 42 --choice 'Add an alias (name it)' --text example --json
    Answer {
        /// Run id, unambiguous prefix, or resident name (this repository).
        run_id: String,
        /// The question id (`open_ask.ask_id` in `run wait` / `run show`).
        #[arg(long = "ask")]
        ask_id: u64,
        #[arg(long, default_value = "n-0001")]
        node: String,
        /// Free-text answer, or the value for --choice (16 KiB total including the choice line).
        #[arg(long, required_unless_present_any = ["body_file", "choice"], conflicts_with = "body_file")]
        text: Option<String>,
        /// UTF-8 file holding the answer; use by itself.
        #[arg(long, conflicts_with = "choice")]
        body_file: Option<std::path::PathBuf>,
        /// One of the question's options.
        #[arg(long)]
        choice: Option<String>,
        /// Your own statement of who made the decision: `agent` (you judged)
        /// or `person` (the person you work with decided). Unverified; it
        /// grants the worker nothing its brief did not.
        #[arg(long, value_enum, default_value = "agent")]
        decided_by: DecidedByArg,
    },
    /// Say you passed a worker's open question on to a person: the question
    /// stays open, stops returning `run wait`, and with --extend its deadline
    /// moves later (never earlier). Answer it later with `run answer`.
    /// Example: taskfleet run escalate <run-id> --ask 42 --extend 4h --json
    Escalate {
        /// Run id, unambiguous prefix, or resident name (this repository).
        run_id: String,
        #[arg(long = "ask")]
        ask_id: u64,
        #[arg(long, default_value = "n-0001")]
        node: String,
        /// Move the deadline to at least now + this (e.g. 4h; at most 7d).
        #[arg(long, value_parser = wait::parse_duration)]
        extend: Option<Duration>,
        /// Short note recorded with the escalation.
        #[arg(long)]
        note: Option<String>,
    },
    /// Interrupt a resident worker's current round (ADR 0003): stop its
    /// process the way Esc stops your own turn, keeping worktree, branch,
    /// uncommitted changes, and native session. Records the round as
    /// interrupted first (`run wait` settles with `round_interrupted: true`),
    /// then signals the recorded worker only after re-verifying its start
    /// identity (Claude SIGINT, Pi SIGTERM; SIGTERM again on a repeat) and
    /// waits for its told exit. The next `run message` resumes the same
    /// session. A worker that already reported its round or exited is left
    /// alone. Example: taskfleet run interrupt proto-login --json
    Interrupt {
        /// Run id, unambiguous prefix, or resident name (this repository).
        run: String,
        #[arg(long, default_value = "n-0001")]
        node: String,
        /// How long to wait for the worker's told exit after the signal.
        #[arg(long, value_parser = wait::parse_duration, default_value = "30s")]
        wait_exit: Duration,
        /// Report what would be signalled without recording or signalling.
        #[arg(long)]
        dry_run: bool,
        /// Conversation only: complete active target object from run show.
        #[arg(long, conflicts_with = "dry_run")]
        target: Option<String>,
        /// Conversation only: stable Stop key; retry with the same target to recover the receipt.
        #[arg(long, requires = "target")]
        idempotency_key: Option<String>,
    },
    /// Manage a caller-owned native Pi session association (not writer authority).
    Session {
        #[command(subcommand)]
        action: SessionAction,
    },
    /// Cancel a run (all live nodes → `run.status: cancelled`), or one live
    /// node of a multi-node run with `--node <id>` (preserving its branch;
    /// the run stays live while siblings run). Bundled fan-out units are
    /// separate runs: cancel a unit by its own run id. Idempotent.
    Cancel {
        run_id: String,
        /// Cancel one live node (e.g. `n-0002`) of this run instead of the
        /// whole run. Its branch and worktree are preserved; the run stays
        /// live while other nodes remain. Bundled fan-out children are
        /// separate runs: cancel one with `run cancel <child-run-id>`.
        #[arg(long)]
        node: Option<String>,
        /// Also stop every live run started from this one by
        /// `created_by_run_id` or `parent_run_id`, at any depth. Each run in
        /// the tree is reported by id, title, and outcome (`stopped`,
        /// `already_ended`, or `not_stopped`); the command succeeds only when
        /// none is left, and repeating it converges.
        #[arg(long, conflicts_with_all = ["node", "target"])]
        with_children: bool,
        /// Show the run tree (`--with-children` shape) without changing any
        /// run or stopping any worker.
        #[arg(long, conflicts_with_all = ["node", "target"])]
        dry_run: bool,
        /// Why the run (or node) is being cancelled, e.g. "worker hung 90 min
        /// in one tool call". Recorded as `reason` on each cancelled node's
        /// report and shown as `cancel_reason` in `run show` / `run list`.
        /// Must contain non-whitespace text.
        #[arg(long, conflicts_with = "note")]
        reason: Option<String>,
        /// Same record as `--reason`, except that a blank value is ignored
        /// instead of refused. Caller-owned cancellation requires it.
        #[arg(long)]
        note: Option<String>,
        /// Stable operation key required for caller-owned cancellation.
        #[arg(long)]
        settlement_key: Option<String>,
        /// Conversation only: complete target object from run show, to End the conversation.
        #[arg(long, conflicts_with_all = ["node", "reason", "note", "settlement_key"])]
        target: Option<String>,
        /// Conversation only: stable End key; retry with the same target to recover the receipt.
        #[arg(long, requires = "target")]
        idempotency_key: Option<String>,
    },
    /// Merge a worktree run's branch back to its source, then submit the
    /// terminal `node.report` so the supervisor winds the run down and
    /// tears the worktree/window/branch down. Owns the full merge
    /// lifecycle: rebase + merge (via the bundled merge backend) AND the
    /// report, in one call.
    Merge {
        run_id: String,
        /// Merge target branch. Defaults to the run's recorded
        /// `source_branch`, then to main/master auto-detection. It need not
        /// be checked out: without a checkout its ref is fast-forwarded alone.
        #[arg(long)]
        source: Option<String>,
        /// Reporting node id (defaults to `n-0001`).
        #[arg(long)]
        node_id: Option<String>,
        /// Optional §7.3 report payload (JSON file) to submit on a clean
        /// merge. Lets an autonomous kind carry its rich `discussion_items`
        /// / `spinoff_proposals` / `wrap_up_recommendations` in the same
        /// call. `run merge` stamps it `via: "explicit-merge"`. Omit it for
        /// a minimal `{success, summary}` report.
        #[arg(long)]
        report_file: Option<std::path::PathBuf>,
        /// Stable operation key; required for caller-owned runs and rejected for ordinary runs.
        #[arg(long)]
        settlement_key: Option<String>,
        /// Stable audit actor for caller-owned merge (defaults to caller-cli).
        #[arg(long, requires = "settlement_key")]
        actor: Option<String>,
        /// Resolve inputs and report the planned merge without running it
        /// or appending any event.
        #[arg(long)]
        dry_run: bool,
    },
    /// Salvage a stuck single-worker run: fence its prior worker (verifying
    /// identity first) and drive `run merge` from the preserved worktree's
    /// current git state — the fenced manual finish for an
    /// `attention-required` run (a worker that exited cleanly but skipped
    /// `run merge`) or a `failed` run whose branch was preserved. Refuses an
    /// already-`done`/`cancelled` run, a multi-node run, a run with no
    /// preserved worktree/branch, and a live worker it cannot safely fence.
    /// Caller-owned salvage instead uses a sticky merge intent and EX writer lease,
    /// never signals Pi, and requires --settlement-key.
    Salvage {
        run_id: String,
        /// Merge target branch. Defaults to the run's recorded `source_branch`.
        #[arg(long)]
        source: Option<String>,
        /// Optional §7.3 report payload (JSON file) to submit on the salvage
        /// merge, forwarded to `run merge` (stamped `via: "explicit-merge"`).
        #[arg(long)]
        report_file: Option<std::path::PathBuf>,
        /// Permit fencing a *live* worker: SIGTERM the recorded agent pid
        /// (only ever when its start-time identity matches). Without it, a
        /// still-alive original worker is a refusal — salvage never kills a
        /// running worker implicitly.
        #[arg(long)]
        fence: bool,
        /// Stable operation key required for caller-owned salvage.
        #[arg(long)]
        settlement_key: Option<String>,
        /// Resolve inputs and report the planned salvage (worker state,
        /// whether a fence would fire, the planned merge) without fencing or
        /// merging anything.
        #[arg(long)]
        dry_run: bool,
    },
    /// Remove a failed, cancelled, or done node's retained work after durable authorization.
    /// Caller-owned runs must be failed or cancelled and require --force and
    /// --settlement-key; never changes status.
    Discard {
        run_id: String,
        /// Stable key for caller-owned discard; on cancelled runs reuse the cancel key.
        #[arg(long)]
        settlement_key: Option<String>,
        /// Select one retained node. Required when more than one is present.
        #[arg(long)]
        node: Option<String>,
        /// Non-empty audit reason for permanently deleting the retained work.
        #[arg(long)]
        reason: String,
        /// Acknowledge deletion of verified staged, modified, and untracked
        /// work, or of a worktree with populated submodules. Never bypasses
        /// identity or Git-verification failures.
        #[arg(long)]
        force: bool,
        /// Perform all read-only eligibility checks and report the plan without
        /// recording authorization or deleting resources.
        #[arg(long)]
        dry_run: bool,
    },
    /// Record a sticky caller-owned settlement intent and probe the writer lease.
    /// Does NOT merge, cancel, salvage, discard or authorize cleanup.
    SettlementIntent {
        /// Exact full run ID.
        run_id: String,
        #[arg(long)]
        node: String,
        #[arg(long, value_enum)]
        operation: SettlementOperationArg,
        #[arg(long)]
        key: String,
        #[arg(long)]
        actor: String,
        #[arg(long)]
        reason: Option<String>,
    },
    /// Wait for runs to settle (terminal, stalled, or needing attention).
    /// Use `--terminal` to wait strictly for `done | failed | cancelled`.
    /// Emits a structured summary so callers stop hand-rolling poll loops.
    /// Read-only except recording a delivered context notice. Exit codes:
    /// `0` condition met, `1` usage/unknown run, `2` timeout, `3`
    /// (`--fail-on-error`) a settled run failed, `4` check-in, `5` context-size
    /// threshold notice (not completion; `--ignore-context-notices` keeps
    /// waiting past notices while still telling them).
    Wait {
        /// One or more run ids (or resident names) to wait on. A resident
        /// settles as soon as it reports its round (`round_reported: true`).
        #[arg(required = true, num_args = 1..)]
        run_id: Vec<String>,
        /// Return once *every* listed run settles (default).
        #[arg(long, conflicts_with = "any")]
        all: bool,
        /// Return as soon as *one* listed run settles.
        #[arg(long)]
        any: bool,
        /// Give up after this duration (e.g. `30s`, `5m`, `1h`; a bare integer
        /// is seconds, so `2400` == `2400sec`); exit code `2` distinguishes
        /// timeout from a met condition. Defaults to `6h` — a sane ceiling so a
        /// wait on a stuck run can never block an orchestrator forever; pass a
        /// larger value for a long campaign.
        #[arg(long, value_parser = wait::parse_duration, default_value = "6h")]
        timeout: Option<Duration>,
        /// Return a live snapshot after this positive interval if the wait condition
        /// is still unmet (e.g. `30m`). Outcome `check-in`, exit `4`, never completion
        /// or timeout. Reinvoke to continue waiting. Timeout wins equal deadlines.
        #[arg(long, value_parser = wait::parse_check_in)]
        check_in: Option<Duration>,
        /// Wait only for terminal status, ignoring non-terminal attention signals
        /// (including awaiting input, worker questions, a worker blocked before
        /// its first turn, `startup_blocked`, a live worker whose last model turn
        /// ended in an error or rate limit, `turn_error`, or a live worker with no
        /// transcript progress for the interval, `no_progress`). Default wait still
        /// wakes for attention, and at once for an open `node ask` question
        /// (`asked: true`, `open_ask`): answer it with `run answer`. A structured
        /// `pending_dialog` also wakes a default wait; inspect it with `run dialog`.
        #[arg(long)]
        terminal: bool,
        /// Do not end the wait on context-size notices. Each pending notice is
        /// still claimed as delivered, written to stderr as a JSONL event (with
        /// `event: "context-size-notice"`) when it arrives, and collected in
        /// `data.runs[].context_size_notices` of the final envelope; the wait
        /// continues to its normal condition, `--timeout` or `--check-in`.
        /// Without this flag a default wait returns exit `5` at the first
        /// notice. Works with `--terminal`, which otherwise ignores notices
        /// without delivering them.
        #[arg(long)]
        ignore_context_notices: bool,
        /// Exit `3` for failure or error attention (including a final turn error
        /// or structured transport failure), not for a question or native dialog.
        #[arg(long)]
        fail_on_error: bool,
        /// Emit one JSONL line per run state-transition to stderr for live UIs.
        #[arg(long)]
        progress: bool,
        /// Override the internal poll cadence (default: bounded backoff,
        /// 100ms→2s). Callers shouldn't normally need this.
        #[arg(long, value_parser = wait::parse_duration)]
        poll_interval: Option<Duration>,
    },
    /// Restart the run's supervisor process. Refuses if the recorded
    /// supervisor PID is still alive. Spawns `taskfleet supervise
    /// <run-id>` detached with stdout/stderr → `supervisor.stderr.log`.
    Reattach {
        run_id: String,
        /// Manual Pi only: replace supervision of this exact live native invocation.
        #[arg(long, requires = "idempotency_key", conflicts_with_all = ["once", "max_iter"])]
        target: Option<String>,
        /// Original key for scoped supervisor replacement.
        #[arg(long, requires = "target")]
        idempotency_key: Option<String>,
        /// Pass `--once` to the spawned supervisor (test-only).
        #[arg(long, hide = true)]
        once: bool,
        /// Pass `--max-iter <n>` to the spawned supervisor (test-only).
        #[arg(long, hide = true)]
        max_iter: Option<u32>,
    },
}

#[derive(Debug, Clone, Copy, ValueEnum)]
#[clap(rename_all = "kebab-case")]
pub enum DecidedByArg {
    Agent,
    Person,
}

#[derive(Debug, Clone, Copy, ValueEnum)]
#[clap(rename_all = "kebab-case")]
pub enum SettlementOperationArg {
    Merge,
    Cancel,
    Discard,
}

impl From<SettlementOperationArg> for taskfleet_core::schema::SettlementOperation {
    fn from(value: SettlementOperationArg) -> Self {
        use taskfleet_core::schema::SettlementOperation as Op;
        match value {
            SettlementOperationArg::Merge => Op::Merge,
            SettlementOperationArg::Cancel => Op::Cancel,
            SettlementOperationArg::Discard => Op::Discard,
        }
    }
}

#[derive(Subcommand, Debug)]
pub enum SessionAction {
    /// Return persistent lock paths and immutable identities for a caller-owned run.
    Fence {
        run_id: String,
        #[arg(long)]
        node: String,
        #[arg(long)]
        checkout: String,
    },
    /// Reserve a Pi UUID before Start (no path exists yet); requires inherited gate EX and writer SH FDs.
    /// The reply alone is NOT launch permission: the host holds both through Pi Start.
    Reserve {
        run_id: String,
        #[arg(long)]
        node: String,
        #[arg(long, value_parser = clap::value_parser!(u64).range(1..))]
        generation: u64,
        #[arg(long)]
        pi_session_id: String,
        #[arg(long)]
        checkout: String,
        #[arg(long)]
        gate_fd: i32,
        #[arg(long)]
        writer_fd: i32,
    },
    /// Attest one generation-bound Pi lifecycle transition. Never authorizes settlement.
    Update {
        /// Exact full run ID.
        run_id: String,
        #[arg(long)]
        node: String,
        #[arg(long, value_parser = clap::value_parser!(u64).range(1..))]
        generation: u64,
        #[arg(long)]
        pi_session_id: String,
        #[arg(long)]
        session_path: Option<String>,
        #[arg(long)]
        checkout: String,
        #[arg(long, value_enum)]
        state: session::PiStateArg,
        /// Required for failed/exited/uncertain, forbidden for started.
        #[arg(long)]
        reason: Option<String>,
        #[arg(long)]
        dry_run: bool,
    },
    /// Bind the discovered native file after Pi Start to the reserved UUID/generation. Immutable;
    /// an identical retry succeeds after revalidating the source. No Pi is launched.
    Bind {
        /// Exact full 26-character run ID (prefixes are not accepted).
        run_id: String,
        #[arg(long)]
        node: String,
        #[arg(long)]
        pi_session_id: String,
        /// Required when binding a reserved launch; omit for legacy direct binding.
        #[arg(long, value_parser = clap::value_parser!(u64).range(1..))]
        generation: Option<u64>,
        #[arg(long)]
        session_path: String,
        #[arg(long)]
        checkout: String,
        /// No truthful dry run can reserve an open native file or its writer.
        #[arg(long)]
        dry_run: bool,
    },
}

pub(crate) fn parse_pi_trust_default(
    raw: &str,
) -> Result<taskfleet_core::schema::PiTrustDefault, String> {
    use taskfleet_core::schema::PiTrustDefault::{Approve, NoApprove};
    match raw {
        "approve" => Ok(Approve),
        "no-approve" => Ok(NoApprove),
        _ => Err("expected approve or no-approve".into()),
    }
}

pub fn dispatch(action: RunAction, spec: &OutputSpec, warnings: &[String]) -> Result<(), CliError> {
    match action {
        RunAction::Create {
            agent_owner,
            kind,
            title,
            continue_from,
            source_repo,
            source_branch,
            task,
            prompt_file,
            layout,
            worker_launch,
            harness,
            profile,
            model_fallback,
            interactive,
            no_hooks,
            headless,
            tmux_session,
            agent_startup_timeout,
            parent_run_id,
            parent_node_id,
            notify,
            resident,
            name,
            idle_expiry,
            no_parent,
            idempotency_key,
            expected_launch,
            expected_checkout,
            recover_reservation,
            dry_run,
            skip_materialize,
            pi_trust_default,
        } => create::run(create::Args {
            agent_owner: agent_owner.into(),
            skip_materialize,
            pi_trust_default,
            kind: kind.map(Into::into),
            title,
            continue_from,
            source_repo,
            source_branch,
            task,
            prompt_file,
            layout,
            worker_launch,
            harness,
            profile,
            model_fallback,
            interactive,
            no_hooks,
            headless,
            tmux_session,
            agent_startup_timeout,
            parent_run_id,
            parent_node_id,
            notify,
            resident,
            name,
            idle_expiry,
            no_parent,
            idempotency_key,
            expected_launch,
            expected_checkout,
            recover_reservation,
            dry_run,
            spec,
            warnings,
        }),
        RunAction::UpgradeHome { plan, dry_run } => upgrade_home::run(&plan, dry_run, spec),
        RunAction::InitIsolated { wait_secs } => {
            admission::init_isolated(wait_secs, spec, warnings)
        }
        RunAction::UpgradeLock {
            wait_secs,
            command_timeout_secs,
            command,
            recover,
            confirm_quiescent,
            allow_live_runs,
            target_state_schema,
            legacy_predecessor,
            predecessor_sha256,
            abandon_stale_creations,
        } => admission::upgrade(
            admission::UpgradeArgs {
                wait_secs,
                command_timeout_secs,
                argv: command,
                recover,
                confirm_quiescent,
                allow_live_runs,
                target_state_schema,
                predecessor: legacy_predecessor.zip(predecessor_sha256),
                abandon_stale_creations,
            },
            spec,
            warnings,
        ),
        RunAction::List {
            status,
            kind,
            repo,
            creator_session,
        } => list::run(list::Args {
            status,
            kind,
            repo,
            creator_session,
            spec,
            warnings,
        }),
        RunAction::Attach { run_id } => attach::run(&run_id, spec, warnings),
        RunAction::Show { run_id, current } => {
            let run_id = if current {
                let root = crate::home::root_dir()?;
                let cwd = std::env::current_dir().map_err(|e| {
                    CliError::system("io_error", format!("read current directory: {e}"))
                })?;
                ownership::resolve_current(&root, &cwd)?.to_string()
            } else {
                resident::canonical_run_arg(run_id.expect("clap requires run_id unless --current"))?
            };
            show::run(&run_id, spec, warnings)
        }
        RunAction::SettlementIntent {
            run_id,
            node,
            operation,
            key,
            actor,
            reason,
        } => writer_fence::settlement_intent(
            &run_id,
            &node,
            operation.into(),
            &key,
            &actor,
            reason.as_deref(),
            spec,
            warnings,
        ),
        RunAction::Session {
            action:
                SessionAction::Fence {
                    run_id,
                    node,
                    checkout,
                },
        } => session::fence(&run_id, &node, &checkout, spec, warnings),
        RunAction::Session {
            action:
                SessionAction::Reserve {
                    run_id,
                    node,
                    generation,
                    pi_session_id,
                    checkout,
                    gate_fd,
                    writer_fd,
                },
        } => session::reserve(session::ReserveArgs {
            run_id: &run_id,
            node_id: &node,
            generation,
            pi_id: &pi_session_id,
            checkout: &checkout,
            gate_fd,
            writer_fd,
            spec,
            warnings,
        }),
        RunAction::Session {
            action:
                SessionAction::Update {
                    run_id,
                    node,
                    generation,
                    pi_session_id,
                    session_path,
                    checkout,
                    state,
                    reason,
                    dry_run,
                },
        } => session::update(session::UpdateArgs {
            run_id: &run_id,
            node_id: &node,
            generation,
            pi_id: &pi_session_id,
            path: session_path.as_deref(),
            checkout: &checkout,
            state,
            reason: reason.as_deref(),
            dry_run,
            spec,
            warnings,
        }),
        RunAction::Session {
            action:
                SessionAction::Bind {
                    run_id,
                    node,
                    pi_session_id,
                    generation,
                    session_path,
                    checkout,
                    dry_run,
                },
        } => session::bind(
            dry_run,
            &run_id,
            &node,
            &pi_session_id,
            &session_path,
            &checkout,
            generation,
            spec,
            warnings,
        ),
        RunAction::Message {
            run_id,
            node,
            text,
            body_file,
            wait_exit,
            idempotency_key,
            round_model,
            follow_up,
            target,
            origin,
        } => message::run(message::Args {
            run_id: &run_id,
            node: &node,
            text: text.as_deref(),
            body_file: body_file.as_deref(),
            wait_exit,
            idempotency_key: idempotency_key.as_deref(),
            round_model: round_model.as_deref(),
            follow_up,
            target: target.as_deref(),
            origin: origin.as_deref(),
            spec,
            warnings,
        }),
        #[cfg(target_os = "linux")]
        RunAction::Receipt { run, request_id } => {
            structured_owner::parent::receipt(&run, request_id, spec, warnings)
        }
        #[cfg(target_os = "linux")]
        RunAction::ConversationOperation {
            run,
            operation,
            target,
            idempotency_key,
            dialog_id,
        } => structured_owner::conversation::operation(
            &run,
            operation,
            &target,
            idempotency_key.as_deref(),
            dialog_id,
            spec,
            warnings,
        ),
        #[cfg(target_os = "linux")]
        RunAction::Dialog { run, dialog_id } => {
            structured_owner::parent::dialog(&run, dialog_id, spec, warnings)
        }
        #[cfg(target_os = "linux")]
        RunAction::Reply {
            run,
            dialog_id,
            idempotency_key,
            body_file,
            target,
            origin,
        } => structured_owner::parent::reply(
            &run,
            dialog_id,
            &idempotency_key,
            body_file.as_deref(),
            target.as_deref(),
            origin.as_deref(),
            spec,
            warnings,
        ),
        #[cfg(target_os = "linux")]
        RunAction::ResumeConversation { run, target } => {
            structured_owner::conversation::resume(&run, &target, spec, warnings)
        }
        #[cfg(target_os = "linux")]
        RunAction::AdoptConversation {
            profile,
            binding_file,
            origin,
        } => {
            structured_owner::conversation::adopt(&profile, &binding_file, &origin, spec, warnings)
        }
        #[cfg(target_os = "linux")]
        RunAction::Conversation { run, follow } => {
            structured_owner::conversation::history(&run, follow, spec, warnings)
        }
        #[cfg(target_os = "linux")]
        RunAction::Capabilities { profile } => {
            structured_owner::conversation::preview(&profile, spec, warnings)
        }
        #[cfg(not(target_os = "linux"))]
        RunAction::Receipt { .. }
        | RunAction::ConversationOperation { .. }
        | RunAction::Dialog { .. }
        | RunAction::Reply { .. }
        | RunAction::ResumeConversation { .. }
        | RunAction::AdoptConversation { .. }
        | RunAction::Conversation { .. }
        | RunAction::Capabilities { .. } => Err(CliError::user(
            "structured_controls_unsupported",
            "structured controls require Linux",
        )),
        RunAction::Land {
            run,
            node,
            wait_exit,
            dry_run,
        } => land::run(land::Args {
            run,
            node,
            wait_exit,
            dry_run,
            spec,
            warnings,
        }),
        RunAction::Answer {
            run_id,
            ask_id,
            node,
            text,
            body_file,
            choice,
            decided_by,
        } => {
            let reply = match (text, body_file, choice) {
                (Some(t), None, None) => ask::Reply::Text(t),
                (None, Some(path), None) => ask::Reply::Text(read_answer_file(&path)?),
                (None, None, Some(c)) => ask::Reply::Choice(c),
                (Some(text), None, Some(choice)) => ask::Reply::ChoiceWithText { choice, text },
                _ => {
                    return Err(CliError::user(
                        "invalid_answer",
                        "pass --text, --body-file, --choice, or --choice with --text",
                    ))
                }
            };
            ask::answer(ask::AnswerArgs {
                run_id: resident::canonical_run_arg(run_id)?,
                node_id: node,
                ask_id,
                reply,
                decided_by: match decided_by {
                    DecidedByArg::Agent => "agent",
                    DecidedByArg::Person => "person",
                },
                spec,
                warnings,
            })
        }
        RunAction::Escalate {
            run_id,
            ask_id,
            node,
            extend,
            note,
        } => ask::escalate(ask::EscalateArgs {
            run_id: resident::canonical_run_arg(run_id)?,
            node_id: node,
            ask_id,
            extend,
            note,
            spec,
            warnings,
        }),
        RunAction::Interrupt {
            run,
            node,
            wait_exit,
            dry_run,
            target,
            idempotency_key: key,
        } => {
            if let Some(target) = target {
                #[cfg(target_os = "linux")]
                if node == "n-0001" {
                    return structured_owner::conversation::stop(
                        &run,
                        &target,
                        key.as_deref(),
                        false,
                        spec,
                        warnings,
                    );
                }
                #[cfg(not(target_os = "linux"))]
                let _ = (target, key);
                return Err(CliError::user(
                    "invalid_conversation_target",
                    "conversation interrupt requires Linux and the single conversation node",
                ));
            }
            interrupt::run(interrupt::Args {
                run,
                node,
                wait_exit,
                dry_run,
                spec,
                warnings,
            })
        }
        RunAction::Cancel {
            run_id,
            node,
            with_children,
            dry_run,
            reason,
            note,
            settlement_key,
            target,
            idempotency_key: key,
        } => {
            if let Some(target) = target {
                #[cfg(target_os = "linux")]
                return structured_owner::conversation::stop(
                    &run_id,
                    &target,
                    key.as_deref(),
                    true,
                    spec,
                    warnings,
                );
                #[cfg(not(target_os = "linux"))]
                {
                    let _ = (target, key);
                    return Err(CliError::user(
                        "invalid_conversation_target",
                        "conversation end requires Linux",
                    ));
                }
            }
            cancel::run(
                &resident::canonical_run_arg(run_id)?,
                node.as_deref(),
                with_children,
                dry_run,
                cancel::reason_or_note(reason.as_deref(), note.as_deref())?,
                settlement_key.as_deref(),
                spec,
                warnings,
            )
        }
        RunAction::Merge {
            run_id,
            source,
            node_id,
            report_file,
            settlement_key,
            actor,
            dry_run,
        } => merge::run(merge::Args {
            run_id: resident::canonical_run_arg(run_id)?,
            source,
            node_id,
            report_file,
            settlement_key,
            actor,
            dry_run,
            spec,
            warnings,
        }),
        RunAction::Salvage {
            run_id,
            source,
            report_file,
            fence,
            settlement_key,
            dry_run,
        } => salvage::run(salvage::Args {
            run_id,
            source,
            report_file,
            fence,
            settlement_key,
            dry_run,
            spec,
            warnings,
        }),
        RunAction::Discard {
            run_id,
            settlement_key,
            node,
            reason,
            force,
            dry_run,
        } => discard::run(discard::Args {
            run_id,
            settlement_key,
            node,
            reason,
            force,
            dry_run,
            spec,
            warnings,
        }),
        RunAction::Wait {
            run_id,
            all: _,
            any,
            timeout,
            check_in,
            terminal,
            ignore_context_notices,
            fail_on_error,
            progress,
            poll_interval,
        } => wait::run(wait::Args {
            run_ids: if crate::store::active().is_some() {
                run_id
            } else {
                run_id
                    .into_iter()
                    .map(resident::canonical_run_arg)
                    .collect::<Result<_, _>>()?
            },
            any,
            timeout,
            check_in,
            mode: if terminal {
                wait::WaitMode::TerminalOnly
            } else {
                wait::WaitMode::AttentionOrTerminal
            },
            ignore_context_notices,
            fail_on_error,
            progress,
            poll_interval,
            spec,
            warnings,
        }),
        RunAction::Reattach {
            run_id,
            target,
            idempotency_key,
            once,
            max_iter,
        } => match (target, idempotency_key) {
            #[cfg(target_os = "linux")]
            (Some(target), Some(key)) => structured_owner::conversation::replace_supervisor(
                &run_id, &target, &key, spec, warnings,
            ),
            (None, None) => reattach::run(&run_id, once, max_iter, spec, warnings),
            _ => Err(CliError::user(
                "conversation_recovery_unavailable",
                "scoped conversation recovery requires Linux and an exact target and key",
            )),
        },
    }
}

/// Map a `Kind` to its default `Lifecycle`. Thin alias over
/// [`Kind::lifecycle`] so CLI call sites keep their existing
/// free-function spelling while the source of truth lives in core.
pub fn lifecycle_for(k: Kind) -> Lifecycle {
    k.lifecycle()
}

/// A parsed-but-unresolved CLI run selector: either a fully-validated exact
/// [`RunId`] or a well-formed shorter *prefix* (like `git` short SHAs) awaiting a
/// directory scan.
///
/// Prefix (fuzzy) resolution is a **CLI-only** concern — it exists so a human or
/// AI caller can address a run by an unambiguous short id. Internal, supervisor,
/// reducer, and event-data paths never construct a [`RunSelector::Prefix`]: they
/// already hold a typed [`RunId`] and call [`run_paths_exact`] directly, so a
/// truncated id can never silently fuzzy-resolve to the wrong run (a
/// confused-deputy risk). A `Prefix` is only ever produced by
/// [`RunSelector::parse`] on a raw CLI argument and only ever resolved at verb
/// entry via [`RunSelector::resolve`] (or the [`run_paths_from_cli_arg`]
/// convenience).
#[derive(Debug)]
pub enum RunSelector {
    /// A fully-validated 26-char ULID — resolves with no directory scan.
    Exact(RunId),
    /// A well-formed shorter run-id prefix awaiting resolution against
    /// `<root>/runs/`. The payload is [`RunIdPrefix`], whose private field can
    /// only be built by [`RunSelector::parse`] — so no code outside this module
    /// can hand-construct a prefix and feed it to [`RunSelector::resolve`], which
    /// is what makes fuzzy resolution a *type-level* CLI-only concern rather than
    /// a convention.
    Prefix(RunIdPrefix),
}

/// A well-formed run-id prefix, constructible **only** via
/// [`RunSelector::parse`] (the private field seals it). This is the type-level
/// half of the confused-deputy guarantee: an internal caller cannot fabricate a
/// `RunSelector::Prefix` to route a truncated id through fuzzy resolution.
#[derive(Debug)]
pub struct RunIdPrefix(String);

impl RunIdPrefix {
    fn as_str(&self) -> &str {
        &self.0
    }
}

impl RunSelector {
    /// Classify a raw CLI run-id argument as an exact ULID or a well-formed
    /// prefix, rejecting malformed input up front.
    ///
    /// - A full-length value must be an exact valid ULID → [`RunSelector::Exact`]
    ///   (no scan needed to resolve later), preserving the existing exact-id
    ///   behaviour and each caller's own valid-but-missing `run_not_found`.
    /// - A shorter, well-formed value becomes a [`RunSelector::Prefix`] to be
    ///   matched against the run directories under `<root>/runs/` at resolve time.
    /// - A malformed value (empty, non-Crockford char, impossible leading digit,
    ///   over-length non-ULID) surfaces `invalid_run_id`, keeping a typo distinct
    ///   from a well-formed-but-unknown prefix.
    pub fn parse(arg: &str) -> Result<Self, CliError> {
        // Full-length (or longer): must be an exact ULID. A 26-char string that is
        // not a valid ULID (wrong charset, timestamp overflow) stays
        // `invalid_run_id` rather than being reinterpreted as a length-26 prefix
        // that matches nothing.
        if arg.len() >= RunId::LEN {
            return RunId::parse_str(arg).map(RunSelector::Exact).map_err(|e| {
                CliError::user(
                    "invalid_run_id",
                    format!("run id {arg:?} is not a valid ULID: {e}"),
                )
                .with_invalid_value(arg)
            });
        }
        // Shorter than a ULID: a prefix. Reject a malformed prefix up front so a
        // typo is `invalid_run_id`, not a silent no-match.
        if !is_run_id_prefix(arg) {
            return Err(CliError::user(
                "invalid_run_id",
                format!(
                    "run id {arg:?} is not a valid ULID or run-id prefix: \
                     expected up to {} lowercase Crockford base32 characters (leading 0-7)",
                    RunId::LEN
                ),
            )
            .with_invalid_value(arg));
        }
        Ok(RunSelector::Prefix(RunIdPrefix(arg.to_string())))
    }

    /// Resolve to a typed [`RunId`], scanning `<root>/runs/` **only** for a
    /// [`RunSelector::Prefix`]. An [`RunSelector::Exact`] returns verbatim with no
    /// scan, so the supervisor's hot lookups (which always pass full child ids)
    /// pay nothing — but they get there through [`run_paths_exact`], never here.
    pub fn resolve(self, root: &Path) -> Result<RunId, CliError> {
        match self {
            RunSelector::Exact(rid) => Ok(rid),
            RunSelector::Prefix(prefix) => resolve_prefix(root, prefix.as_str()),
        }
    }
}

/// Scan `<root>/runs/` for the single run whose id starts with `arg` (assumed a
/// well-formed prefix — [`RunSelector::parse`] has already rejected malformed
/// input): exactly one match resolves; several match surfaces `ambiguous_run_id`
/// (listing the candidates in `expected`); none match surfaces `run_not_found`.
///
/// The prefix scan is a best-effort read of the runs directory, deliberately NOT
/// under a namespace lock (no such lock exists — a run is not known until after
/// the scan). It fails *closed*: a `read_dir` iteration error propagates as
/// `io_error` rather than dropping a candidate, so an ambiguous prefix can never
/// be silently narrowed to a single (wrong) match. A run created or torn down
/// concurrently with the scan is an accepted race — a resolved id that is then
/// deleted before the caller locks it surfaces as the caller's own
/// `run_not_found` (see e.g. `cancel`'s `NotFound` handling).
fn resolve_prefix(root: &Path, arg: &str) -> Result<RunId, CliError> {
    let runs_dir = runs_root(root);
    let entries = match std::fs::read_dir(&runs_dir) {
        Ok(entries) => entries,
        // No runs dir yet ⇒ no run can match ⇒ not-found (not a system error).
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Err(prefix_not_found(arg)),
        Err(e) => {
            return Err(CliError::system(
                "io_error",
                format!("read_dir {}: {}", runs_dir.display(), e),
            ))
        }
    };
    // Fail closed: propagate a per-entry iteration error instead of dropping the
    // entry (a dropped candidate could turn an ambiguous prefix into a falsely
    // unique one and then act on the wrong run).
    let mut matches: Vec<RunId> = Vec::new();
    for entry in entries {
        let entry = entry.map_err(|e| {
            CliError::system(
                "io_error",
                format!("read_dir {}: {}", runs_dir.display(), e),
            )
        })?;
        let Some(name) = entry.file_name().to_str().map(str::to_string) else {
            continue;
        };
        // Match on the entry NAME being a valid run id sharing the prefix; a
        // foreign dir (non-ULID name) can never be resolved to. Entry type is not
        // filtered — an exact-id lookup lets `from_validated` surface a
        // `corrupt_run` for a symlinked run dir, so counting it as a candidate
        // keeps prefix and exact addressing consistent for that corruption case.
        if name.starts_with(arg) {
            if let Ok(rid) = RunId::parse_str(&name) {
                matches.push(rid);
            }
        }
    }
    match matches.len() {
        0 => Err(prefix_not_found(arg)),
        1 => Ok(matches.pop().expect("len checked == 1")),
        n => {
            // Sort only here, where the candidate list is actually emitted, so a
            // deterministic error is presented without paying for a sort on the
            // common unique / not-found paths.
            matches.sort();
            Err(CliError::user(
                "ambiguous_run_id",
                format!(
                    "run id prefix {arg:?} matches {n} runs; use more characters to disambiguate"
                ),
            )
            .with_invalid_value(arg)
            .with_expected(serde_json::Value::Array(
                matches
                    .into_iter()
                    .map(|r| serde_json::Value::String(r.as_str().to_string()))
                    .collect(),
            )))
        }
    }
}

/// `run_not_found` for a well-formed prefix that matched no run.
fn prefix_not_found(arg: &str) -> CliError {
    CliError::user(
        "run_not_found",
        format!("no run matching id prefix {arg:?}"),
    )
    .with_invalid_value(arg)
}

/// Resolve `<root>/runs/<run-id>` from a **typed** [`RunId`] and return validated
/// `RunPaths` — **exact-only, no directory scan**.
///
/// This is the path helper every internal, supervisor, reducer, and event-data
/// call site uses: they already hold a validated [`RunId`], so there is no
/// truncated string that could fuzzy-resolve to the wrong run. Prefix
/// resolution is deliberately *not* reachable from here — it lives only in
/// [`RunSelector`] / [`run_paths_from_cli_arg`], gated to CLI verb entry.
///
/// `run_dir` only accepts a `RunId`, so a `..`/absolute component can never
/// reach the filesystem, and `from_validated` runs the symlink-root guard (a
/// symlinked run dir maps to the `corrupt_run` envelope rather than being
/// silently followed).
///
/// Scope of the guarantee: this closes the *truncation → prefix* confused-deputy
/// route only. It does NOT prove the named run is actually a child of / related
/// to the caller — a corrupt or forged event carrying a *valid but unrelated*
/// full ULID still resolves to that other run. Reciprocal parent/child
/// validation is separate hardening (see the `run-paths-typed-selector-split`
/// spinoffs), not something the id type can enforce.
pub fn run_paths_exact(root: &Path, run_id: &RunId) -> Result<RunPaths, CliError> {
    let dir = taskfleet_core::run_dir(root, run_id);
    RunPaths::from_validated(dir, run_id.clone()).map_err(from_core)
}

/// Resolve `<root>/runs/<run-id>` from a raw **CLI** run-id argument and return
/// validated `RunPaths`.
///
/// Accepts an unambiguous run-id prefix as well as a full ULID (see
/// [`RunSelector`]) — this is the CLI verb-entry chokepoint for verbs that
/// intentionally accept a human/AI-entered run *selector*, so prefix acceptance
/// is uniform across them. It is `pub(crate)` and named for its role so an
/// internal caller does not reach for it by muscle memory: internal, supervisor,
/// reducer, and event-data paths hold a typed [`RunId`] and call
/// [`run_paths_exact`], which cannot fuzzy-resolve. (Relationship pointers like
/// `run create --parent-run-id` are exact-only — they validate with
/// [`parse_run_id`] and never route through here.)
///
/// A malformed run-id is a distinct, machine-actionable error class from a
/// well-formed id that simply names no run, so it surfaces as `invalid_run_id`
/// carrying the core validator's reason (length, charset, ULID range) rather
/// than being collapsed into `run_not_found`. Callers that look a run up by id
/// still emit their own `run_not_found` for the valid-but-missing case.
pub(crate) fn run_paths_from_cli_arg(root: &Path, run_id: &str) -> Result<RunPaths, CliError> {
    // Resolve a prefix (if any) to a typed, already-validated run id, then hand
    // off to the exact path helper. Prefix resolution happens here and nowhere
    // downstream.
    let rid = RunSelector::parse(run_id)?.resolve(root)?;
    run_paths_exact(root, &rid)
}

/// Trim a CLI string argument and reject empty/whitespace-only values.
pub fn require_nonempty(value: &str, field: &str) -> Result<String, CliError> {
    let trimmed = value.trim();
    if trimmed.is_empty() {
        return Err(CliError::user(
            "invalid_value",
            format!("--{field} must not be empty or whitespace-only"),
        )
        .with_invalid_value(value));
    }
    Ok(trimmed.to_string())
}

/// Map an id-validation failure to the CLI's `invalid_id` error envelope,
/// carrying the offending value (`invalid_value`) and the accepted-shape hint
/// (`expected`, e.g. `n-NNNN`). This is the single boundary where a malformed
/// id surfaces to an AI caller; the typed newtype is the only thing a path
/// helper will accept downstream.
pub fn invalid_id(value: &str, err: &IdValidationError) -> CliError {
    CliError::user("invalid_id", err.to_string())
        .with_invalid_value(value)
        .with_expected(serde_json::Value::String(err.expected().to_string()))
}

/// Validate a `run_id` clap or event-data argument into a typed [`RunId`].
/// CLI verb-entry call sites instead go through [`run_paths_from_cli_arg`], which
/// both validates and builds the [`RunPaths`]; use this when only validation of a
/// bare run-id string is needed (e.g. an event-data `child_run_id`).
pub fn parse_run_id(value: &str) -> Result<RunId, CliError> {
    RunId::parse_str(value).map_err(|e| invalid_id(value, &e))
}

/// Validate a `node_id` clap argument into a typed [`NodeId`] before it can
/// reach any path helper.
/// Read a `run answer --body-file`, bounded to the answer limit plus one byte.
fn read_answer_file(path: &Path) -> Result<String, CliError> {
    use std::io::Read as _;
    let max = taskfleet_core::reducer::MAX_ASK_ANSWER_BYTES;
    let f = std::fs::File::open(path).map_err(|e| {
        CliError::user("invalid_body_file", format!("open {}: {e}", path.display()))
            .with_invalid_value(path.display().to_string())
    })?;
    let mut bytes = Vec::new();
    f.take(max as u64 + 1)
        .read_to_end(&mut bytes)
        .map_err(|e| {
            CliError::user("invalid_body_file", format!("read {}: {e}", path.display()))
        })?;
    String::from_utf8(bytes).map_err(|e| {
        CliError::user(
            "invalid_body_file",
            format!("{} is not UTF-8: {e}", path.display()),
        )
    })
}

pub fn parse_node_id(value: &str) -> Result<NodeId, CliError> {
    NodeId::parse_str(value).map_err(|e| invalid_id(value, &e))
}

/// Render a `Kind` as its canonical kebab-case wire string. Delegates to
/// [`Kind::wire_name`] — the single source of truth — so create/list/show/json/
/// text stay aligned with the enum (including the read-only `unknown` catch-all
/// a legacy on-disk run decodes to).
pub fn kind_kebab(k: Kind) -> &'static str {
    k.wire_name()
}

/// Refuse a MUTATING operation on a run recorded under a kind removed in the 0.2
/// cut ([`Kind::Unknown`] — `code`, `orchestrate`, `orchestrated`, `bugfix`,
/// `make-skill`, or any future/unknown wire value).
///
/// Such a run stays decodable so `run list` / `run show` / `doctor` can REPORT
/// it (ADR §D7 — the on-disk evidence corpus is never deleted), but it is
/// **read-only**: mutating it would append to its event log and rewrite
/// `manifest.json`, and because `Kind::Unknown` re-serializes to `"unknown"`
/// that write would destroy the original kind provenance the corpus preserves.
/// Refusing here makes "read-only" an enforced invariant rather than a
/// convention. Callers guard before their first append (merge / cancel /
/// supervise).
pub fn reject_legacy_kind(kind: Kind, run_id: &str) -> Result<(), CliError> {
    if kind == Kind::Unknown {
        return Err(CliError::user(
            "legacy_run_read_only",
            format!(
                "run {run_id} was recorded under a run kind removed in 0.2 and is read-only — \
                 inspect it with `run show` / `run list` / `doctor`, but it cannot be mutated \
                 (merged, cancelled, or supervised)"
            ),
        )
        .with_invalid_value(run_id));
    }
    Ok(())
}

pub fn lifecycle_kebab(l: Lifecycle) -> &'static str {
    match l {
        Lifecycle::Autonomous => "autonomous",
        Lifecycle::Interactive => "interactive",
    }
}

pub fn status_kebab(s: taskfleet_core::Status) -> &'static str {
    use taskfleet_core::Status::{Blocked, Cancelled, Done, Failed, Pending, Running};
    match s {
        Pending => "pending",
        Running => "running",
        Blocked => "blocked",
        Done => "done",
        Failed => "failed",
        Cancelled => "cancelled",
    }
}

/// The status a read surface shows for a run. A completed handover keeps its
/// on-disk terminal status `done` (so older supervisors and readers still
/// understand the projection) while new readers see `handed-over`.
pub fn effective_status_kebab(
    status: taskfleet_core::Status,
    report: Option<&serde_json::Value>,
) -> &'static str {
    if status == taskfleet_core::Status::Done
        && report.is_some_and(taskfleet_core::is_handed_over_report)
    {
        "handed-over"
    } else {
        status_kebab(status)
    }
}

/// Resolve an exact typed run id across every readable store under its logical
/// home. Used for chain links and continuation; CLI selectors must still go
/// through [`run_paths_from_cli_arg`] or `store::Stores::selector`.
pub(crate) fn resolve_exact_across_stores(
    home_root: &std::path::Path,
    id: &taskfleet_core::RunId,
) -> Result<taskfleet_core::RunPaths, CliError> {
    if let Some((_, paths)) = crate::store::exact_path(id.as_str())? {
        return Ok(paths);
    }
    for root in crate::store::roots(home_root) {
        let paths = run_paths_exact(root, id)?;
        if paths.manifest().is_file() {
            return Ok(paths);
        }
    }
    Err(CliError::user(
        "run_not_found",
        format!("run {id} not found in any store"),
    ))
}

/// `<root>/runs/`.
pub fn runs_root(root: &Path) -> PathBuf {
    taskfleet_core::runs_dir(root)
}

/// Map a `core::Error` into a `CliError`.
///
/// Every flavor of *corrupt persisted state* collapses into one non-retryable
/// `corrupt_state` user error (exit 1): a malformed `events.jsonl` line
/// ([`CorruptEventLog`]), a projection whose embedded id contradicts its path
/// ([`CorruptProjection`]), malformed state-file JSON ([`Json`]/[`JsonBare`]),
/// and a state file written by an unsupported build
/// ([`UnsupportedSchemaVersion`]). These are all data-integrity faults the
/// caller must investigate, not transient I/O to retry — surfacing them under
/// one user code (exit 1) keeps an AI caller's retry loop from hammering a file
/// that will never parse. Where the variant carries them, the two mismatched
/// ids / the bad-vs-supported schema versions ride along in `invalid_value` /
/// `expected` for the operator to diff.
///
/// A symlinked run dir, subdir, or state file is a separate tampered-run fault
/// (`corrupt_run`, exit 1). Everything else — genuine transient I/O — collapses
/// into the generic `io_error` system class (exit 2).
///
/// [`CorruptEventLog`]: taskfleet_core::Error::CorruptEventLog
/// [`CorruptProjection`]: taskfleet_core::Error::CorruptProjection
/// [`Json`]: taskfleet_core::Error::Json
/// [`JsonBare`]: taskfleet_core::Error::JsonBare
/// [`UnsupportedSchemaVersion`]: taskfleet_core::Error::UnsupportedSchemaVersion
pub fn from_core(err: taskfleet_core::Error) -> CliError {
    match err {
        taskfleet_core::Error::CorruptEventLog { .. }
        | taskfleet_core::Error::Json { .. }
        | taskfleet_core::Error::JsonBare(_) => CliError::user("corrupt_state", err.to_string()),
        taskfleet_core::Error::CorruptProjection {
            ref expected_id,
            ref body_id,
            ..
        } => {
            let (expected_id, body_id) = (expected_id.clone(), body_id.clone());
            CliError::user("corrupt_state", err.to_string())
                .with_invalid_value(body_id)
                .with_expected(serde_json::Value::String(expected_id))
        }
        taskfleet_core::Error::UnsupportedSchemaVersion {
            found,
            ref supported,
            ..
        } => {
            let supported = supported.clone();
            CliError::user("corrupt_state", err.to_string())
                .with_invalid_value(found.to_string())
                .with_expected(serde_json::json!({ "supported_schema_versions": supported }))
        }
        // A symlinked run dir, subdir, or state file is a tampered or corrupted
        // run, not a transient I/O fault to retry — it surfaces as a distinct
        // `corrupt_run` user error (exit 1) so a retry loop doesn't chase a path
        // that will never be a regular file. The offending path rides along in
        // `invalid_value` so an operator can go straight to it.
        taskfleet_core::Error::SymlinkRunDir { ref path }
        | taskfleet_core::Error::SymlinkSubdir { ref path, .. }
        | taskfleet_core::Error::SymlinkStateFile { ref path, .. } => {
            let path = path.display().to_string();
            CliError::user("corrupt_run", err.to_string()).with_invalid_value(path)
        }
        // An empty idempotency key is a caller/client error, not a system fault —
        // the CLI boundary normally rejects it first, so this is the core backstop.
        taskfleet_core::Error::EmptyIdempotencyKey => {
            CliError::user("invalid_value", err.to_string()).with_invalid_value("")
        }
        taskfleet_core::Error::MergeInProgress { ref node_id } => {
            let node_id = node_id.clone();
            CliError::user("merge_in_progress", err.to_string()).with_invalid_value(node_id)
        }
        taskfleet_core::Error::MergeRecoveryUnverifiable { ref node_id } => {
            let node_id = node_id.clone();
            CliError::user("merge_recovery_unverifiable", err.to_string())
                .with_invalid_value(node_id)
        }
        other => CliError::system("io_error", other.to_string()),
    }
}

/// Fixtures for unit tests whose production paths check directory privacy.
/// `tempfile` and `create_dir_all` honour the caller's umask, so a fixture
/// built with them passes under umask 077 and fails under the common 0002.
#[cfg(test)]
pub(crate) mod private_fixture {
    use std::os::unix::fs::{DirBuilderExt, PermissionsExt};
    use std::path::Path;

    /// A disk-backed temporary HOME with mode 0700. Native Pi history is
    /// validated for group/other write on every ancestor, so the HOME a child
    /// test process uses must be private.
    pub(crate) fn private_home() -> tempfile::TempDir {
        let dir = tempfile::tempdir_in("/var/tmp").unwrap();
        std::fs::set_permissions(dir.path(), std::fs::Permissions::from_mode(0o700)).unwrap();
        dir
    }

    /// Create a Pi session store and its missing parents with mode 0700.
    pub(crate) fn create_private_store(path: &Path) {
        std::fs::DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(path)
            .unwrap();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn make_run_dir(root: &Path, id: &RunId) {
        std::fs::create_dir_all(taskfleet_core::run_dir(root, id)).unwrap();
    }

    /// The exact path is closed to a truncated id at the **type level**:
    /// `run_paths_exact` accepts only a `&RunId`, and a `<26`-char string can
    /// never become one — `parse_run_id` rejects it loudly as `invalid_id`
    /// rather than letting it fuzzy-resolve to some other run (the confused-deputy
    /// risk this split exists to remove).
    #[test]
    fn run_paths_exact_only_accepts_a_full_typed_id() {
        let tmp = tempfile::TempDir::new().unwrap();
        let root = tmp.path();
        let full = taskfleet_core::new_run_id();
        let rid = parse_run_id(&full).unwrap();
        make_run_dir(root, &rid);

        // A full typed id resolves exactly, no scan.
        let paths = run_paths_exact(root, &rid).unwrap();
        assert_eq!(paths.run_id.as_str(), full);

        // A truncated id cannot even be constructed into the `RunId` that
        // `run_paths_exact` demands — the fuzzy path is unreachable internally.
        let truncated = &full[..10];
        let err = parse_run_id(truncated).unwrap_err();
        assert_eq!(err.code, "invalid_id");
    }

    /// `RunSelector::parse` classifies a full ULID as `Exact` (no scan) and a
    /// well-formed shorter fragment as `Prefix` — the only way a `Prefix` is ever
    /// produced, and only from a raw CLI argument.
    #[test]
    fn run_selector_classifies_exact_vs_prefix() {
        let full = taskfleet_core::new_run_id();
        assert!(matches!(
            RunSelector::parse(&full).unwrap(),
            RunSelector::Exact(_)
        ));
        assert!(matches!(
            RunSelector::parse(&full[..10]).unwrap(),
            RunSelector::Prefix(_)
        ));
        // A malformed fragment is a loud typo, not a silent no-match.
        assert_eq!(
            RunSelector::parse("not-a-ulid!").unwrap_err().code,
            "invalid_run_id"
        );
    }

    /// The CLI verb-entry chokepoint still resolves an unambiguous prefix to the
    /// full run (behaviour preserved for `run-cancel-accept-unambiguous-prefix`).
    #[test]
    fn cli_verb_entry_resolves_unambiguous_prefix() {
        let tmp = tempfile::TempDir::new().unwrap();
        let root = tmp.path();
        let full = taskfleet_core::new_run_id();
        make_run_dir(root, &parse_run_id(&full).unwrap());

        let paths = run_paths_from_cli_arg(root, &full[..10]).unwrap();
        assert_eq!(paths.run_id.as_str(), full);
    }

    /// The confused-deputy contrast, on the SAME truncated fragment and the SAME
    /// on-disk run: the CLI verb entry fuzzy-resolves it to the full run, but the
    /// internal typed boundary (`parse_run_id`) rejects it loudly — so a truncated
    /// `child_run_id` from event data can never reach `run_paths_exact` and
    /// silently resolve to that run.
    #[test]
    fn truncated_id_resolves_on_cli_path_but_is_rejected_on_internal_path() {
        let tmp = tempfile::TempDir::new().unwrap();
        let root = tmp.path();
        let full = taskfleet_core::new_run_id();
        make_run_dir(root, &parse_run_id(&full).unwrap());
        let truncated = &full[..10];

        // CLI verb entry: truncated fragment fuzzy-resolves to the full run.
        assert_eq!(
            run_paths_from_cli_arg(root, truncated)
                .unwrap()
                .run_id
                .as_str(),
            full
        );

        // Internal path: the same fragment cannot be typed as a `RunId`, so it
        // never reaches `run_paths_exact` — the fuzzy match is unreachable. This
        // is the whole point of the split.
        assert_eq!(parse_run_id(truncated).unwrap_err().code, "invalid_id");
    }
}
