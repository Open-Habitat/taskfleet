use std::sync::Barrier;

use super::*;

pub(super) fn fixture() -> (tempfile::TempDir, std::path::PathBuf, BorrowedWorkspace) {
    let home = tempfile::tempdir().unwrap();
    let home_path = home.path().canonicalize().unwrap();
    let root = home_path.join(taskfleet_core::FORMAT_FIVE);
    writer_fence::open_directory(&taskfleet_core::runs_dir(&root), 3, true).unwrap();
    writer_fence::open_directory(
        &taskfleet_core::runs_dir(&taskfleet_core::staging_dir(&root)),
        4,
        true,
    )
    .unwrap();
    let workspace = BorrowedWorkspace::capture(&home_path).unwrap();
    (home, root, workspace)
}

fn prepared(workspace: &BorrowedWorkspace) -> (AgentSelection, AttemptCandidate) {
    let c = acp::candidate("/example/agy", workspace.cwd().to_str().unwrap()).unwrap();
    let selection = AgentSelection {
        schema_version: 1,
        profile: "chat".into(),
        selection_source: "cli".into(),
        interaction: "explicit-interactive".into(),
        capability: "fast".into(),
        residency: "local".into(),
        requested_harness: None,
        model_fallback: None,
        selected: SelectedAgentCandidate {
            candidate_index: 0,
            harness: "agy".into(),
            command: vec![c.executable.clone()],
            telemetry: None,
        },
        fallback: vec![],
    };
    (selection, c)
}

#[test]
fn keyed_end_recovers_receipt_after_projection_loss_and_containment() {
    let (_home, root, workspace) = fixture();
    let (paths, _) = materialize(
        &root,
        "chat",
        "create",
        "chat",
        CreateRoute::Manual(None),
        &workspace,
        || Ok(prepared(&workspace)),
    )
    .unwrap();
    let target = locked_inner(&paths, true, |_, _, s| revision(&s)).unwrap();
    let old_manifest = std::fs::read(paths.manifest()).unwrap();
    let err = control(&paths, target.clone(), Some(" "), true).unwrap_err();
    assert_eq!(err.code, "invalid_delivery_key");
    let receipt = control(&paths, target.clone(), Some("end-key"), true).unwrap();
    // Simulate the cut with the request durable, before its manifest write.
    std::fs::write(paths.manifest(), old_manifest).unwrap();
    assert_eq!(
        control(&paths, target.clone(), Some("end-key"), true).unwrap(),
        receipt
    );
    supervise(&paths, || false, Some(1)).unwrap();
    assert_eq!(
        taskfleet_core::read_manifest(&paths).unwrap().status,
        taskfleet_core::Status::Cancelled
    );
    assert_eq!(
        control(&paths, target.clone(), Some("end-key"), true).unwrap(),
        receipt
    );
    assert_eq!(
        control(&paths, target, Some("end-key"), false)
            .unwrap_err()
            .code,
        "delivery_key_conflict"
    );
    let ended = locked_inner(&paths, true, |_, _, s| revision(&s)).unwrap();
    assert_eq!(
        control(&paths, ended.clone(), Some("end-key"), true)
            .unwrap_err()
            .code,
        "delivery_key_conflict"
    );
    assert_eq!(
        control(&paths, ended, Some("other-key"), true)
            .unwrap_err()
            .code,
        "conversation_already_ending"
    );
    let events = taskfleet_core::read_all_events(&paths.events()).unwrap();
    let [accepted]: [&taskfleet_core::Event; 1] = events
        .iter()
        .filter(|e| e.kind == taskfleet_core::conversation::EVENT && e.idempotency_key.is_some())
        .collect::<Vec<_>>()
        .try_into()
        .expect("only the original End created a receipt");
    assert_eq!(receipt["receipt_seq"], accepted.seq);
    assert_ne!(accepted.idempotency_key.as_deref(), Some("end-key"));
}

#[test]
fn acp_cutover_requires_current_boot_and_process_births() {
    let birth = manager::birth(std::process::id()).unwrap();
    let mut claim = taskfleet_core::structured::AttemptClaim {
        invocation_id: Uuid::new_v4(),
        boot_id: manager::boot_id().unwrap(),
        uid: super::super::uid(),
        owner: birth.clone(),
    };
    // Use this test process as a deterministic birth record; no native child.
    assert!(same_live_invocation(&claim, &birth));
    let stale = taskfleet_core::structured::ProcessBirth {
        start_ticks: birth.start_ticks + 1,
        ..birth.clone()
    };
    assert!(!same_live_invocation(&claim, &stale));
    claim.boot_id = Uuid::nil();
    assert!(!same_live_invocation(&claim, &birth));
}

#[test]
fn acp_adoption_concurrent_writers_and_retry_before_product_switch() {
    let (_home, root, workspace) = fixture();
    let import = |key| {
        materialize(
            &root,
            "chat",
            key,
            "import",
            CreateRoute::Import("existing-1"),
            &workspace,
            || Ok(prepared(&workspace)),
        )
    };
    let gate = Barrier::new(2);
    let (a, b) = std::thread::scope(|s| {
        let a = s.spawn(|| {
            gate.wait();
            import("product-a")
        });
        let b = s.spawn(|| {
            gate.wait();
            import("product-b")
        });
        (a.join().unwrap(), b.join().unwrap())
    });
    let (key, paths) = match (a, b) {
        (Ok((paths, false)), Err(e)) => {
            assert!(e.message.contains("already reserved"));
            ("product-a", paths)
        }
        (Err(e), Ok((paths, false))) => {
            assert!(e.message.contains("already reserved"));
            ("product-b", paths)
        }
        _ => panic!("one drained native session must have exactly one published owner"),
    };
    let (existing, replay) = materialize(
        &root,
        "chat",
        key,
        "import",
        CreateRoute::Import("existing-1"),
        &workspace,
        || Ok(prepared(&workspace)),
    )
    .unwrap();
    assert!(replay);
    assert_eq!(paths.run_id, existing.run_id);
    let manifest = taskfleet_core::read_manifest(&paths).unwrap();
    let chat = manifest.conversation.unwrap();
    assert_eq!(chat.phase, Phase::Starting); // not switchable without positive load
    assert!(chat.binding.is_none());
    let node = taskfleet_core::read_node(&paths, &node_id()).unwrap();
    let attempt = node.structured_attempt.unwrap();
    assert!(attempt.unit.is_none() && attempt.session.is_none());
    assert_eq!(acp::import_session(&attempt.candidate), Some("existing-1"));
    let binding = acp::binding(&attempt.candidate, "existing-1").unwrap();
    taskfleet_core::conversation::verify_binding(&paths, &binding).unwrap();
    let report = taskfleet_core::append_and_apply_event(
        &paths,
        "node.report",
        Some(&node_id()),
        None,
        json!({"success":true,"summary":"offline worker report fixture"}),
    );
    assert!(
        report.is_err(),
        "an imported ACP conversation has no worker-report authority"
    );
    assert!(taskfleet_core::read_node(&paths, &node_id())
        .unwrap()
        .last_report
        .is_none());
    let Err(conflict) = materialize(
        &root,
        "chat",
        key,
        "import",
        CreateRoute::Import("different-native-id"),
        &workspace,
        || Ok(prepared(&workspace)),
    ) else {
        panic!("expected conflict")
    };
    assert_eq!(conflict.code, "idempotency_key_conflict");
}

#[test]
fn acp_unpublished_import_recovers_original_claim_after_crash() {
    let (_home, root, workspace) = fixture();
    let import = || {
        materialize(
            &root,
            "chat",
            "one-key",
            "import",
            CreateRoute::Import("existing-1"),
            &workspace,
            || Ok(prepared(&workspace)),
        )
    };
    let (first, replay) = import().unwrap();
    assert!(!replay);
    // Reproduce the on-disk cut after the native claim but before rename.
    let stage =
        taskfleet_core::runs_dir(&taskfleet_core::staging_dir(&root)).join(first.run_id.as_str());
    std::fs::rename(&first.root, &stage).unwrap();
    std::fs::remove_file(stage.join("manifest.json")).unwrap();
    let live = MaterializerLease::acquire(&root, first.run_id.as_str()).unwrap();
    let Err(pending) = import() else {
        panic!("live original owner must not be raced")
    };
    assert_eq!(pending.code, "conversation_reserved");
    drop(live);
    let (published, replay) = import().unwrap();
    assert_eq!(published.run_id, first.run_id);
    assert!(!replay);
    assert!(!stage.exists());
    let (_, candidate) = prepared(&workspace);
    let binding = acp::binding(&candidate, "existing-1").unwrap();
    taskfleet_core::conversation::verify_binding(&published, &binding).unwrap();
    assert!(import().unwrap().1);
}

#[test]
fn acp_same_key_contenders_reconcile_to_one_run() {
    let (_home, root, workspace) = fixture();
    let gate = Barrier::new(2);
    let import = || {
        materialize(
            &root,
            "chat",
            "one-key",
            "import",
            CreateRoute::Import("existing-1"),
            &workspace,
            || Ok(prepared(&workspace)),
        )
    };
    let (a, b) = std::thread::scope(|s| {
        let a = s.spawn(|| {
            gate.wait();
            import()
        });
        let b = s.spawn(|| {
            gate.wait();
            import()
        });
        (a.join().unwrap(), b.join().unwrap())
    });
    assert_eq!(
        [&a, &b]
            .into_iter()
            .filter(|r| matches!(r, Ok((_, false))))
            .count(),
        1
    );
    let (expected, replay) = import().unwrap();
    assert!(replay);
    for result in [a, b] {
        match result {
            Ok((paths, _)) => assert_eq!(expected.run_id, paths.run_id),
            Err(e) => assert_eq!(e.code, "conversation_reserved"),
        }
    }
}
