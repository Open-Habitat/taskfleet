use serde_json::{json, Value};
use taskfleet_core::structured::{
    AttemptCandidate, AttemptChange, AttemptClaim, AttemptControl, AttemptControlFact as Fact,
    AttemptEpoch, AttemptSession, AttemptTransition, OwnerObservation, ProcessBirth,
    StructuredExit, WorkerTransport, ATTEMPT_CONTROL, ATTEMPT_TRANSITION,
};
use taskfleet_core::{
    append_and_apply_unlocked, read_manifest, read_node, replay_unapplied_unlocked, NodeId,
    RunLock, RunPaths, Shared, Status,
};
use uuid::Uuid;

struct Fixture {
    _dir: tempfile::TempDir,
    paths: RunPaths,
    node: NodeId,
    epoch: AttemptEpoch,
}

impl Fixture {
    fn empty() -> Self {
        let dir = tempfile::tempdir().unwrap();
        let id = taskfleet_core::RunId::parse_str(&taskfleet_core::new_run_id()).unwrap();
        let node = NodeId::parse_str("n-0001").unwrap();
        let paths = RunPaths::from_validated(dir.path(), id.clone()).unwrap();
        let epoch = AttemptEpoch {
            state_home_digest: "a".repeat(64),
            run_id: id,
            node_id: node.clone(),
            attempt: 0,
            generation: Uuid::new_v4(),
        };
        Self {
            _dir: dir,
            paths,
            node,
            epoch,
        }
    }

    fn new() -> Self {
        let f = Self::empty();
        f.append("run.created", false, bootstrap()).unwrap();
        f.append("node.created", true, json!({"kind":"spinoff"}))
            .unwrap();
        f
    }

    fn append(&self, kind: &str, with_node: bool, data: Value) -> taskfleet_core::Result<u64> {
        RunLock::with_lock(&self.paths, |lock| {
            append_and_apply_unlocked(
                lock,
                &self.paths,
                kind,
                with_node.then_some(&self.node),
                None,
                data,
            )
        })
    }

    fn change(&self, epoch: &AttemptEpoch, change: AttemptChange) -> taskfleet_core::Result<u64> {
        self.append(
            ATTEMPT_TRANSITION,
            true,
            json!(AttemptTransition {
                epoch: epoch.clone(),
                change
            }),
        )
    }

    fn replay(&self) {
        RunLock::with_lock(&self.paths, |lock| {
            replay_unapplied_unlocked(lock, &self.paths)
        })
        .unwrap();
    }

    // Materialize the precise states after log fsync and each projection fsync
    // in the real append. Keep the durable row and rewind only projections.
    fn check_crash_cuts(&self, kind: &str, with_node: bool, data: Value) {
        let m = self.paths.manifest();
        let n = self.paths.node(&self.node);
        let before_m = std::fs::read(&m).ok();
        let before_n = std::fs::read(&n).ok();
        let seq = self.append(kind, with_node, data).unwrap();
        let after_m = std::fs::read(&m).unwrap();
        let after_n = std::fs::read(&n).ok();
        let mut cuts = vec![(before_m.as_deref(), before_n.as_deref())];
        let intermediate;
        if matches!(kind, "run.created" | "node.created") {
            // Bootstrap projects Manifest before Node, then rewrites Manifest
            // to advance the watermark and derived count after both writes.
            let mut manifest: Value = serde_json::from_slice(&after_m).unwrap();
            manifest["applied_seq"] = json!(seq - 1);
            manifest["node_count"] = json!(0);
            intermediate = serde_json::to_vec(&manifest).unwrap();
            cuts.push((Some(intermediate.as_slice()), before_n.as_deref()));
            if with_node {
                cuts.push((Some(intermediate.as_slice()), after_n.as_deref()));
            }
        } else {
            cuts.push((before_m.as_deref(), after_n.as_deref()));
        }
        for (m_bytes, n_bytes) in cuts {
            restore(&m, m_bytes);
            restore(&n, n_bytes);
            self.replay();
            RunLock::with_shared_lock(&self.paths.lock(), || {
                assert_eq!(std::fs::read(&m).unwrap(), after_m, "manifest after {kind}");
                assert_eq!(std::fs::read(&n).ok(), after_n, "node after {kind}");
                assert_eq!(read_manifest(&self.paths)?.applied_seq, seq);
                Ok(())
            })
            .unwrap();
        }
    }
}

fn restore(path: &std::path::Path, bytes: Option<&[u8]>) {
    if let Some(bytes) = bytes {
        std::fs::write(path, bytes).unwrap();
    } else if path.exists() {
        std::fs::remove_file(path).unwrap();
    }
}

fn bootstrap() -> Value {
    json!({"kind":"spinoff", "title":"fixture", "lifecycle":"autonomous", "transport":"structured"})
}

fn prepared() -> AttemptChange {
    AttemptChange::Prepared {
        candidate: AttemptCandidate {
            candidate_index: 0,
            harness: "pi".into(),
            executable: "/opt/example/bin/pi".into(),
            version: "1.10.0".into(),
            executable_digest: "b".repeat(64),
            adapter_revision: "rpc-1".into(),
            model: "fixture-model".into(),
            settings_sources: vec!["pinned".into()],
            trust_policy: "fixture-policy".into(),
            capabilities: vec!["prompt".into()],
        },
    }
}

fn requested() -> AttemptChange {
    AttemptChange::LaunchRequested {
        unit: "taskfleet-attempt-fixture.service".into(),
    }
}

fn claim(invocation_id: Uuid) -> AttemptChange {
    AttemptChange::Claimed {
        unit: "taskfleet-attempt-fixture.service".into(),
        claim: AttemptClaim {
            invocation_id,
            boot_id: Uuid::new_v4(),
            uid: 1000,
            owner: ProcessBirth {
                pid: 123,
                start_ticks: 100,
            },
        },
    }
}

fn observation(invocation_id: Uuid, seq: u64) -> OwnerObservation {
    OwnerObservation { invocation_id, seq }
}

fn registered(observation: OwnerObservation) -> AttemptChange {
    AttemptChange::ChildRegistered {
        observation,
        child: ProcessBirth {
            pid: 124,
            start_ticks: 110,
        },
    }
}

fn bound(observation: OwnerObservation) -> AttemptChange {
    AttemptChange::SessionBound {
        observation,
        session: AttemptSession {
            session_id: "session-id".into(),
            resume_handle: "native-handle".into(),
        },
    }
}

fn exit(epoch: &AttemptEpoch, observation: OwnerObservation) -> Value {
    json!({"attempt":epoch.attempt, "exit_code":0, "structured_exit": StructuredExit { epoch: epoch.clone(), observation }})
}

#[test]
fn replay_converges_at_every_projection_boundary() {
    let f = Fixture::empty();
    f.check_crash_cuts("run.created", false, bootstrap());
    f.check_crash_cuts(
        "node.created",
        true,
        json!({"kind":"spinoff", "source_branch":"main"}),
    );
    assert_eq!(
        read_manifest(&f.paths).unwrap().source_branch.as_deref(),
        Some("main")
    );
    let invocation = Uuid::new_v4();
    let check = |change| {
        f.check_crash_cuts(
            ATTEMPT_TRANSITION,
            true,
            json!(AttemptTransition {
                epoch: f.epoch.clone(),
                change
            }),
        );
    };
    check(prepared());
    check(requested());
    check(claim(invocation));
    check(registered(observation(invocation, 1)));
    check(bound(observation(invocation, 2)));
    f.check_crash_cuts(
        "worker.exited",
        true,
        exit(&f.epoch, observation(invocation, 3)),
    );
    check(AttemptChange::Contained {
        invocation_id: Some(invocation),
    });
    let node = read_node(&f.paths, &f.node).unwrap();
    assert_eq!(node.status, Status::Pending, "exit is not an outcome");
    assert!(node.worker_exit.is_some());
    let a = node.structured_attempt.unwrap();
    assert_eq!(a.epoch, f.epoch);
    assert_eq!(a.claim.unwrap().invocation_id, invocation);
    assert_eq!(a.child.unwrap().pid, 124);
    assert_eq!(a.session.unwrap().resume_handle, "native-handle");
    assert_eq!(a.owner_seq, 3);
    assert!(a.contained);
}

#[test]
fn conflicting_and_stale_mutations_do_not_enter_the_log() {
    let f = Fixture::new();
    let inv = Uuid::new_v4();
    let foreign = Uuid::new_v4();
    let e = &f.epoch;
    let mut next = AttemptEpoch {
        attempt: 1,
        generation: Uuid::new_v4(),
        ..e.clone()
    };
    assert!(f.change(&next, prepared()).is_err());
    f.change(e, prepared()).unwrap();
    assert!(f.change(e, claim(inv)).is_err());
    f.change(e, requested()).unwrap();
    let AttemptChange::Claimed {
        claim: wrong_unit_claim,
        ..
    } = claim(inv)
    else {
        unreachable!()
    };
    assert!(f
        .change(
            e,
            AttemptChange::Claimed {
                unit: "foreign.service".into(),
                claim: wrong_unit_claim
            }
        )
        .is_err());
    {
        // A shared reader cannot see the projection mid-transition, and two
        // claimants cannot both win the exclusive append/validate window.
        let lock = RunLock::acquire_existing(&f.paths.lock()).unwrap();
        assert!(
            RunLock::<Shared>::try_acquire_shared_existing(&f.paths.lock())
                .unwrap()
                .is_none()
        );
        drop(lock);
    }
    std::thread::scope(|s| {
        let a = s.spawn(|| f.change(e, claim(inv)));
        let b = s.spawn(|| f.change(e, claim(foreign)));
        assert_ne!(a.join().unwrap().is_ok(), b.join().unwrap().is_ok());
    });
    let inv = read_node(&f.paths, &f.node)
        .unwrap()
        .structured_attempt
        .unwrap()
        .claim
        .unwrap()
        .invocation_id;
    let before = std::fs::read(f.paths.events()).unwrap();
    let wrong = AttemptEpoch {
        generation: Uuid::new_v4(),
        ..e.clone()
    };
    assert!(f.change(&wrong, registered(observation(inv, 1))).is_err());
    assert!(f
        .change(e, registered(observation(Uuid::new_v4(), 1)))
        .is_err());
    assert!(f.change(e, registered(observation(inv, 2))).is_err());
    assert!(f.change(e, bound(observation(inv, 1))).is_err());
    assert_eq!(std::fs::read(f.paths.events()).unwrap(), before);
    f.change(e, registered(observation(inv, 1))).unwrap();
    f.change(e, bound(observation(inv, 2))).unwrap();
    let before = std::fs::read(f.paths.events()).unwrap();
    assert!(f
        .append("worker.exited", true, json!({"attempt":0,"exit_code":0}))
        .is_err());
    assert!(f
        .append("worker.exited", true, exit(&wrong, observation(inv, 3)))
        .is_err());
    assert!(f
        .append("worker.exited", true, exit(e, observation(inv, 2)))
        .is_err());
    assert!(f
        .change(
            e,
            AttemptChange::Contained {
                invocation_id: None
            }
        )
        .is_err());
    assert_eq!(std::fs::read(f.paths.events()).unwrap(), before);
    f.append("worker.exited", true, exit(e, observation(inv, 3)))
        .unwrap();
    assert!(
        f.change(&next, prepared()).is_err(),
        "child exit cannot authorize another owner"
    );
    f.change(
        e,
        AttemptChange::Contained {
            invocation_id: Some(inv),
        },
    )
    .unwrap();
    assert!(f
        .append("worker.exited", true, exit(e, observation(inv, 4)))
        .is_err());
    next.state_home_digest = "f".repeat(64);
    assert!(f.change(&next, prepared()).is_err());
    next.state_home_digest.clone_from(&e.state_home_digest);
    f.change(&next, prepared()).unwrap();
    let before = std::fs::read(f.paths.events()).unwrap();
    assert!(f
        .append("worker.exited", true, exit(e, observation(inv, 4)))
        .is_err());
    for kind in [
        "node.report",
        "node.round_reported",
        "merge.started",
        "node.retry",
    ] {
        assert!(
            f.append(kind, true, json!({"epoch":e,"success":true}))
                .is_err(),
            "{kind}"
        );
    }
    assert_eq!(std::fs::read(f.paths.events()).unwrap(), before);
    let n = read_node(&f.paths, &f.node).unwrap();
    assert!(n.worker_exit.is_none());
    assert_eq!(n.retry_attempts, 1);
    assert_eq!(n.structured_attempt.unwrap().epoch, next);
}

#[test]
fn release_and_cancellation_are_ordered_and_replay_from_the_journal() {
    for cancel_before_send in [true, false] {
        let f = Fixture::new();
        let invocation = Uuid::new_v4();
        let row = |fact| {
            json!(AttemptControl {
                epoch: f.epoch.clone(),
                invocation_id: Some(invocation),
                fact
            })
        };
        let check = |fact| f.check_crash_cuts(ATTEMPT_CONTROL, true, row(fact));
        let reject = |fact| {
            let before = std::fs::read(f.paths.events()).unwrap();
            assert!(f.append(ATTEMPT_CONTROL, true, row(fact)).is_err());
            assert_eq!(std::fs::read(f.paths.events()).unwrap(), before);
        };
        f.change(&f.epoch, prepared()).unwrap();
        f.change(&f.epoch, requested()).unwrap();
        f.change(&f.epoch, claim(invocation)).unwrap();
        reject(Fact::Authorize);
        check(Fact::Scope {
            cgroup: "/example.service".into(),
        });
        f.change(&f.epoch, registered(observation(invocation, 1)))
            .unwrap();
        f.change(&f.epoch, bound(observation(invocation, 2)))
            .unwrap();
        reject(Fact::Sending);
        check(Fact::Authorize);
        reject(Fact::Authorize);
        if !cancel_before_send {
            check(Fact::Sending);
        }
        check(Fact::Cancelled);
        reject(Fact::Sending);
        check(Fact::TransportLost);
        reject(Fact::TransportLost);
        assert_eq!(
            read_node(&f.paths, &f.node).unwrap().status,
            Status::Pending
        );
    }
}

#[test]
fn exhausted_counters_fail_closed() {
    let f = Fixture::new();
    let inv = Uuid::new_v4();
    f.change(&f.epoch, prepared()).unwrap();
    f.change(&f.epoch, requested()).unwrap();
    f.change(&f.epoch, claim(inv)).unwrap();
    let path = f.paths.node(&f.node);
    let mut v: Value = serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
    // These values cannot be reached in a test by advancing one at a time.
    v["structured_attempt"]["owner_seq"] = json!(u64::MAX);
    std::fs::write(&path, serde_json::to_vec(&v).unwrap()).unwrap();
    assert!(f.change(&f.epoch, registered(observation(inv, 0))).is_err());
    v["structured_attempt"]["epoch"]["attempt"] = json!(u32::MAX);
    v["retry_attempts"] = json!(u32::MAX);
    v["structured_attempt"]["contained"] = json!(true);
    std::fs::write(path, serde_json::to_vec(&v).unwrap()).unwrap();
    let wrapped = AttemptEpoch {
        generation: Uuid::new_v4(),
        ..f.epoch.clone()
    };
    assert!(f.change(&wrapped, prepared()).is_err());
}

#[test]
fn old_terminal_records_remain_readable_and_unknown_transport_refuses() {
    let f = Fixture::empty();
    for bad in [Value::Null, json!("future")] {
        let mut data = bootstrap();
        data["transport"] = bad;
        assert!(f.append("run.created", false, data).is_err());
    }
    let mut data = bootstrap();
    data.as_object_mut().unwrap().remove("transport");
    f.append("run.created", false, data).unwrap();
    f.append("node.created", true, json!({"kind":"spinoff"}))
        .unwrap();
    for path in [f.paths.manifest(), f.paths.node(&f.node)] {
        let mut v: Value = serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
        assert!(v.get("transport").is_none());
        v["schema_version"] = json!(4);
        std::fs::write(path, serde_json::to_vec(&v).unwrap()).unwrap();
    }
    assert_eq!(
        read_manifest(&f.paths).unwrap().transport,
        WorkerTransport::Terminal
    );
    assert!(f.change(&f.epoch, prepared()).is_err());
    f.append("worker.exited", true, json!({"exit_code":0}))
        .unwrap();
    f.append("node.report", true, json!({"success":true}))
        .unwrap();
    assert_eq!(read_node(&f.paths, &f.node).unwrap().status, Status::Done);

    let path = f.paths.manifest();
    let mut recorded: Value = serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
    recorded["transport"] = json!("future");
    std::fs::write(path, serde_json::to_vec(&recorded).unwrap()).unwrap();
    assert!(read_manifest(&f.paths).is_err());
}
