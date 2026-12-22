use super::super::{
    browser_view_with_policy, control, materialize, profile, revision, supervise,
    with_startup_refusal, BorrowedWorkspace, CreateRoute, StartupRefusalReason,
};
use super::*;
use crate::config::Config;
use crate::run::structured_owner::locked;

fn fixture() -> (tempfile::TempDir, RunPaths) {
    let (home, root, checkout) = super::super::import_tests::fixture();
    let config: Config = toml::from_str(
        r#"
[profiles.chat]
description = "Offline manual Pi fixture"
capability = "fast"
residency = "local"
transport = "structured"
[[profiles.chat.agents]]
harness = "pi"
command = ["/example/pi", "--agent-dir", "/example/native", "--model", "example/test"]
[conversation.chat]
manual_model = "example/test"
idle_seconds = 20
"#,
    )
    .unwrap();
    let (selection, _) = profile(&config, "chat").unwrap();
    let mut candidate = pi::describe_conversation(&config.profiles["chat"].agents[0]).unwrap();
    pi::bind_expected(&mut candidate, true);
    let (paths, _) = materialize(
        &root,
        "chat",
        "create",
        "chat",
        CreateRoute::Manual(None),
        &checkout,
        || Ok((selection, candidate)),
    )
    .unwrap();
    (home, paths)
}

fn examples() -> Value {
    serde_json::from_str(include_str!(concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/../../contracts/pi-conversation-v2/exchange.json"
    )))
    .unwrap()
}

#[test]
fn startup_refusal_is_epoch_scoped_metadata_without_private_diagnostics() {
    let (_home, paths) = fixture();
    let read = || {
        super::super::super::parent::inspect(&paths, |s| {
            Ok(
                browser_view_with_policy(&paths, &s, &Ok(std::time::Duration::from_secs(30)))
                    ["startup"]
                    .clone(),
            )
        })
        .unwrap()
    };
    assert_eq!(read(), json!({"phase":"published","reason":null}));
    let refusal = locked(&paths, |_, _, s| {
        Ok(with_startup_refusal(
            s.attempt()?,
            error("private source error"),
            StartupRefusalReason::NativeLaunchPinUnverified,
        )
        .details
        .unwrap()["startup_refusal"]
            .clone())
    })
    .unwrap();
    let mut stale = refusal.clone();
    stale["epoch"]["generation"] = json!(Uuid::new_v4());
    let record = |refusal| {
        taskfleet_core::append_and_apply_event(&paths, "supervisor.exited", None, None,
        json!({"pid":1,"reason":"structured-owner-supervision-ended","startup_refusal":refusal})).unwrap()
    };
    record(stale);
    assert_eq!(read()["phase"], "published");
    record(refusal);
    assert_eq!(
        read(),
        json!({"phase":"refused","reason":"native_launch_pin_unverified"})
    );
    assert!(!std::fs::read_to_string(paths.events())
        .unwrap()
        .contains("private source error"));
}

#[test]
fn private_lookup_is_read_only_even_between_journal_and_projection() {
    let (_home, paths) = fixture();
    let example = examples();
    let original = locked(&paths, |_, _, s| revision(&s)).unwrap();
    let lookup = |verb, key| {
        super::super::super::parent::inspect(&paths, |s| {
            lookup_locked(&paths, &s, verb, &original, Some(key), None)
        })
    };
    let compare = |mut got: Value, name: &str| {
        got["run_id"] = example[name]["data"]["run_id"].clone();
        assert_eq!(got, example[name]["data"], "{name}");
    };
    compare(lookup(Verb::Send, "send").unwrap(), "not_admitted");
    let checkpoint = std::fs::read(paths.manifest()).unwrap();
    let receipt = control(&paths, original.clone(), Some("end"), true).unwrap();
    std::fs::write(paths.manifest(), &checkpoint).unwrap();
    let journal = std::fs::read(paths.events()).unwrap();
    compare(lookup(Verb::End, "end").unwrap(), "unapplied_intent");
    compare(lookup(Verb::Send, "send").unwrap(), "unapplied_intent");
    assert_eq!(std::fs::read(paths.manifest()).unwrap(), checkpoint);
    assert_eq!(std::fs::read(paths.events()).unwrap(), journal);
    assert_eq!(
        control(&paths, original.clone(), Some("end"), true).unwrap(),
        receipt
    );
    assert_eq!(
        lookup(Verb::Send, "end").unwrap_err().code,
        "delivery_key_conflict"
    );
    assert_eq!(lookup(Verb::End, "end").unwrap()["settlement"], Value::Null);
    supervise(&paths, || false, Some(1)).unwrap();
    let mut result = lookup(Verb::End, "end").unwrap();
    assert_eq!(result["receipt_seq"], receipt["receipt_seq"]);
    result["receipt_seq"] = example["end_settled"]["data"]["receipt_seq"].clone();
    compare(result, "end_settled");
    let mut changed = original;
    changed.revision += 1;
    let err = super::super::super::parent::inspect(&paths, |s| {
        lookup_locked(&paths, &s, Verb::End, &changed, Some("end"), None)
    })
    .unwrap_err();
    assert_eq!(err.code, "delivery_key_conflict");
}

#[test]
fn stop_settlement_does_not_follow_the_latest_turn_or_generation() {
    let example = examples();
    let epoch = serde_json::from_value::<Revision>(
        example["ready_window"]["data"]["conversation"]["target"].clone(),
    )
    .unwrap()
    .epoch;
    let new = AttemptEpoch {
        attempt: 1,
        generation: Uuid::new_v4(),
        ..epoch.clone()
    };
    let first = Uuid::new_v4();
    let next = Uuid::new_v4();
    let change = |seq, epoch: &AttemptEpoch, change| {
        (
            seq,
            Transition {
                target: Revision {
                    epoch: epoch.clone(),
                    revision: seq - 1,
                },
                change,
            },
        )
    };
    let history = Timeline {
        changes: vec![
            change(2, &epoch, Change::Begin { instruction: first }),
            change(3, &epoch, Change::StopRequested),
            change(
                4,
                &epoch,
                Change::Finished {
                    outcome: TurnOutcome::Interrupted,
                },
            ),
            change(5, &epoch, Change::ParkRequested),
            change(6, &epoch, Change::Park),
            change(
                7,
                &epoch,
                Change::Resume {
                    generation: new.generation,
                },
            ),
            change(8, &new, Change::Begin { instruction: next }),
            change(9, &new, Change::StopRequested),
            change(10, &new, Change::EndRequested),
            change(11, &new, Change::End),
        ],
    };
    assert_eq!(history.turn(first), Some("interrupted"));
    assert_eq!(history.stop(3, &epoch), Some("interrupted"));
    assert_eq!(history.turn(next), None);
    assert_eq!(history.stop(9, &new), None);
}

#[test]
fn contract_preserves_old_and_unqualified_envelopes_without_a_fallback() {
    let examples = examples();
    assert!(examples["old_preview"]["data"]
        .get("conversation_contract_version")
        .is_none());
    assert!(examples["unqualified_preview"]["data"]["conversation_contract_version"].is_null());
    assert_eq!(
        examples["preview"]["data"]["conversation_contract_version"],
        CONTRACT_VERSION
    );
    let malformed = &examples["malformed_window"]["data"]["conversation"];
    assert!(malformed["ready_for_input"].as_bool().is_none());
    assert!(parse_target(&malformed["target"].to_string()).is_err());
    let checkout: BorrowedWorkspace = serde_json::from_value(examples["checkout"].clone()).unwrap();
    assert_eq!(json!(checkout), examples["checkout"]);
}
