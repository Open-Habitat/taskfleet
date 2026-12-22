//! Durable identity and transitions for a structured worker attempt.
//!
//! These records are facts, not process probes. In particular a told child
//! exit does not prove that the manager invocation and its tools are gone.

pub mod delivery;

use serde::{Deserialize, Serialize};

use crate::{NodeId, RunId};

/// The recorded transport is immutable. Only an absent field means legacy
/// terminal; unknown values (including null) must not acquire terminal authority.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum WorkerTransport {
    /// Original terminal worker, including Workmux and direct tmux launches.
    #[default]
    Terminal,
    /// Dedicated structured attempt owner, not a terminal worker.
    Structured,
}

impl WorkerTransport {
    /// Omit the default to preserve the historical terminal projection shape.
    #[allow(clippy::trivially_copy_pass_by_ref)] // Serde passes a reference.
    pub fn is_terminal(&self) -> bool {
        *self == Self::Terminal
    }
}

/// Distinguishes admitted Pi workers from protocol fixtures on the same dialect.
pub const PI_WORKER_TRUST: &str = "native-profile-no-project-code-v1";
/// Trust contract for the manual-only native Pi conversation owner.
pub const PI_CONVERSATION_TRUST: &str = "pi-rpc-manual-conversation-v1";
/// Manual Pi route with an ordered set of pinned extension files.
pub const PI_CONVERSATION_EXTENSIONS_TRUST: &str = "pi-rpc-manual-conversation-extensions-v1";
/// Tuple-bound candidates use the ordered extension encoding, including an
/// empty list. Older writers preserve this existing string field and refuse
/// the unrecognized route rather than dropping a safety-bearing field.
pub const PI_CONVERSATION_EXPECTED_TRUST: &str = "pi-rpc-manual-conversation-expected-v1";
/// Manual Pi requires the browser's reviewed checkout and the v2 dispatch fence.
pub const PI_CONVERSATION_CHECKOUT_TRUST: &str = "pi-rpc-manual-conversation-checkout-v2";

/// Namespace of a single writer, including the state root (not just the run).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AttemptEpoch {
    /// SHA-256 of the canonical Taskfleet state-home path.
    pub state_home_digest: String,
    /// Full run ID, never its display fragment.
    pub run_id: RunId,
    /// Full node ID within that run.
    pub node_id: NodeId,
    /// Absolute, non-wrapping attempt number, initially zero.
    pub attempt: u32,
    /// Fresh random UUID for this launch.
    pub generation: uuid::Uuid,
}

/// Qualified candidate pinned independently of mutable profile configuration.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AttemptCandidate {
    /// Candidate's index in the recorded profile.
    pub candidate_index: u8,
    /// Adapter's harness identifier.
    pub harness: String,
    /// Absolute resolved executable, not an argv search term.
    pub executable: String,
    /// Exact qualified version.
    pub version: String,
    /// SHA-256 of the executable bytes.
    pub executable_digest: String,
    /// Qualified adapter revision.
    pub adapter_revision: String,
    /// Concrete selected model.
    pub model: String,
    /// Metadata-only identifiers of the effective settings sources.
    pub settings_sources: Vec<String>,
    /// Identifier of the qualified trust policy (not its private settings).
    pub trust_policy: String,
    /// Capabilities qualified for this tuple.
    pub capabilities: Vec<String>,
}

/// Kernel birth identity, relative to the claim's boot ID.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ProcessBirth {
    /// Process ID (not authority on its own).
    pub pid: u32,
    /// Kernel start tick as returned by the process identity check.
    pub start_ticks: u64,
}

/// Exact service invocation that claimed the generation.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AttemptClaim {
    /// Manager-provided invocation ID (128 bits).
    pub invocation_id: uuid::Uuid,
    /// Kernel boot ID.
    pub boot_id: uuid::Uuid,
    /// Verified user-manager UID.
    pub uid: u32,
    /// Owner birth (not the managed child).
    pub owner: ProcessBirth,
}

/// Verified native session binding; a resume handle is not a transcript path.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AttemptSession {
    /// Stable identity used for the cross-node session lock.
    pub session_id: String,
    /// Native resume handle; never guessed from display history.
    pub resume_handle: String,
}

/// Lifecycle evidence of the current attempt, folded from the event log.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct StructuredAttempt {
    /// Current writer epoch.
    pub epoch: AttemptEpoch,
    /// Candidate selected for this attempt.
    pub candidate: AttemptCandidate,
    /// Exact unit requested after launch intent was committed. Not a claim.
    pub unit: Option<String>,
    /// Claimed service invocation and owner birth.
    pub claim: Option<AttemptClaim>,
    /// Registered child birth, before release of any pre-exec barrier.
    pub child: Option<ProcessBirth>,
    /// Verified native session; does not authorize sending input.
    pub session: Option<AttemptSession>,
    /// Positive reconciliation that the invocation and its descendants are gone.
    /// Never inferred from an exit or the release of a writer lock.
    pub contained: bool,
    /// Highest contiguous observation committed by this owner.
    pub owner_seq: u64,
    /// The event applied to this projection, for append-then-fold recovery.
    pub(crate) last_event_seq: u64,
}

/// Event kind reserved for Taskfleet's internal attempt transition producers.
pub const ATTEMPT_TRANSITION: &str = "attempt.transition";

/// A durable transition. The event envelope provides the same run and node as
/// `epoch`; owner operations additionally carry their invocation and sequence.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AttemptTransition {
    /// Full destination epoch.
    pub epoch: AttemptEpoch,
    /// Transition and its evidence.
    pub change: AttemptChange,
}

/// Observation identity checked against the exact recorded service claim.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct OwnerObservation {
    /// Claimed service invocation ID.
    pub invocation_id: uuid::Uuid,
    /// Strictly increasing, gap-free within this attempt; claim is sequence zero.
    pub seq: u64,
}

/// Evidence admitted by the state-only implementation. Later protocol and
/// delivery phases are separate facts, never inferred from these transitions.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "phase", rename_all = "kebab-case", deny_unknown_fields)]
pub enum AttemptChange {
    /// Reserve the initial or next epoch with a pinned candidate.
    Prepared {
        /// Candidate selected after preflight.
        candidate: AttemptCandidate,
    },
    /// Record launch intent before requesting the manager unit.
    LaunchRequested {
        /// Exact unit keyed by the epoch.
        unit: String,
    },
    /// Claim the requested generation exclusively.
    Claimed {
        /// Unit identity verified by the producer against the manager.
        unit: String,
        /// Owner registration delivered by the exact invocation.
        claim: AttemptClaim,
    },
    /// Register the child before releasing its pre-exec barrier.
    ChildRegistered {
        /// Owner observation identity.
        observation: OwnerObservation,
        /// Child process birth.
        child: ProcessBirth,
    },
    /// Bind one verified native session.
    SessionBound {
        /// Owner observation identity.
        observation: OwnerObservation,
        /// Verified session identity.
        session: AttemptSession,
    },
    /// Metadata-only activity from the internal fixture adapter.
    Observed {
        /// Owner observation identity.
        observation: OwnerObservation,
        /// Typed stand-in for a tool observation; no native frame bytes.
        activity: FixtureActivity,
    },
    /// Record verified containment from outside the attempt unit.
    Contained {
        /// Exact claimed invocation, or absent when no claim was recorded.
        invocation_id: Option<uuid::Uuid>,
    },
}

/// Typed observations emitted by the internal test adapter only.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum FixtureActivity {
    /// Fixture tool started.
    ToolStarted,
    /// Fixture tool finished.
    ToolFinished,
    /// Pi settled after an exhausted model error; no provider text retained.
    PiModelError,
    /// Pi settled after a quota or rate limit failure.
    PiRateLimit,
    /// Pi accepted a new model run or recovered from the error.
    PiErrorCleared,
    /// Cumulative observed final assistant token usage for this attempt.
    PiUsage {
        /// Observed total (missing message usage is not charged).
        total_tokens: u64,
    },
    /// A final Codex model error, without provider text.
    CodexModelError,
    /// A final Codex quota or rate limit failure.
    CodexRateLimit,
    /// A new Codex turn, recovery, or interruption superseded the error.
    CodexErrorCleared,
    /// Latest cumulative snapshot for the native thread, not an attempt charge.
    CodexThreadUsage {
        /// Native cumulative total (not the sum of last and total).
        total_tokens: u64,
    },
}

/// Reserved journal-only control facts for the internal owner path.
pub const ATTEMPT_CONTROL: &str = "attempt.control";

/// Invocation-scoped metadata, with no request contents or native frames.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AttemptControl {
    /// Target generation.
    pub epoch: AttemptEpoch,
    /// Current invocation, absent only before claim.
    pub invocation_id: Option<uuid::Uuid>,
    /// Durable control fact.
    pub fact: AttemptControlFact,
}

/// Supervisor and owner facts consumed from the log under the run lock.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "fact", rename_all = "kebab-case", deny_unknown_fields)]
pub enum AttemptControlFact {
    /// Verified cgroup v2 scope, persisted before there can be descendants.
    Scope {
        /// Exact kernel cgroup path.
        cgroup: String,
    },
    /// The run supervisor proved readiness and authorized initial input.
    Authorize,
    /// The sole owner irrevocably claimed dispatch, before touching the pipe.
    Sending,
    /// Cancellation fence, serialized with dispatch claim.
    Cancelled,
    /// The byte stream cannot be recovered; never resend a dispatch claim.
    TransportLost,
    /// A bounded socket handshake failed; no stop or retry authority.
    ReconnectUnverified,
    /// Verified socket handshake recovered after a failure.
    Reconnected,
}

/// Epoch metadata carried by a structured `worker.exited` event alongside its
/// normal exit status. Terminal shims do not supply this metadata.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct StructuredExit {
    /// Full epoch of the reaped child.
    pub epoch: AttemptEpoch,
    /// Owner observation identity.
    pub observation: OwnerObservation,
}
