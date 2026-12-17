use super::*;

fn attempt() -> AttemptEpoch {
    AttemptEpoch {
        state_home_digest: "a".repeat(64),
        run_id: crate::RunId::parse_str(&crate::new_run_id()).unwrap(),
        node_id: crate::NodeId::parse_str("n-0001").unwrap(),
        attempt: 0,
        generation: Uuid::new_v4(),
    }
}

fn request(target: Target, key: &str) -> Request {
    Request {
        target,
        id: Uuid::new_v4(),
        key: key.repeat(64),
        digest: "b".repeat(64),
        bytes: 42,
    }
}

fn entry(epoch: &AttemptEpoch, fact: Fact) -> Entry {
    Entry {
        epoch: epoch.clone(),
        invocation_id: None,
        fact,
    }
}

#[test]
fn replay_keeps_keys_and_fences_prior_uncertainty_past_body_expiry() {
    let mut l = Ledger::default();
    let epoch = attempt();
    let now = Timestamp::UNIX_EPOCH;
    let initial = request(Target::Initial, "a");
    let id = initial.id;
    let native = Uuid::new_v4();
    l.apply(entry(&epoch, Fact::Queue { request: initial }), now)
        .unwrap();
    l.apply(entry(&epoch, Fact::Claim { id, native }), now)
        .unwrap();
    assert!(l
        .apply(
            entry(
                &epoch,
                Fact::Ack {
                    id,
                    native: Uuid::new_v4(),
                    accepted: true
                }
            ),
            now
        )
        .is_err());
    l.apply(entry(&epoch, Fact::Uncertain { id }), now).unwrap();
    assert!(l.apply(entry(&epoch, Fact::Withdraw { id }), now).is_err());
    assert!(l
        .apply(entry(&epoch, Fact::ExpireBody { id }), now)
        .is_err());
    let after = now.checked_add(RETAIN).unwrap();
    l.apply(entry(&epoch, Fact::ExpireBody { id }), after)
        .unwrap();
    let prior = l.lookup(&"a".repeat(64)).unwrap();
    assert_eq!(
        (prior.id, prior.phase, prior.body_available),
        (id, Phase::Uncertain, false)
    );
    let next = AttemptEpoch {
        attempt: 1,
        generation: Uuid::new_v4(),
        ..epoch.clone()
    };
    assert!(l
        .apply(
            entry(
                &next,
                Fact::Queue {
                    request: request(Target::Initial, "a")
                }
            ),
            after
        )
        .is_err());
    let new = request(Target::Initial, "c");
    let new_id = new.id;
    l.apply(entry(&next, Fact::Queue { request: new }), after)
        .unwrap();
    assert!(l
        .apply(
            entry(
                &next,
                Fact::Claim {
                    id: new_id,
                    native: Uuid::new_v4()
                }
            ),
            after
        )
        .is_err());
}

#[test]
fn a_dialog_reply_is_bound_to_attempt_and_deadline_at_queue_and_claim() {
    let mut l = Ledger::default();
    let epoch = attempt();
    let now = Timestamp::UNIX_EPOCH;
    let initial = request(Target::Initial, "a");
    let id = initial.id;
    l.apply(entry(&epoch, Fact::Queue { request: initial }), now)
        .unwrap();
    l.apply(
        entry(
            &epoch,
            Fact::Claim {
                id,
                native: Uuid::new_v4(),
            },
        ),
        now,
    )
    .unwrap();
    let dialog = Dialog {
        id: Uuid::new_v4(),
        native: Uuid::new_v4(),
        answer: Answer::Confirm,
        deadline: now.checked_add(Duration::from_secs(2)).unwrap(),
    };
    let deadline = dialog.deadline;
    let dialog_id = dialog.id;
    l.apply(entry(&epoch, Fact::Dialog { dialog }), now)
        .unwrap();
    let target = Target::Reply { dialog: dialog_id };
    let stale = AttemptEpoch {
        generation: Uuid::new_v4(),
        ..epoch.clone()
    };
    for (where_, when) in [(&stale, now), (&epoch, deadline)] {
        assert!(l
            .apply(
                entry(
                    where_,
                    Fact::Queue {
                        request: request(target, "b")
                    }
                ),
                when
            )
            .is_err());
    }
    let answer = request(target, "b");
    let reply = answer.id;
    l.apply(entry(&epoch, Fact::Queue { request: answer }), now)
        .unwrap();
    assert!(l
        .apply(
            entry(
                &epoch,
                Fact::Queue {
                    request: request(target, "c")
                }
            ),
            now
        )
        .is_err());
    assert!(l
        .apply(
            entry(
                &epoch,
                Fact::Claim {
                    id: reply,
                    native: Uuid::new_v4()
                }
            ),
            deadline
        )
        .is_err());
    l.apply(
        entry(&epoch, Fact::ExpireDialog { id: dialog_id }),
        deadline,
    )
    .unwrap();
    assert!(!l.active_dialog(&l.dialogs[&dialog_id]));
}
