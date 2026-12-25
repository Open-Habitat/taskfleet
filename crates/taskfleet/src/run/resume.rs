//! Resume a resident worker for its next round (ADR 0003).
//!
//! `run message` lands here when the resident's current attempt has a told
//! exit (a round report followed by the exit, or the clean-exit attention
//! case). Under the resident operation lock it:
//!
//! 1. recreates the worktree at its recorded path from the source branch when
//!    idle expiry left the resident dormant (Claude resumes only in the same
//!    directory, and the Pi transcript names it too);
//! 2. checks the model before rebasing, so a refusal leaves the last round
//!    landable. A conflicted rebase is left in progress and named as the round's
//!    first task; a dirty checkout or a checkout off its branch skips the rebase;
//! 3. generates the next launcher with the recorded native session (Pi
//!    `--session`, Claude `--resume`), journals the intent, and starts the
//!    worker in its recorded pane or a new window of its tmux session;
//! 4. appends `node.resumed` under the run lock after re-checking that the
//!    node is still exactly the exited attempt it read, which closes the open
//!    round with the message id.
//!
//! The message text never enters the event log: it is the new attempt's first
//! input. The audit is the same metadata pair `run message` always writes.

use std::path::{Path, PathBuf};
use std::time::Duration;

use jiff::Timestamp;
use serde::{Deserialize, Serialize};
use serde_json::json;
use taskfleet_core::schema::ModelRefusalLaunch;
use taskfleet_core::{
    append_and_apply_unlocked, read_node_opt, Manifest, Node, NodeId, RunLock, RunPaths,
};

use super::message_journal as journal;

use crate::error::CliError;
use crate::run::resident::{self, ResidentLock};
use crate::run::spawn::{self, LaunchOptions, ResumeSession};
use crate::run::{from_core, reattach};

/// What the pre-resume rebase did, reported to the caller and the worker.
#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, Eq)]
#[serde(tag = "state", rename_all = "kebab-case")]
pub enum RebaseOutcome {
    /// The branch already contains the source tip.
    UpToDate { source_oid: String },
    /// The branch was rebased onto the source tip.
    Rebased { source_oid: String },
    /// The rebase stopped on conflicts; it is left in progress for the worker.
    Conflicts { files: Vec<String> },
    /// The rebase was not attempted.
    Skipped { reason: String },
}

impl RebaseOutcome {
    fn preamble(&self, source: &str) -> String {
        match self {
            Self::UpToDate { .. } => format!("Your branch already contains `{source}`; no rebase was needed."),
            Self::Rebased { source_oid } => format!(
                "Taskfleet rebased your branch onto `{source}` ({}) before this round: decisions and \
                 other work landed meanwhile are now in your tree.",
                &source_oid[..source_oid.len().min(12)]
            ),
            Self::Conflicts { files } => format!(
                "Taskfleet's rebase of your branch onto `{source}` stopped on conflicts and is still \
                 in progress. Resolve it first, before anything else: fix {}, `git add` them, and run \
                 `git rebase --continue` (or `git rebase --abort` and explain why in your round \
                 summary).",
                if files.is_empty() {
                    "the conflicted files (`git status`)".to_string()
                } else {
                    files
                        .iter()
                        .map(|f| format!("`{f}`"))
                        .collect::<Vec<_>>()
                        .join(", ")
                }
            ),
            Self::Skipped { reason } => format!(
                "Taskfleet did not rebase your branch onto `{source}` ({reason}). Commit or resolve \
                 that first, then `git rebase {source}` yourself so you work on the current tip."
            ),
        }
    }
}

/// The result of a resume, folded into the `run message` receipt.
#[derive(Serialize, Deserialize, Debug, Clone)]
pub struct Resumed {
    pub attempt: u32,
    pub round: u32,
    pub rebase: RebaseOutcome,
    pub worktree_recreated: bool,
    pub agent_pid: i64,
    pub started_at: Timestamp,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub round_model: Option<String>,
}

#[derive(Clone, Copy)]
pub(crate) struct RoundModel<'a> {
    pub(crate) pair: &'a str,
    pub(crate) provider: &'a str,
}

impl<'a> RoundModel<'a> {
    pub(super) fn parse(raw: &'a str) -> Result<Self, CliError> {
        let (pair, provider, _) =
            super::create::parse_model_pair(raw, "--round-model", "invalid_round_model")?;
        Ok(Self { pair, provider })
    }
}

fn git_err(code: &'static str) -> impl Fn(String) -> CliError {
    move |detail| CliError::system(code, detail)
}

/// Recreate a dormant resident's worktree at the recorded path.
fn recreate_worktree(
    repo: &Path,
    worktree: &Path,
    branch: &str,
    source: &str,
) -> Result<(), CliError> {
    let wt = worktree.to_str().ok_or_else(|| {
        CliError::system(
            "worktree_path_invalid",
            "recorded worktree path is not UTF-8",
        )
    })?;
    // The caller found the checkout missing, so a registration still claiming
    // the recorded path is this resident's own stale entry: unregister exactly
    // that one. A repository-wide `git worktree prune` would also unregister
    // any foreign worktree whose checkout this process cannot see.
    if !worktree.exists() {
        let _ = resident::git(repo, &["worktree", "remove", wt]);
    }
    let branch_exists = resident::git(
        repo,
        &[
            "show-ref",
            "--verify",
            "--quiet",
            &format!("refs/heads/{branch}"),
        ],
    )
    .is_ok();
    if branch_exists {
        resident::git(repo, &["worktree", "add", "--", wt, branch])
    } else {
        resident::git(repo, &["worktree", "add", "-b", branch, "--", wt, source])
    }
    .map(|_| ())
    .map_err(git_err("worktree_recreate_failed"))
}

/// A refused check owns only the checkout it just recreated. A callback
/// should be read-only, but preserve dirty files or a different HEAD even if
/// it wasn't. Non-force remove is the last check against a concurrent edit.
fn remove_unlaunched_checkout(repo: &Path, worktree: &Path, branch: &str) -> Result<(), String> {
    if resident::git(worktree, &["symbolic-ref", "--quiet", "HEAD"])?
        != format!("refs/heads/{branch}")
    {
        return Err("recreated checkout is no longer on the resident branch".into());
    }
    let status = resident::git(
        worktree,
        &[
            "status",
            "--porcelain",
            "--untracked-files=all",
            "--ignored",
            "--ignore-submodules=none",
        ],
    )?;
    if !status.is_empty() {
        return Err("recreated checkout is no longer clean".into());
    }
    let path = worktree
        .to_str()
        .ok_or("recorded worktree path is not UTF-8")?;
    resident::git(repo, &["worktree", "remove", "--", path]).map(|_| ())
}

/// Rebase the worker branch onto the source tip, leaving conflicts in place.
pub(super) fn rebase_onto_source(
    worktree: &Path,
    branch: &str,
    source: &str,
) -> Result<RebaseOutcome, CliError> {
    if resident::rebase_in_progress(worktree) {
        return Ok(RebaseOutcome::Conflicts {
            files: conflicted_files(worktree),
        });
    }
    if resident::git(worktree, &["symbolic-ref", "--short", "-q", "HEAD"]).as_deref() != Ok(branch)
    {
        return Ok(RebaseOutcome::Skipped {
            reason: "the worktree is not checked out on its branch".into(),
        });
    }
    let dirty = resident::git(worktree, &["status", "--porcelain", "--untracked-files=no"])
        .map_err(git_err("git_status_failed"))?;
    if !dirty.is_empty() {
        return Ok(RebaseOutcome::Skipped {
            reason: "uncommitted changes in the worktree".into(),
        });
    }
    let source_oid = resident::git(
        worktree,
        &["rev-parse", "--verify", &format!("{source}^{{commit}}")],
    )
    .map_err(git_err("base_ref_not_found"))?;
    if resident::git(
        worktree,
        &["merge-base", "--is-ancestor", &source_oid, "HEAD"],
    )
    .is_ok()
    {
        return Ok(RebaseOutcome::UpToDate { source_oid });
    }
    match resident::git(worktree, &["rebase", &source_oid]) {
        Ok(_) => Ok(RebaseOutcome::Rebased { source_oid }),
        Err(detail) if resident::rebase_in_progress(worktree) => {
            tracing::info!(target: "taskfleet::resume", %detail, "pre-resume rebase stopped on conflicts");
            Ok(RebaseOutcome::Conflicts {
                files: conflicted_files(worktree),
            })
        }
        Err(detail) => Err(CliError::system("rebase_failed", detail)),
    }
}

fn conflicted_files(worktree: &Path) -> Vec<String> {
    resident::git(worktree, &["diff", "--name-only", "--diff-filter=U"])
        .map_or_default(|out| out.lines().map(str::to_string).take(50).collect())
}

fn message_input(run_id: &str, round: u32, rebase: &str, interrupted: bool, text: &str) -> String {
    let interrupted = if interrupted {
        "The parent agent interrupted your previous round (`taskfleet run interrupt`) before you \
         reported it, stopping your process mid-turn. Anything you had not committed is still in \
         the worktree (`git status`); the message below says how to continue.\n\n"
    } else {
        ""
    };
    format!(
        "# Taskfleet round {round}: message relayed by the parent agent\n\n\
         {interrupted}{rebase}\n\n\
         End this round as before: commit the result, run \
         `taskfleet node round-report {run_id} --summary-file <file>`, and stop.\n\n\
         ---\n\n{text}\n"
    )
}

/// The recorded native session of the exited attempt.
fn recorded_session(
    harness: &str,
    state_root: &Path,
    node: &Node,
) -> Result<ResumeSession, CliError> {
    match harness {
        "pi" => {
            let evidence = node.evidence.as_ref().ok_or_else(|| {
                CliError::user(
                    "resume_session_unknown",
                    "this Pi worker has no recorded native session to resume",
                )
            })?;
            let path = state_root.join(&evidence.live_session_path);
            if !path.is_file() {
                return Err(CliError::user(
                    "resume_session_unknown",
                    format!("recorded Pi transcript {} is missing", path.display()),
                ));
            }
            Ok(ResumeSession::Pi {
                session_id: evidence.session_id.clone(),
                path,
            })
        }
        "claude" => node
            .claude_session_id
            .clone()
            .map(|session_id| ResumeSession::Claude { session_id })
            .ok_or_else(|| {
                CliError::user(
                    "resume_session_unknown",
                    "this Claude worker has no recorded session id (created before resident support)",
                )
            }),
        other => Err(CliError::user(
            "message_unsupported",
            format!("harness {other:?} cannot resume a resident round"),
        )),
    }
}

pub(crate) type ResumeReceipt = (String, u64, Resumed);

/// Display the latest launched round's override, not a pending launch intent.
/// `run show` calls this under the same shared lock as its projection reads.
pub(super) fn latest_round_model(
    paths: &RunPaths,
    node: &Node,
) -> taskfleet_core::Result<Option<String>> {
    Ok(taskfleet_core::read_all_events(&paths.events())?
        .into_iter()
        .rev()
        .find(|ev| {
            ev.kind == "node.resumed"
                && ev.node_id.as_ref() == Some(&node.node_id)
                && ev.data["attempt"].as_u64() == Some(u64::from(node.retry_attempts))
        })
        .and_then(|ev| ev.data["round_model"].as_str().map(str::to_owned)))
}

/// Resume the exited resident worker of `node_id` with `text` as its first
/// input. Returns the message id and what happened.
pub(super) fn resume(
    root: &Path,
    paths: &RunPaths,
    node_id: &NodeId,
    text: &str,
    wait_exit: Duration,
    key: Option<&str>,
    choice: Option<RoundModel<'_>>,
) -> Result<ResumeReceipt, CliError> {
    let claude_live_key = key.map(|key| format!("claude-message:{key}"));
    let key = key
        .map(|key| {
            if key.trim().is_empty() || key.len() > 256 || key.chars().any(char::is_control) {
                return Err(CliError::user(
                    "invalid_idempotency_key",
                    "--idempotency-key must be nonblank, at most 256 bytes, and contain no control characters",
                ));
            }
            // Live adapter messages use UUIDs as audit keys. Keep caller keys
            // in a separate namespace in the same journal.
            Ok(format!("resident-message:{key}"))
        })
        .transpose()?;
    let replay = |events: &[taskfleet_core::Event]| {
        key.as_deref().map_or(Ok(None), |key| {
            journal::replay(paths, events, node_id, key, choice, text)
        })
    };
    let prior = || {
        if key.is_some() {
            replay(&journal::read(paths)?)
        } else {
            Ok(None)
        }
    };
    // Check again under the resident lock: a concurrent caller can accept
    // this key between the fast replay check and acquiring the lock.
    if let Some(receipt) = prior()? {
        return Ok(receipt);
    }
    let exit = resident::await_worker_exit(paths, node_id, wait_exit);
    if let Err(error) = exit {
        return prior()?.ok_or(error);
    }
    // A resume starts a worker attempt like `run create` does, so it is a
    // participating admission: held shared from here until the attempt is
    // recorded, it keeps a resume out of a fleet activation's window. That is
    // what lets `run upgrade-lock` pass a resident waiting between rounds
    // (`run/upgrade_survey.rs`). Lock order: admission before the resident
    // and run locks; taken after the exit wait so a slow worker exit does not
    // hold an upgrade off.
    let _admission = crate::run::admission::admit(root)?;
    let _lock = ResidentLock::acquire(paths, Duration::from_secs(30))?;
    let events = journal::read(paths)?;
    if let Some(live_key) = claude_live_key.as_deref() {
        if let Some(intent) = events.iter().find(|ev| {
            ev.kind == "worker.message.attempted"
                && ev.node_id.as_ref() == Some(node_id)
                && ev.idempotency_key.as_deref() == Some(live_key)
                && ev.data["adapter"] == "claude-inbox-v1"
        }) {
            return Err(CliError::user(
                "message_already_live",
                "this key already started a live Claude message; it is not resumed as a new round and no message was sent on this call",
            )
            .with_details(json!({
                "message_id": intent.data["message_id"],
                "attempt_seq": intent.seq,
            })));
        }
    }
    if let Some(receipt) = replay(&events)? {
        return Ok(receipt);
    }
    let (manifest, node) = resident::await_worker_exit(paths, node_id, Duration::ZERO)?;
    crate::run::require_writer_fence(&manifest)?;
    let use_recorded_selection = journal::use_recorded_selection(&events, node_id)?;
    drop(events);
    let reported = node
        .resident
        .as_deref()
        .and_then(taskfleet_core::ResidentState::open_round)
        .is_some_and(|r| r.attempt == node.retry_attempts);
    if !reported
        && node
            .worker_exit
            .is_some_and(taskfleet_core::WorkerExit::is_failure)
    {
        // A failing exit without a round report is the typed `failed` outcome
        // (ADR 0001); the supervisor settles it and the branch is preserved.
        return Err(CliError::user(
            "worker_failed",
            format!(
                "the worker of run {} exited with a failure before reporting its round; it is                  settled as failed with its work preserved (see `taskfleet run show {}`)",
                paths.run_id, paths.run_id
            ),
        )
        .with_invalid_value(paths.run_id.to_string()));
    }
    let state_root = root;
    let mut selection = recorded_selection(&manifest);
    let harness = selection.selected.harness.clone();
    if let Some(choice) = choice {
        super::model_resolver::pin_pi_model(&mut selection, choice.provider, choice.pair);
    }
    let session = recorded_session(&harness, state_root, &node)?;

    let repo = PathBuf::from(manifest.source_repo.clone().ok_or_else(|| {
        CliError::user(
            "no_source_repo",
            "resident run has no recorded source repository",
        )
    })?);
    let source = manifest.source_branch.clone().ok_or_else(|| {
        CliError::user(
            "no_source_branch",
            "resident run has no recorded source branch",
        )
    })?;
    let branch = node
        .branch
        .clone()
        .filter(|b| !b.is_empty())
        .ok_or_else(|| CliError::user("no_branch", format!("node {node_id} has no branch")))?;
    let worktree = PathBuf::from(node.worktree_path.clone().ok_or_else(|| {
        CliError::user(
            "no_worktree",
            format!("node {node_id} has no worktree path"),
        )
    })?);
    let tmux_session = manifest
        .managed_tmux_session
        .clone()
        .or_else(|| node.tmux_identity.as_ref().map(|i| i.session.clone()))
        .ok_or_else(|| {
            CliError::user(
                "tmux_session_unknown",
                "resident run has no recorded tmux session to resume into",
            )
        })?;

    let round = node
        .resident
        .as_deref()
        .map_or(0, |s| s.rounds_reported)
        .saturating_add(1);
    let resolver = super::model_resolver::for_existing(paths, &manifest)?;
    // The transcript can keep the temporary model even after a later round
    // starts on the usual model: Pi may not have replied in that round.
    if (choice.is_some() || use_recorded_selection) && resolver.is_none() {
        return Err(CliError::user(
            "round_model_resolver_required",
            "a one-round model choice requires a pre-launch model resolver (TASKFLEET_MODEL_RESOLVER); no message sent",
        ));
    }
    let worktree_recreated = !worktree.exists();
    if worktree_recreated {
        recreate_worktree(&repo, &worktree, &branch, &source)?;
    }
    let (resolved_model, route) = if let Some(resolver) = &resolver {
        let check = if let Some(choice) = choice {
            super::model_resolver::resolve_exact_pi(
                resolver,
                &mut selection,
                &worktree,
                choice.provider,
                choice.pair,
            )
        } else if use_recorded_selection {
            super::model_resolver::resolve_recorded_pi(resolver, &mut selection, &worktree)
        } else {
            super::model_resolver::resolve(resolver, &mut selection, &worktree, Some(&session))
        };
        match check {
            Ok(approved) => (Some(approved.model), Some(approved.route)),
            Err(refusal) => {
                if worktree_recreated {
                    // No round began: return a dormant resident to its previous
                    // checkout state. Keep the branch and never force-remove
                    // work the resolver or another process may have written.
                    if let Err(error) = remove_unlaunched_checkout(&repo, &worktree, &branch) {
                        tracing::warn!(target: "taskfleet::resume", %error, "preserved recreated worktree after model refusal");
                    }
                }
                refusal.record(paths, Some(node_id), ModelRefusalLaunch::Resume { round })?;
                return Err(refusal.into_error(paths.run_id.as_str()));
            }
        }
    } else {
        (None, None)
    };
    // Refusals leave the last reported round landable, even if rebasing
    // onto the current source would conflict.
    let rebase = rebase_onto_source(&worktree, &branch, &source)?;
    let base_sha = match &rebase {
        RebaseOutcome::UpToDate { source_oid } | RebaseOutcome::Rebased { source_oid } => {
            Some(source_oid.clone())
        }
        _ => None,
    };

    let interrupted = node
        .resident
        .as_deref()
        .and_then(taskfleet_core::ResidentState::open_round)
        .is_some_and(|r| r.interrupted);
    let input = message_input(
        paths.run_id.as_str(),
        round,
        &rebase.preamble(&source),
        interrupted,
        text,
    );
    let attempt = node.retry_attempts.saturating_add(1);
    let marker = (harness == "pi")
        .then(|| resident::round_marker_path(state_root, paths.run_id.as_str(), attempt));
    if let Some(marker) = &marker {
        let _ = std::fs::remove_file(marker);
    }
    let launcher = spawn::write_agent_launcher_with(
        &paths.root,
        state_root,
        &selection,
        paths.run_id.as_str(),
        node_id.as_str(),
        attempt,
        &LaunchOptions {
            resume: Some(session),
            round_marker: marker,
            trust_source: Some(repo.clone()),
            pi_trust_default: manifest.pi_trust_default,
            pi_trust_agent_dir: manifest.pi_trust_agent_dir.clone(),
            model_resolver: resolver,
            route,
            ..Default::default()
        },
    )?;

    let message_id = uuid::Uuid::new_v4().to_string();
    let body_tag = key
        .as_ref()
        .map(|key| journal::body_tag(paths, key, text, true))
        .transpose()?;
    let attempt_seq = {
        let guard = RunLock::acquire_existing(&paths.lock()).map_err(from_core)?;
        taskfleet_core::replay_unapplied_unlocked(&guard.witness(), paths).map_err(from_core)?;
        if !read_node_opt(paths, node_id)
            .map_err(from_core)?
            .is_some_and(|n| !n.status.is_terminal() && n.retry_attempts == node.retry_attempts)
        {
            return Err(CliError::user(
                "worker_not_active",
                format!("node {node_id} changed while preparing the resident round"),
            ));
        }
        append_and_apply_unlocked(
            &guard.witness(),
            paths,
            "worker.message.attempted",
            Some(node_id),
            Some(key.as_deref().unwrap_or(&message_id)),
            json!({
                "message_id": message_id,
                "sender": std::env::var("USER").unwrap_or_else(|_| "unknown".into()),
                "sender_uid": unsafe { libc::geteuid() },
                "adapter": if key.is_some() || choice.is_some() { "resident-resume-v2" } else { "resident-resume-v1" },
                "bytes": text.len(),
                "attempt": attempt,
                "round_model": choice.map(|m| m.pair),
                "body_tag": body_tag,
            }),
        )
        .map_err(from_core)?
    };
    let record_result = |delivery: &str| {
        if let Ok(guard) = RunLock::acquire_existing(&paths.lock()) {
            let _ = append_and_apply_unlocked(
                &guard.witness(),
                paths,
                "worker.message.result",
                Some(node_id),
                Some(&message_id),
                json!({"message_id": message_id, "attempt_seq": attempt_seq,
                    "delivery": delivery, "read_or_acted": "unconfirmed"}),
            );
        }
    };

    let window_name = node
        .tmux_window
        .clone()
        .filter(|n| !n.is_empty())
        .unwrap_or_else(|| branch.clone());
    let outcome = spawn::materialize_resume(&spawn::ResumeRequest {
        launcher: &launcher,
        worktree: &worktree,
        message: &input,
        recorded: node.tmux_identity.as_deref(),
        window_name: &window_name,
        session: &tmux_session,
        cwd: &repo,
        agent_startup_timeout: 90,
        require_server_identity: manifest.tmux_retention.is_some(),
        direct_launch: manifest.direct_launch.is_some(),
    });
    let outcome = match outcome {
        Ok(outcome) => outcome,
        Err(error) => {
            record_result("failed");
            return Err(error.with_details(json!({
                "message_id": message_id, "delivery": "failed", "attempt_seq": attempt_seq,
            })));
        }
    };

    let resumed = Resumed {
        attempt,
        round,
        rebase,
        worktree_recreated,
        agent_pid: outcome.agent_pid_hint,
        started_at: Timestamp::now(),
        round_model: choice.map(|m| m.pair.to_owned()),
    };
    let mut data = json!({
        "attempt": attempt,
        "round": round,
        "started_at": resumed.started_at,
        "round_model": resumed.round_model,
        "message_id": message_id,
        "base_sha": base_sha,
        "worktree_recreated": worktree_recreated,
        "rebase": resumed.rebase,
        "tmux_window": outcome.tmux_window,
        "tmux_socket": outcome.tmux_socket,
        "tmux_session": outcome.tmux_session,
        "tmux_window_id": outcome.tmux_window_id,
        "tmux_pane_id": outcome.tmux_pane_id,
        "tmux_server_pid": outcome.tmux_server_pid,
        "tmux_server_pid_start_secs": outcome.tmux_server_pid_start_secs,
        "tmux_server_pid_start_identity": outcome.tmux_server_pid_start_identity,
        "tmux_server_marker": outcome.tmux_server_marker,
        "pi_session_id": outcome.pi_session_id,
        "pi_session_path": outcome.pi_session_path,
        // The transcript header is written once, at the session's creation, and
        // a resumed round reopens it unchanged: its recorded cwd stays the one
        // evidence capture verifies against.
        "pi_session_cwd": node
            .evidence
            .as_ref()
            .map(|e| e.original_cwd.clone())
            .or(outcome.pi_session_cwd.clone()),
        "claude_session_id": launcher.claude_session_id(),
        "pi_trust": launcher.pi_trust(),
        "agent_pid": outcome.agent_pid_hint,
        "agent_pid_start_time": Timestamp::new(
            i64::try_from(outcome.agent_start_time).unwrap_or(i64::MAX),
             0,
        )
        .ok(),
        "agent_pid_start_identity": outcome.agent_start_identity,
    });
    if choice.is_none() {
        super::model_resolver::add_selection(&mut data, resolved_model.as_deref(), &selection);
    }
    let appended = (|| -> Result<(), CliError> {
        let guard = RunLock::acquire_existing(&paths.lock()).map_err(from_core)?;
        taskfleet_core::replay_unapplied_unlocked(&guard.witness(), paths).map_err(from_core)?;
        // The resident lock excludes other resumes; re-check that nothing else
        // (a cancel or a merge) settled the node while the worker started.
        let current = read_node_opt(paths, node_id).map_err(from_core)?;
        if !current.is_some_and(|n| !n.status.is_terminal() && n.retry_attempts + 1 == attempt) {
            return Err(CliError::user(
                "worker_not_active",
                format!("node {node_id} changed while the resumed worker was starting"),
            ));
        }
        append_and_apply_unlocked(
            &guard.witness(),
            paths,
            "node.resumed",
            Some(node_id),
            None,
            data,
        )
        .map(|_| ())
        .map_err(from_core)
    })();
    if let Err(error) = appended {
        // An unrecorded worker must not keep running: stop exactly the
        // handshaken process (identity re-verified) and report the failure.
        if spawn::verify_agent_pid(
            outcome.agent_pid_hint,
            outcome.agent_start_time,
            &outcome.agent_start_identity,
        )
        .is_ok()
        {
            unsafe { libc::kill(outcome.agent_pid_hint as libc::pid_t, libc::SIGTERM) };
        }
        record_result("failed");
        return Err(error);
    }
    record_result("resumed");
    if harness == "pi" {
        let _ = std::fs::remove_file(resident::round_marker_path(
            state_root,
            paths.run_id.as_str(),
            node.retry_attempts,
        ));
    }
    ensure_supervisor(paths);
    Ok((message_id, attempt_seq, resumed))
}

/// The recorded launch selection, or the historical built-in for old runs.
pub(crate) fn recorded_selection(manifest: &Manifest) -> taskfleet_core::AgentSelection {
    manifest.agent_selection.clone().unwrap_or_else(|| {
        spawn::builtin_agent_selection(
            manifest
                .harness
                .as_deref()
                .unwrap_or(crate::harness::DEFAULT_HARNESS),
            true,
        )
    })
}

/// A resumed worker needs a live supervisor to adjudicate its exit. A host
/// restart can have ended the supervisor of a waiting resident; restart it.
fn ensure_supervisor(paths: &RunPaths) {
    if crate::run::dto::SupervisorView::probe(paths).alive {
        return;
    }
    if let Err(error) = reattach::spawn_supervisor(paths, paths.run_id.as_str(), false, None) {
        if error.code != "supervisor_already_running" {
            tracing::warn!(
                target: "taskfleet::resume",
                error = %error.message,
                "resumed resident worker has no supervisor; run `taskfleet run reattach`"
            );
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::process::{Command, Stdio};
    use tempfile::TempDir;

    fn git(cwd: &Path, args: &[&str]) {
        let ok = Command::new("git")
            .current_dir(cwd)
            .args(args)
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .unwrap()
            .success();
        assert!(ok, "git {args:?} failed in {cwd:?}");
    }

    /// Recreating a dormant resident's missing checkout unregisters only its
    /// own stale entry; a foreign worktree whose checkout is invisible to this
    /// process stays registered.
    #[test]
    fn recreate_spares_foreign_registration_with_invisible_checkout() {
        let tmp = TempDir::new().unwrap();
        let repo = tmp.path().join("repo");
        std::fs::create_dir_all(&repo).unwrap();
        git(&repo, &["init", "-q", "-b", "main"]);
        git(
            &repo,
            &[
                "-c",
                "user.name=t",
                "-c",
                "user.email=t@example.com",
                "commit",
                "--allow-empty",
                "-qm",
                "init",
            ],
        );
        let wt = tmp.path().join("resident");
        let foreign = tmp.path().join("foreign-gate");
        git(
            &repo,
            &[
                "worktree",
                "add",
                "-q",
                "-b",
                "wt/res",
                wt.to_str().unwrap(),
            ],
        );
        git(
            &repo,
            &[
                "worktree",
                "add",
                "-q",
                "--detach",
                foreign.to_str().unwrap(),
            ],
        );
        std::fs::remove_dir_all(&wt).unwrap();
        std::fs::rename(&foreign, tmp.path().join("hidden")).unwrap();

        recreate_worktree(&repo, &wt, "wt/res", "main").unwrap();

        assert!(wt.join(".git").exists(), "resident checkout recreated");
        assert!(repo.join(".git/worktrees/foreign-gate").is_dir());
    }
}
