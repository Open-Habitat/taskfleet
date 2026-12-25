//! One conservative observer for a run node's retained worker process.
//!
//! Destructive run operations use this instead of independently interpreting
//! PID liveness, recorded start identity, and told exit state.

use std::io;
use std::time::{Duration, Instant};

use taskfleet_core::Node;

use crate::error::CliError;
use crate::supervise::{pid_file, watchdog};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum WorkerState {
    Exited,
    NoPid,
    Gone,
    Live { pid: u32 },
    Unverifiable { pid: u32 },
}

impl WorkerState {
    pub(crate) fn wire(self) -> &'static str {
        match self {
            Self::Exited => "exited",
            Self::NoPid => "no-pid",
            Self::Gone => "gone",
            Self::Live { .. } => "live",
            Self::Unverifiable { .. } => "unverifiable",
        }
    }
}

/// Positive proof that the original process is live takes precedence over a
/// told exit. Otherwise a told exit is authoritative. Without one, an alive
/// PID whose actual start identity cannot be read is unverifiable, while an
/// actual identity mismatch proves that the recorded worker is gone.
pub(crate) fn classify_worker(node: &Node) -> WorkerState {
    classify_worker_with(node, pid_file::pid_alive, |pid| {
        watchdog::RecordedStart::of_agent(node).matches(pid)
    })
}

fn classify_worker_with(
    node: &Node,
    alive: impl Fn(u32) -> bool,
    same_process: impl Fn(u32) -> Option<bool>,
) -> WorkerState {
    let Some(pid_i) = node.agent_pid else {
        return if node.worker_exit.is_some() {
            WorkerState::Exited
        } else {
            WorkerState::NoPid
        };
    };
    if pid_i <= 0 {
        return if node.worker_exit.is_some() {
            WorkerState::Exited
        } else {
            WorkerState::NoPid
        };
    }
    let pid = pid_i as u32;
    if !alive(pid) {
        return if node.worker_exit.is_some() {
            WorkerState::Exited
        } else {
            WorkerState::Gone
        };
    }

    match same_process(pid) {
        Some(true) => return WorkerState::Live { pid },
        Some(false) => {
            return if node.worker_exit.is_some() {
                WorkerState::Exited
            } else {
                WorkerState::Gone
            };
        }
        None => {}
    }

    if node.worker_exit.is_some() {
        WorkerState::Exited
    } else {
        WorkerState::Unverifiable { pid }
    }
}

/// Stop only the recorded agent, not a pane, process group, or caller-owned
/// session. The shim stays alive to reap the agent and record its actual exit.
/// Cancel settles the node first, so an exit cannot trigger a retry. Never
/// wait under the run lock: the shim needs it to record the exit.
pub(crate) fn stop_worker(node: &Node) -> Result<(), CliError> {
    let (WorkerState::Live { pid } | WorkerState::Unverifiable { pid }) = classify_worker(node)
    else {
        return Ok(());
    };
    stop_identified_worker(pid, node.agent_pid_start_identity.as_deref().unwrap_or(""))
}

/// The creator can use its own materialization receipt, even if a wedged run
/// lock prevents reading the projection or recording a failed launch.
pub(crate) fn stop_identified_worker(pid: u32, identity: &str) -> Result<(), CliError> {
    let failure = |detail: &str| {
        CliError::system(
            "worker_stop_failed",
            format!("could not stop worker pid {pid}: {detail}"),
        )
    };
    let Some(pid_t) = pid_file::to_pid_t(pid) else {
        return Err(failure("invalid worker PID; refusing to signal"));
    };
    // Legacy wall-clock timestamps are approximate. They are useful for
    // reporting but not enough authority to send a destructive signal.
    if identity.is_empty() {
        return Err(failure(
            "no recorded kernel start identity; refusing to signal",
        ));
    }
    #[cfg(target_os = "linux")]
    let pidfd = {
        use std::os::fd::{FromRawFd, OwnedFd};
        // Open before checking identity so recycling between verification and
        // delivery cannot direct the signal to the replacement process.
        let fd = unsafe { libc::syscall(libc::SYS_pidfd_open, pid_t, 0) };
        if fd < 0 {
            let error = io::Error::last_os_error();
            if error.raw_os_error() == Some(libc::ESRCH) {
                return Ok(());
            }
            return Err(failure(&format!("pidfd_open: {error}")));
        }
        // SAFETY: a successful pidfd_open returns a new owned descriptor.
        unsafe { OwnedFd::from_raw_fd(fd as i32) }
    };
    for (signal, grace) in [(libc::SIGTERM, 5), (libc::SIGKILL, 2)] {
        match watchdog::pid_start_identity(pid) {
            Some(actual) if actual == identity => {}
            Some(_) => return Ok(()),
            None if !pid_file::pid_alive(pid) => return Ok(()),
            None => return Err(failure("the live worker's start identity is unreadable")),
        }
        if signal == libc::SIGKILL {
            tracing::warn!(
                pid,
                "worker did not exit after SIGTERM; sending SIGKILL to the recorded agent"
            );
        }
        #[cfg(target_os = "linux")]
        let rc = {
            use std::os::fd::AsRawFd;
            // SAFETY: pidfd pins a single process; null siginfo and flags=0
            // request ordinary signal delivery.
            unsafe {
                libc::syscall(
                    libc::SYS_pidfd_send_signal,
                    pidfd.as_raw_fd(),
                    signal,
                    std::ptr::null::<libc::siginfo_t>(),
                    0,
                )
            }
        };
        #[cfg(not(target_os = "linux"))]
        // SAFETY: positive single-process pid, checked against the exact start
        // identity immediately above. No pidfd equivalent on this platform.
        let rc = unsafe { libc::kill(pid_t, signal) };
        if rc != 0 {
            let error = io::Error::last_os_error();
            if error.raw_os_error() == Some(libc::ESRCH) {
                return Ok(());
            }
            return Err(failure(&format!("signal {signal}: {error}")));
        }
        let deadline = Instant::now() + Duration::from_secs(grace);
        while Instant::now() < deadline {
            if !pid_file::pid_alive(pid)
                || watchdog::pid_start_identity(pid).is_some_and(|actual| actual != identity)
            {
                return Ok(());
            }
            std::thread::sleep(Duration::from_millis(20));
        }
    }
    Err(failure("worker still present after SIGTERM and SIGKILL"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use jiff::Timestamp;
    use taskfleet_core::{Kind, NodeId, RunId, Status};

    fn node(exit: bool) -> Node {
        Node {
            schema_version: 1,
            node_id: NodeId::parse_str("n-0001").unwrap(),
            run_id: RunId::parse_str("01arz3ndektsv4rrffq69g5fav").unwrap(),
            parent_node_id: None,
            kind: Kind::Spinoff,
            status: Status::Running,
            task: None,
            worktree_path: Some("/tmp/wt".into()),
            branch: Some("wt/x".into()),
            base_sha: None,
            tmux_window: None,
            tmux_identity: None,
            evidence: None,
            caller_pi_session: None,
            caller_pi_lifecycle: None,
            retained_display: None,
            retention_unavailable: None,
            agent_pid: Some(42),
            agent_pid_start_time: Some(jiff::Timestamp::new(100, 0).unwrap()),
            agent_pid_start_identity: None,
            supervisor_pid: None,
            children: vec![],
            started_at: None,
            updated_at: Timestamp::now(),
            last_report: None,
            last_processed_report_seq_by_child: serde_json::Map::new(),
            retry_attempts: 0,
            structured_attempt: None,
            worker_exit: exit.then(|| taskfleet_core::WorkerExit {
                code: Some(0),
                signal: None,
                at: Timestamp::now(),
            }),
            pending_merge: None,
            first_death_at: None,
            awaiting_input: None,
            open_ask: None,
            last_ask: None,
            claude_session_id: None,
            claude_inbox: None,
            claude_transcript: None,
            context: None,
            pi_trust: None,
            resident: None,
        }
    }

    #[test]
    fn unavailable_actual_identity_is_not_a_verified_mismatch() {
        assert_eq!(
            classify_worker_with(&node(false), |_| true, |_| None),
            WorkerState::Unverifiable { pid: 42 }
        );
    }

    #[test]
    fn verified_mismatch_is_gone_without_told_exit() {
        assert_eq!(
            classify_worker_with(&node(false), |_| true, |_| Some(false)),
            WorkerState::Gone
        );
    }

    #[test]
    fn positive_live_proof_overrides_told_exit() {
        assert!(matches!(
            classify_worker_with(&node(true), |_| true, |_| Some(true)),
            WorkerState::Live { pid: 42, .. }
        ));
    }
}
