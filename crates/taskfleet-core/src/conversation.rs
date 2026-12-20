//! Format-5 conversation state, not a launch or control surface. A native
//! session claim survives a parked attempt; a borrowed cwd grants no Git rights.

use std::os::unix::fs::MetadataExt as _;
use std::path::Path;

use jiff::Timestamp;
use serde::{Deserialize, Serialize};
use uuid::Uuid;

use crate::structured::{AttemptEpoch, AttemptSession};
use crate::{Error, Result};

pub(crate) mod admission;

#[cfg(all(test, target_os = "linux"))]
mod tests;

/// Internal conversation event. Not accepted by `event create`.
pub const EVENT: &str = "conversation.transition";

/// Identity of a directory Taskfleet may start an agent in but never owns.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct BorrowedWorkspace {
    cwd: String,
    dev: u64,
    ino: u64,
    // An inode can be reused after a parked directory is deleted. Birth time
    // is stable across ordinary edits; ctime is not.
    created: Timestamp,
}

impl BorrowedWorkspace {
    /// Capture the canonical directory and its filesystem identity.
    pub fn capture(cwd: &Path) -> Result<Self> {
        let canonical = cwd.canonicalize().map_err(|e| Error::io(cwd, e))?;
        let identity = canonical.metadata().map_err(|e| Error::io(&canonical, e))?;
        let recorded = Self {
            cwd: canonical
                .to_str()
                .filter(|s| identity.is_dir() && !s.chars().any(char::is_control))
                .ok_or_else(|| invalid(cwd, "workspace must be a UTF-8 directory"))?
                .into(),
            dev: identity.dev(),
            ino: identity.ino(),
            created: created(&canonical, &identity)?,
        };
        recorded.verify()?;
        Ok(recorded)
    }

    /// Canonical path recorded at creation, not the current caller's cwd.
    #[must_use]
    pub fn cwd(&self) -> &Path {
        Path::new(&self.cwd)
    }

    pub(crate) fn valid(&self) -> bool {
        self.cwd().is_absolute() && self.ino != 0 && label(&self.cwd, 4096)
    }

    /// Verify the actual opened directory before entering it by descriptor.
    pub fn verify_opened(&self, file: &std::fs::File) -> Result<()> {
        let path = self.cwd();
        let m = file.metadata().map_err(|e| Error::io(path, e))?;
        if !self.valid()
            || !m.is_dir()
            || m.dev() != self.dev
            || m.ino() != self.ino
            || created(path, &m)? != self.created
        {
            return Err(invalid(path, "borrowed workspace identity changed"));
        }
        Ok(())
    }

    /// Recheck the recorded name before admission.
    pub fn verify(&self) -> Result<()> {
        let path = self.cwd();
        let metadata = path.symlink_metadata().map_err(|e| Error::io(path, e))?;
        if !self.valid()
            || !metadata.is_dir()
            || metadata.dev() != self.dev
            || metadata.ino() != self.ino
            || created(path, &metadata)? != self.created
            || path.canonicalize().map_err(|e| Error::io(path, e))? != path
        {
            return Err(invalid(path, "borrowed workspace identity changed"));
        }
        Ok(())
    }
}

fn created(path: &Path, metadata: &std::fs::Metadata) -> Result<Timestamp> {
    let time = metadata.created().map_err(|e| Error::io(path, e))?;
    Timestamp::try_from(time)
        .map_err(|_| invalid(path, "workspace birth time cannot be represented"))
}

/// Recheck the persistent reservation before reading private native history.
pub fn verify_binding(paths: &crate::RunPaths, binding: &NativeBinding) -> Result<()> {
    admission::verify_binding(paths, binding)
}

/// Reserve an imported native identity before the first load is requested.
/// The reservation names the staged run and survives its publication; a
/// successful load must still append the normal `Bind` transition.
pub fn reserve_import(paths: &crate::RunPaths, binding: &NativeBinding) -> Result<()> {
    admission::reserve_import(paths, binding)
}

/// Exact native binding, independent of the current attempt and profile name.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct NativeBinding {
    /// Native harness identifier.
    pub harness: String,
    /// Adapter's canonical native store identity (never a profile alias).
    pub store: String,
    /// Verified session identity and exact resume handle.
    pub session: AttemptSession,
}

impl NativeBinding {
    pub(crate) fn valid(&self) -> bool {
        label(&self.harness, 64)
            && label(&self.store, 4096)
            && label(&self.session.session_id, 1024)
            && label(&self.session.resume_handle, 4096)
    }
}

/// The current fenced state. A revision is the seq of the event that set it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Conversation {
    /// Immutable borrowed directory.
    pub workspace: BorrowedWorkspace,
    /// Immutable once verified. Parking never clears it.
    pub binding: Option<NativeBinding>,
    /// The latest conversation transition (not the run's replay watermark).
    pub revision: u64,
    /// Conversation control state, independent of worker outcome.
    pub phase: Phase,
    /// Outcome of the last resolved instruction, not a run outcome.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_outcome: Option<TurnOutcome>,
}

/// Positive evidence about an instruction, separate from delivery and run status.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TurnOutcome {
    /// Final model exchange and all dependent work drained.
    Completed,
    /// Final error after retries drained.
    Failed,
    /// Native interruption observed and work drained.
    Interrupted,
    /// Native prompt definitively refused, without starting work.
    Rejected,
}

/// Authority for a new prompt, an active turn, or a parked resume.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "phase", rename_all = "snake_case", deny_unknown_fields)]
pub enum Phase {
    /// First attempt has not yet verified a session.
    Starting,
    /// An owner verified the exact session or confirmed settlement.
    Idle,
    /// A native turn is live. Its revision changes when dialog details change.
    Busy {
        /// Taskfleet instruction identifier.
        instruction: Uuid,
        /// Native turn identifier, once correlated by the owner.
        turn: Option<String>,
        /// Exact native request, if any. Its action revision is `revision`.
        dialog: Option<Dialog>,
    },
    /// Stop fenced the observed instruction and any dependent permissions.
    Stopping {
        /// Taskfleet instruction identifier.
        instruction: Uuid,
    },
    /// Explicit end fenced the run; containment has not yet been proved.
    Ending,
    /// Explicitly ended, with no worker report or Git outcome.
    Ended,
    /// Park claimed the idle revision; sends are fenced while the owner stops.
    Parking,
    /// Old invocation and descendants have been verified gone.
    Parked,
    /// Exactly one fresh generation has been admitted to resume this session.
    Resuming {
        /// Reserved fresh generation.
        generation: Uuid,
    },
}

/// Private decision correlation, without its answer, choice labels or action text.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Dialog {
    /// Exact native request ID.
    pub request: String,
    /// The deadline carried by the observation.
    pub expires_at: Timestamp,
}

/// Compared under the run lock, including for an idle message or a resume.
/// Epoch binds state root, full run/node, attempt and generation. Revision
/// selects the exact session/turn/dialog state observed in that generation.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Target {
    /// Exact epoch, not just a run or an attempt number.
    pub epoch: AttemptEpoch,
    /// Latest observed conversation revision.
    pub revision: u64,
}

/// State-only facts from the attempt owner or a lock-held control claim.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Transition {
    /// Observed destination.
    pub target: Target,
    /// Sanitized fact, never prompt, answer, tool input or credentials.
    pub change: Change,
}

/// Conversation state transitions. Positive native evidence is the producer's
/// responsibility; a protocol exit alone is not settlement or containment.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "change", rename_all = "snake_case", deny_unknown_fields)]
pub enum Change {
    /// Bind the initial attempt's verified session after reserving ownership.
    Bind {
        /// Canonical native binding.
        binding: NativeBinding,
    },
    /// Resumed owner verified the bound native session on its own pipes.
    Ready {
        /// The exact native store and session the new owner verified.
        binding: NativeBinding,
    },
    /// Claim the observed idle revision before sending any bytes.
    Begin {
        /// Taskfleet instruction ID.
        instruction: Uuid,
    },
    /// Correlate the in-flight instruction with a native turn.
    Turn {
        /// Native turn correlation ID.
        turn: String,
    },
    /// Open or revise a native decision on the current turn.
    Dialog {
        /// Private decision correlation.
        dialog: Dialog,
    },
    /// Claim closure of exactly the observed dialog before any native reply.
    CloseDialog {
        /// Exact native request correlation ID.
        request: String,
    },
    /// Close an expired decision without granting permission.
    ExpireDialog,
    /// Current instruction drained and settled, including dependent work.
    Settled,
    /// Record the correlated outcome along with the next idle revision.
    Finished {
        /// Outcome of the instruction that just drained.
        outcome: TurnOutcome,
    },
    /// Fence the observed busy instruction before aborting it.
    StopRequested,
    /// Fence the entire conversation before draining the verified owner.
    EndRequested,
    /// End only after verified containment.
    End,
    /// Fence sends against the observed idle revision before stopping the owner.
    ParkRequested,
    /// Finish parking after verified containment.
    Park,
    /// Reserve one fresh epoch against the observed parked revision.
    Resume {
        /// Fresh launch generation.
        generation: Uuid,
    },
}

pub(crate) fn label(value: &str, max: usize) -> bool {
    value.len() <= max && !value.trim().is_empty() && !value.chars().any(char::is_control)
}

pub(crate) fn invalid(path: &Path, reason: &str) -> Error {
    Error::CorruptEventLog {
        path: path.into(),
        reason: reason.into(),
    }
}
