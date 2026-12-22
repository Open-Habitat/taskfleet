//! Scripted owner facts at the durable boundary. No native process or transport
//! qualifies as a conversation adapter just by passing these fixtures.

use std::fs;
use std::os::unix::ffi::OsStrExt as _;
use std::os::unix::fs::DirBuilderExt as _;
use std::path::Path;
use std::sync::Barrier;

use serde_json::{json, Value};
use sha2::{Digest as _, Sha256};
use uuid::Uuid;

use super::*;
use crate::structured::{
    AttemptCandidate, AttemptChange, AttemptClaim, AttemptTransition, OwnerObservation,
    ProcessBirth, ATTEMPT_TRANSITION,
};
use crate::{
    append_and_apply_event, read_manifest, read_node, replay_unapplied_unlocked, RunLock, RunPaths,
};

struct FakeOwner {
    paths: RunPaths,
    epoch: AttemptEpoch,
    binding: NativeBinding,
}

impl FakeOwner {
    fn new(home: &Path) -> Self {
        let store = home.join(crate::FORMAT_FIVE);
        let id = crate::new_run_id();
        let paths = RunPaths::new(store.join("records").join(&id), id).unwrap();
        fs::DirBuilder::new()
            .mode(0o700)
            .recursive(true)
            .create(&paths.root)
            .unwrap();
        let workspace = home.join("borrowed");
        if !workspace.exists() {
            fs::create_dir(&workspace).unwrap();
        }
        let workspace = BorrowedWorkspace::capture(&workspace).unwrap();
        let epoch = AttemptEpoch {
            state_home_digest: format!("{:x}", Sha256::digest(store.as_os_str().as_bytes())),
            run_id: paths.run_id.clone(),
            node_id: "n-0001".parse().unwrap(),
            attempt: 0,
            generation: Uuid::from_u128(1),
        };
        let binding = NativeBinding {
            harness: "fake-pi".into(),
            store: "/example/native-store".into(),
            session: AttemptSession {
                session_id: "session-1".into(),
                resume_handle: "handle-1".into(),
            },
        };
        let owner = Self {
            paths,
            epoch,
            binding,
        };
        append_and_apply_event(
            &owner.paths,
            "run.created",
            None,
            None,
            json!({
                "kind":"conversation", "title":"conversation fixture", "lifecycle":"interactive",
                "transport":"structured", "no_parent":true, "borrowed_workspace": workspace
            }),
        )
        .unwrap();
        owner
            .append("node.created", json!({"kind":"conversation"}))
            .unwrap();
        owner
    }

    fn append(&self, kind: &str, data: Value) -> Result<()> {
        append_and_apply_event(&self.paths, kind, Some(&self.epoch.node_id), None, data).map(|_| ())
    }

    fn attempt(&self, change: AttemptChange) -> Result<()> {
        self.append(
            ATTEMPT_TRANSITION,
            json!(AttemptTransition {
                epoch: self.epoch.clone(),
                change
            }),
        )
    }

    fn state(&self) -> Conversation {
        *read_manifest(&self.paths).unwrap().conversation.unwrap()
    }

    fn target(&self) -> Target {
        Target {
            epoch: self.epoch.clone(),
            revision: self.state().revision,
        }
    }

    fn transition_at(&self, target: Target, change: Change) -> Result<()> {
        self.append(EVENT, json!(Transition { target, change }))
    }

    fn transition(&self, change: Change) -> Result<()> {
        self.transition_at(self.target(), change)
    }

    fn invocation(&self) -> Uuid {
        Uuid::from_u128(100 + u128::from(self.epoch.attempt))
    }

    fn start(&self) {
        self.start_with("fixture");
    }

    fn start_with(&self, trust_policy: &str) {
        self.start_child_with(trust_policy);
        self.attempt(AttemptChange::SessionBound {
            observation: OwnerObservation {
                invocation_id: self.invocation(),
                seq: 2,
            },
            session: self.binding.session.clone(),
        })
        .unwrap();
    }

    fn start_child(&self) {
        self.start_child_with("fixture");
    }

    fn start_child_with(&self, trust_policy: &str) {
        self.attempt(AttemptChange::Prepared {
            candidate: AttemptCandidate {
                candidate_index: 0,
                harness: self.binding.harness.clone(),
                executable: "/bin/fake-pi".into(),
                version: "fixture".into(),
                executable_digest: "a".repeat(64),
                adapter_revision: crate::structured::delivery::FIXTURE.into(),
                model: "fixture".into(),
                settings_sources: vec![],
                trust_policy: trust_policy.into(),
                capabilities: vec!["resume".into()],
            },
        })
        .unwrap();
        self.attempt(AttemptChange::LaunchRequested {
            unit: "fixture.service".into(),
        })
        .unwrap();
        let invocation_id = self.invocation();
        self.attempt(AttemptChange::Claimed {
            unit: "fixture.service".into(),
            claim: AttemptClaim {
                invocation_id,
                uid: 1000,
                boot_id: Uuid::from_u128(200),
                owner: ProcessBirth {
                    pid: 123,
                    start_ticks: 1000,
                },
            },
        })
        .unwrap();
        self.control(crate::structured::AttemptControlFact::Scope {
            cgroup: "/fixture".into(),
        })
        .unwrap();
        self.attempt(AttemptChange::ChildRegistered {
            observation: OwnerObservation {
                invocation_id,
                seq: 1,
            },
            child: ProcessBirth {
                pid: 124,
                start_ticks: 1001,
            },
        })
        .unwrap();
    }

    fn control(&self, fact: crate::structured::AttemptControlFact) -> Result<()> {
        self.append(
            crate::structured::ATTEMPT_CONTROL,
            json!(crate::structured::AttemptControl {
                epoch: self.epoch.clone(),
                invocation_id: Some(self.invocation()),
                fact
            }),
        )
    }

    fn delivery(&self, fact: crate::structured::delivery::Fact) -> Result<()> {
        self.append(
            crate::structured::delivery::EVENT,
            json!(crate::structured::delivery::Entry {
                epoch: self.epoch.clone(),
                invocation_id: Some(self.invocation()),
                fact
            }),
        )
    }

    fn bind(&self) -> Result<()> {
        self.transition(Change::Bind {
            binding: self.binding.clone(),
        })
    }

    fn park(&self) {
        let idle = self.target();
        self.transition(Change::ParkRequested).unwrap();
        let begin = Change::Begin {
            instruction: Uuid::from_u128(500),
        };
        assert!(self.transition_at(idle, begin.clone()).is_err());
        assert!(self.transition(begin).is_err());
        assert!(self.transition(Change::Park).is_err());
        self.attempt(AttemptChange::Contained {
            invocation_id: Some(self.invocation()),
        })
        .unwrap();
        self.transition(Change::Park).unwrap();
    }
}

#[test]
fn conversation_can_end_after_child_exits_before_binding() {
    let home = tempfile::tempdir().unwrap();
    let owner = FakeOwner::new(home.path());
    owner.start_child();
    let invocation_id = owner.invocation();
    owner.append("worker.exited", json!({
        "attempt": 0, "exit_code": 2,
        "structured_exit": {"epoch": owner.epoch, "observation": {"invocation_id": invocation_id, "seq": 2}}
    })).unwrap();
    owner
        .attempt(AttemptChange::Contained {
            invocation_id: Some(invocation_id),
        })
        .unwrap();
    owner.transition(Change::EndRequested).unwrap();
    assert_eq!(owner.state().phase, Phase::Ending);
    owner.transition(Change::End).unwrap();
    let manifest = read_manifest(&owner.paths).unwrap();
    assert_eq!(manifest.status, crate::Status::Cancelled);
    let chat = manifest.conversation.unwrap();
    assert_eq!(chat.phase, Phase::Ended);
    assert!(chat.binding.is_none());
}

#[test]
fn conversation_lost_ack_retains_one_claim_and_fences_further_input() {
    use crate::structured::{
        delivery::{Fact, Request, Target as Dest},
        AttemptControlFact,
    };
    let home = tempfile::tempdir().unwrap();
    let owner = FakeOwner::new(home.path());
    owner.start();
    owner.bind().unwrap();
    owner.control(AttemptControlFact::Authorize).unwrap();
    let revision = owner.target().revision;
    let make = |n: u128| Request {
        id: Uuid::from_u128(n),
        key: format!("{n:064x}"),
        digest: "b".repeat(64),
        bytes: 4,
        target: Dest::ConversationPrompt { revision },
    };
    let request = make(501);
    let id = request.id;
    owner.delivery(Fact::Queue { request }).unwrap();
    assert!(owner.delivery(Fact::Queue { request: make(502) }).is_err());
    owner
        .delivery(Fact::Claim {
            id,
            native: Uuid::from_u128(503),
        })
        .unwrap();
    owner.transition(Change::Begin { instruction: id }).unwrap();
    owner.control(AttemptControlFact::TransportLost).unwrap();
    owner.delivery(Fact::Uncertain { id }).unwrap();
    assert!(owner
        .delivery(Fact::Claim {
            id,
            native: Uuid::from_u128(504)
        })
        .is_err());
    assert!(owner.delivery(Fact::Queue { request: make(505) }).is_err());
    let log = crate::read_all_events(&owner.paths.events()).unwrap();
    assert_eq!(
        log.iter()
            .filter(|e| e.data["fact"]["delivery"] == "claim")
            .count(),
        1
    );
}

#[test]
fn replacing_the_borrowed_directory_refuses_resume_but_does_not_break_replay() {
    let home = tempfile::tempdir().unwrap();
    let owner = FakeOwner::new(home.path());
    owner.start();
    owner.bind().unwrap();
    owner.transition(Change::ParkRequested).unwrap();
    owner
        .attempt(AttemptChange::Contained {
            invocation_id: Some(owner.invocation()),
        })
        .unwrap();
    let before_park = read_manifest(&owner.paths).unwrap();
    owner.transition(Change::Park).unwrap();
    let parked = owner.state();
    fs::rename(parked.workspace.cwd(), home.path().join("original")).unwrap();
    fs::create_dir(parked.workspace.cwd()).unwrap();
    fs::write(parked.workspace.cwd().join("canary"), "preserve me").unwrap();
    crate::projections::write_manifest(&owner.paths, &before_park).unwrap();
    RunLock::with_lock(&owner.paths, |w| replay_unapplied_unlocked(w, &owner.paths)).unwrap();
    assert_eq!(parked, owner.state());
    let err = owner
        .transition(Change::Resume {
            generation: Uuid::from_u128(2),
        })
        .unwrap_err();
    assert!(
        err.to_string().contains("workspace identity changed"),
        "{err}"
    );
    assert_eq!(
        fs::read_to_string(parked.workspace.cwd().join("canary")).unwrap(),
        "preserve me"
    );
    assert_eq!(parked, owner.state());
}

#[test]
fn checkout_bound_resume_cannot_downgrade_to_the_legacy_dispatch_fence() {
    use crate::structured::{PI_CONVERSATION_CHECKOUT_TRUST, PI_CONVERSATION_EXPECTED_TRUST};
    let home = tempfile::tempdir().unwrap();
    let mut owner = FakeOwner::new(home.path());
    owner.start_with(PI_CONVERSATION_CHECKOUT_TRUST);
    owner.bind().unwrap();
    owner.park();
    let generation = Uuid::from_u128(2);
    owner.transition(Change::Resume { generation }).unwrap();
    owner.epoch.attempt += 1;
    owner.epoch.generation = generation;
    let candidate = read_node(&owner.paths, &owner.epoch.node_id)
        .unwrap()
        .structured_attempt
        .unwrap()
        .candidate;
    assert!(owner
        .attempt(AttemptChange::Prepared {
            candidate: AttemptCandidate {
                trust_policy: PI_CONVERSATION_EXPECTED_TRUST.into(),
                ..candidate.clone()
            }
        })
        .is_err());
    owner
        .attempt(AttemptChange::Prepared { candidate })
        .unwrap();
}

#[test]
fn conversation_resume_and_replies_compare_the_destination_at_claim() {
    use crate::structured::PI_CONVERSATION_EXPECTED_TRUST as BOUND;
    let home = tempfile::tempdir().unwrap();
    let mut owner = FakeOwner::new(home.path());
    owner.start_with(BOUND);
    owner.bind().unwrap();
    let idle = owner.target();
    let begin = Change::Begin {
        instruction: Uuid::from_u128(300),
    };
    owner.transition(begin.clone()).unwrap();
    assert!(owner.transition_at(idle, begin).is_err());
    assert!(owner.transition(Change::ParkRequested).is_err());
    owner
        .transition(Change::Turn {
            turn: "turn-1".into(),
        })
        .unwrap();
    let dialog = Dialog {
        request: "ask-1".into(),
        expires_at: jiff::Timestamp::now()
            .checked_add(std::time::Duration::from_secs(60))
            .unwrap(),
    };
    owner
        .transition(Change::Dialog {
            dialog: dialog.clone(),
        })
        .unwrap();
    let stale = owner.target();
    let answer = Change::CloseDialog {
        request: dialog.request.clone(),
    };
    owner.transition(Change::Dialog { dialog }).unwrap(); // changed action details, same native request
    assert!(owner.transition_at(stale.clone(), answer.clone()).is_err());
    assert!(owner.transition(Change::Settled).is_err());
    owner.transition(answer.clone()).unwrap();
    assert!(owner.transition(answer.clone()).is_err());
    owner.transition(Change::Settled).unwrap();
    owner.park();
    let parked = owner.target();
    let rendezvous = Barrier::new(2);
    let results = std::thread::scope(|s| {
        let left = s.spawn(|| {
            rendezvous.wait();
            owner.transition_at(
                parked.clone(),
                Change::Resume {
                    generation: Uuid::from_u128(2),
                },
            )
        });
        let right = s.spawn(|| {
            rendezvous.wait();
            owner.transition_at(
                parked.clone(),
                Change::Resume {
                    generation: Uuid::from_u128(3),
                },
            )
        });
        [left.join().unwrap(), right.join().unwrap()]
    });
    assert_eq!(results.iter().filter(|r| r.is_ok()).count(), 1);
    let Phase::Resuming { generation } = owner.state().phase else {
        panic!("no resume reservation")
    };
    owner.epoch.attempt += 1;
    owner.epoch.generation = generation;
    let recorded = read_node(&owner.paths, &owner.epoch.node_id)
        .unwrap()
        .structured_attempt
        .unwrap()
        .candidate;
    for candidate in [
        AttemptCandidate {
            model: "other".into(),
            ..recorded.clone()
        },
        AttemptCandidate {
            trust_policy: "fixture".into(),
            ..recorded
        },
    ] {
        assert!(owner
            .attempt(AttemptChange::Prepared { candidate })
            .is_err());
    }
    owner.start_with(BOUND);
    let mut wrong_store = owner.binding.clone();
    wrong_store.store = "/example/another-store".into();
    assert!(owner
        .transition(Change::Ready {
            binding: wrong_store
        })
        .is_err());
    owner
        .transition(Change::Ready {
            binding: owner.binding.clone(),
        })
        .unwrap();
    assert_eq!(owner.state().phase, Phase::Idle);
    assert!(owner.transition_at(stale, answer).is_err());
    assert!(read_node(&owner.paths, &owner.epoch.node_id)
        .unwrap()
        .last_report
        .is_none());
    assert_eq!(owner.state().binding, Some(owner.binding));
}

#[test]
fn competing_native_bindings_only_have_one_winner_and_parking_does_not_release_it() {
    let home = tempfile::tempdir().unwrap();
    let left = FakeOwner::new(home.path());
    let mut right = FakeOwner::new(home.path());
    right.binding.session.resume_handle = "alias-of-handle-1".into();
    left.start();
    right.start();
    let rendezvous = Barrier::new(2);
    let left_won = std::thread::scope(|s| {
        let l = s.spawn(|| {
            rendezvous.wait();
            left.bind()
        });
        rendezvous.wait();
        let r = right.bind();
        let l = l.join().unwrap();
        assert_ne!(l.is_ok(), r.is_ok());
        l.is_ok()
    });
    let (winner, loser) = if left_won {
        (left, right)
    } else {
        (right, left)
    };
    winner.park();
    assert!(loser
        .bind()
        .unwrap_err()
        .to_string()
        .contains("already reserved"));
    assert_eq!(loser.state().phase, Phase::Starting);
}

#[test]
fn stranded_binding_reservation_is_retryable_only_by_its_original_run() {
    let home = tempfile::tempdir().unwrap();
    let first = FakeOwner::new(home.path());
    let other = FakeOwner::new(home.path());
    first.start();
    other.start();
    let ev = crate::Event {
        ts: jiff::Timestamp::now(),
        seq: first.state().revision + 1, // admission isn't a projection write
        kind: EVENT.into(),
        run_id: first.paths.run_id.clone(),
        node_id: Some(first.epoch.node_id.clone()),
        idempotency_key: None,
        data: json!(Transition {
            target: first.target(),
            change: Change::Bind {
                binding: first.binding.clone()
            }
        }),
    };
    // Crash after reserving the native identity, before journaling the Bind.
    RunLock::with_lock(&first.paths, |_| {
        admission::before_append(&first.paths, &ev)
    })
    .unwrap();
    assert_eq!(first.state().phase, Phase::Starting);
    assert!(other.bind().is_err());
    first.bind().unwrap();
    first.park();
    let claims = home.path().join(".conversation-claims");
    let key = fs::read_dir(claims)
        .unwrap()
        .map(|r| r.unwrap().path())
        .find(|p| p.extension().is_some_and(|ext| ext == "json"))
        .unwrap();
    fs::remove_file(key).unwrap();
    assert!(first
        .transition(Change::Resume {
            generation: Uuid::from_u128(2)
        })
        .is_err());
    assert_eq!(first.state().phase, Phase::Parked);
}

#[test]
fn worker_and_git_events_cannot_gain_conversation_authority() {
    let home = tempfile::tempdir().unwrap();
    let owner = FakeOwner::new(home.path());
    let bytes = fs::read(owner.paths.events()).unwrap();
    for (event, data) in [
        (
            "node.created",
            json!({"kind":"conversation", "branch":"unowned", "worktree_path":"/example"}),
        ),
        ("node.report", json!({"kind":"spinoff", "success":true})),
        ("merge.started", json!({})),
        ("cleanup.discard_authorized", json!({})),
        ("node.round_landed", json!({})),
        ("attempt.delivery", json!({})),
    ] {
        assert!(owner.append(event, data).is_err(), "accepted {event}");
    }
    assert_eq!(bytes, fs::read(owner.paths.events()).unwrap());
}
