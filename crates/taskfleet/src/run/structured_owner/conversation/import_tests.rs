use std::sync::Barrier;

use super::*;

fn fixture() -> (tempfile::TempDir, std::path::PathBuf, BorrowedWorkspace) {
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
fn acp_adoption_concurrent_writers_and_retry_before_product_switch() {
    let (_home, root, workspace) = fixture();
    let import = |key| {
        materialize(
            &root,
            "chat",
            key,
            "import",
            Some("existing-1"),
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
        Some("existing-1"),
        &workspace,
        || panic!("retry may not start a new load"),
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
    let Err(conflict) = materialize(
        &root,
        "chat",
        key,
        "import",
        Some("different-native-id"),
        &workspace,
        || panic!("conflict may not prepare"),
    ) else {
        panic!("expected conflict")
    };
    assert_eq!(conflict.code, "idempotency_key_conflict");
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
            Some("existing-1"),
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
