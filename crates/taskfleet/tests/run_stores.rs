//! The release gate exercises the router in disposable homes. To qualify a
//! predecessor edge, set `TASKFLEET_TEST_PREDECESSOR` to the real 0.28 artifact.
mod common;

use std::fs;
use std::os::unix::fs::PermissionsExt as _;
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};

use common::{create_private_dir_all, fixture_git_binary, write_private_file, TestHome};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};

const NATIVE: &str = env!("CARGO_BIN_EXE_taskfleet");
const STORE: &str = "formats/4";

fn cmd(exe: impl AsRef<Path>, home: &Path) -> Command {
    let mut cmd = Command::new(exe.as_ref());
    cmd.arg("--json")
        .env("TASKFLEET_HOME", home)
        .env("HOME", home)
        .env("GIT_BIN", fixture_git_binary())
        .env_remove("TMUX")
        .env_remove("TASKFLEET_TEST_SKIP_MATERIALIZE");
    #[cfg(target_os = "linux")]
    common::configure_linux_units(&mut cmd, home);
    cmd
}

fn ok(out: Output) -> Value {
    assert!(out.status.success(), "{out:?}");
    serde_json::from_slice::<Value>(&out.stdout).unwrap()["data"].clone()
}

fn error(out: Output, code: &str) {
    assert!(!out.status.success(), "{out:?}");
    assert_eq!(
        serde_json::from_slice::<Value>(&out.stderr).unwrap()["error"]["code"],
        code,
        "{out:?}"
    );
}

fn install_policy(home: &Path, old: Option<&Path>) {
    let root = home.join(STORE);
    create_private_dir_all(&root);
    // Inject a policy for routing/error fixtures that don't exercise activation.
    let (writer, sha256) = old.map_or_else(
        || (home.join("missing-writer"), "0".repeat(64)),
        |path| {
            (
                path.to_owned(),
                format!("{:x}", Sha256::digest(fs::read(path).unwrap())),
            )
        },
    );
    write_private_file(
        &root.join("continuation.json"),
        serde_json::to_vec(&json!({"legacy_writer": writer, "sha256": sha256})).unwrap(),
    );
}

fn create(exe: impl AsRef<Path>, home: &Path, key: &str) -> Command {
    let mut command = cmd(exe, home);
    command.args([
        "run",
        "create",
        "--kind",
        "spinoff",
        "--title",
        "Store fixture",
        "--skip-materialize",
        "--idempotency-key",
        key,
    ]);
    command
}

fn id(data: &Value) -> &str {
    data["run_id"].as_str().unwrap()
}

fn schema(path: &Path) -> Value {
    serde_json::from_slice::<Value>(&fs::read(path).unwrap()).unwrap()["schema_version"].clone()
}

#[cfg(target_os = "linux")]
fn init(home: &Path) -> Command {
    // Do not seed even a runtime stub: initialization also owns creating a
    // previously nonexistent logical home.
    let mut command = Command::new(NATIVE);
    command
        .env("TASKFLEET_HOME", home)
        .args(["run", "init-isolated", "--json"]);
    command
}

#[cfg(target_os = "linux")]
#[test]
fn empty_home_initializes_once_and_creates_only_in_isolated_store() {
    let dir = TestHome::new();
    let home = dir
        .path()
        .canonicalize()
        .unwrap()
        .join("new-parent/new-home");
    assert!(!home.exists());
    let result = ok(init(&home).output().unwrap());
    assert_eq!(result["already_initialized"], false);
    assert_eq!(result["recovered"], false);
    let active = &result["state_transition"]["active_policy"];
    assert_eq!(active["policy"], "isolated-4");
    assert_eq!(active["new_run_store"], "formats/4/records");
    assert_eq!(active["legacy_writer"], "unqualified");
    assert!(!home.join(STORE).join("continuation.json").exists());
    assert!(!home.join(".worker-admission-inhibited").exists());

    let created = ok(create(NATIVE, &home, "native").output().unwrap());
    assert_eq!(
        schema(
            &home
                .join(STORE)
                .join("records")
                .join(id(&created))
                .join("manifest.json")
        ),
        4
    );
    assert!(!home.join("runs").exists());
    let version = ok(cmd(NATIVE, &home).arg("version").output().unwrap());
    assert_eq!(&version["state_transition"]["active_policy"], active);
    let repeat = ok(init(&home).output().unwrap());
    assert_eq!(repeat["already_initialized"], true);
    assert_eq!(repeat["recovered"], false);
    assert_eq!(&repeat["state_transition"]["active_policy"], active);
}

#[cfg(target_os = "linux")]
#[test]
fn empty_home_policy_supports_same_policy_upgrade_and_recovery_without_a_predecessor() {
    let dir = TestHome::new();
    let home = dir.path().canonicalize().unwrap();
    ok(init(&home).output().unwrap());
    ok(create(NATIVE, &home, "native").output().unwrap());
    let upgrade = |recover: bool, program: &str| {
        let mut cmd = cmd(NATIVE, &home);
        cmd.args([
            "run",
            "upgrade-lock",
            "--allow-live-runs",
            "--target-state-schema",
            "4",
        ]);
        if recover {
            cmd.args(["--recover", "--confirm-quiescent"]);
        }
        cmd.args(["--", program]).output().unwrap()
    };
    error(upgrade(false, "/bin/false"), "upgrade_command_failed");
    let marker = home.join(".worker-admission-inhibited");
    let record = fs::read(&marker).unwrap();
    let mut invalid: Value = serde_json::from_slice(&record).unwrap();
    invalid.as_object_mut().unwrap().remove("continuation");
    write_private_file(&marker, serde_json::to_vec(&invalid).unwrap());
    error(upgrade(true, "/bin/true"), "upgrade_state_unverifiable");
    write_private_file(&marker, record);
    let recovered = ok(upgrade(true, "/bin/true"));
    assert_eq!(recovered["recovered"], true);
    assert_eq!(
        recovered["state_transition"]["active_policy"]["legacy_writer"],
        "unqualified"
    );
    assert_eq!(recovered["accepted_live_runs"].as_array().unwrap().len(), 1);
    assert!(!marker.exists());
    assert!(!home.join(STORE).join("continuation.json").exists());
}

#[cfg(target_os = "linux")]
#[test]
fn empty_home_initialization_refuses_legacy_records_and_unresolved_evidence() {
    let dir = TestHome::new();
    let root = dir.path().canonicalize().unwrap();
    let legacy = root.join("legacy");
    let run = ok(create(NATIVE, &legacy, "legacy").output().unwrap());
    let path = legacy.join("runs").join(id(&run)).join("events.jsonl");
    let events = fs::read(&path).unwrap();
    let denied = init(&legacy).output().unwrap();
    assert!(String::from_utf8_lossy(&denied.stderr).contains("staged run upgrade-lock"));
    error(denied, "upgrade_empty_home_required");
    assert_eq!(fs::read(path).unwrap(), events);
    assert!(!legacy.join(STORE).exists());
    assert!(!legacy.join(".worker-admission-inhibited").exists());

    for (i, evidence) in [
        ".creating/round-unknown.reported",
        ".creating/runs/01arz3ndektsv4rrffq69g5fav/.lock",
        "idempotency/reservation",
        "idempotency/materializers/01arz3ndektsv4rrffq69g5fav.lease",
        "abandoned-creations/unknown/abandoned.json",
    ]
    .into_iter()
    .enumerate()
    {
        let home = root.join(format!("evidence-{i}"));
        let evidence = home.join(evidence);
        fs::create_dir_all(evidence.parent().unwrap()).unwrap();
        fs::write(&evidence, b"evidence").unwrap();
        error(init(&home).output().unwrap(), "upgrade_empty_home_required");
        assert_eq!(fs::read(evidence).unwrap(), b"evidence");
        assert!(!home.join(STORE).exists());
        assert!(!home.join(".worker-admission-inhibited").exists());
    }

    let home = root.join("locked");
    fs::create_dir(&home).unwrap();
    let alias = root.join("alias");
    std::os::unix::fs::symlink(&home, &alias).unwrap();
    error(init(&alias).output().unwrap(), "invalid_home");
    assert_eq!(fs::read_dir(&home).unwrap().count(), 0);
    let lock = taskfleet_core::RunLock::acquire(&home.join(".worker-admission.lock")).unwrap();
    error(
        init(&home).args(["--wait-secs", "0"]).output().unwrap(),
        "admission_busy",
    );
    assert!(!home.join(STORE).exists());
    drop(lock);
    ok(init(&home).output().unwrap());
}

#[cfg(target_os = "linux")]
#[test]
fn empty_home_initialization_recovers_only_its_own_complete_policy() {
    let dir = TestHome::new();
    let home = dir.path().canonicalize().unwrap();
    let marker = home.join(".worker-admission-inhibited");
    // Crash before publication: the selected store doesn't exist. Neither
    // create nor the external activation gate can clear this marker.
    let pending = home.join(".formats-pending-fixture/4");
    create_private_dir_all(&pending);
    write_private_file(&marker, br#"{"init_isolated":1}"#);
    error(
        create(NATIVE, &home, "interrupted").output().unwrap(),
        "upgrade_inhibited",
    );
    error(
        cmd(NATIVE, &home)
            .args([
                "run",
                "upgrade-lock",
                "--recover",
                "--confirm-quiescent",
                "--",
                "/bin/true",
            ])
            .output()
            .unwrap(),
        "upgrade_recovery_policy_mismatch",
    );
    let result = ok(init(&home).output().unwrap());
    assert_eq!(result["recovered"], true);
    assert!(!home.join("runs").exists());
    assert!(!marker.exists());
    assert!(pending.is_dir());

    // Crash after rename: reuse exactly the policy that was published.
    let policy = home.join(STORE).join("policy.json");
    let original = fs::read(&policy).unwrap();
    write_private_file(&marker, br#"{"init_isolated":1}"#);
    let result = ok(init(&home).output().unwrap());
    assert_eq!(result["recovered"], true);
    assert_eq!(fs::read(&policy).unwrap(), original);
    assert!(!marker.exists());

    // Unrelated inhibition or partial publication is never self-healed.
    write_private_file(&marker, b"");
    error(init(&home).output().unwrap(), "upgrade_inhibited");
    assert!(marker.exists());
    write_private_file(&marker, br#"{"init_isolated":1}"#);
    for corrupted in [
        None,
        Some(br#"{"legacy":"unqualified","unexpected":true}"#.as_slice()),
    ] {
        if let Some(bytes) = corrupted {
            write_private_file(&policy, bytes);
        } else {
            fs::remove_file(&policy).unwrap();
        }
        error(init(&home).output().unwrap(), "run_store_unavailable");
        error(
            create(NATIVE, &home, "partial").output().unwrap(),
            "run_store_unavailable",
        );
        assert!(marker.exists());
        assert!(!home.join("runs").exists());
    }
}

#[test]
fn partitioned_commands_refuse_aliases_and_duplicate_owners() {
    let home = TestHome::new();
    let home = home.path().canonicalize().unwrap();
    install_policy(&home, None);
    let created = ok(create(NATIVE, &home, "native").output().unwrap());
    let id = id(&created);
    let root = home.join(STORE);
    let run = root.join("records").join(id);
    assert_eq!(schema(&run.join("manifest.json")), 4);
    assert!(!home.join("runs").join(id).exists());
    let shown = ok(cmd(NATIVE, &home)
        .args(["run", "show", &id[..20]])
        .output()
        .unwrap());
    assert_eq!(shown["manifest"]["run_id"], id);
    error(
        cmd(NATIVE, &root)
            .args(["run", "show", id])
            .output()
            .unwrap(),
        "run_store_unavailable",
    );
    fs::create_dir_all(home.join("runs").join(id)).unwrap();
    error(
        cmd(NATIVE, &home)
            .args(["run", "cancel", id])
            .output()
            .unwrap(),
        "ambiguous_run_store",
    );
    error(
        cmd(NATIVE, &home).args(["run", "list"]).output().unwrap(),
        "ambiguous_run_store",
    );
    fs::remove_dir_all(home.join("runs")).unwrap();
    std::os::unix::fs::symlink(root.join("records"), home.join("runs")).unwrap();
    error(
        cmd(NATIVE, &home)
            .args(["run", "cancel", id])
            .output()
            .unwrap(),
        "run_store_unavailable",
    );
}

#[test]
fn create_rechecks_layout_after_admission_wait() {
    let dir = TestHome::new();
    let home = dir.path().canonicalize().unwrap();
    let lock = taskfleet_core::RunLock::acquire(&home.join(".worker-admission.lock")).unwrap();
    let mut child = create(NATIVE, &home, "activation-race")
        .env("TASKFLEET_LOG", "info")
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
    // This log is emitted after routing, before the admission lock is taken.
    let log = home.join("logs/taskfleet.log.jsonl");
    while !fs::read_to_string(&log).is_ok_and(|text| text.contains("command dispatched")) {
        if std::time::Instant::now() >= deadline {
            let _ = child.kill();
            panic!(
                "create did not reach admission: {:?}",
                child.wait_with_output().unwrap()
            );
        }
        std::thread::sleep(std::time::Duration::from_millis(10));
    }
    install_policy(&home, None);
    drop(lock);
    error(child.wait_with_output().unwrap(), "run_store_changed");
    assert!(!home.join("runs").exists());
    let out = ok(create(NATIVE, &home, "activation-race").output().unwrap());
    assert!(home.join(STORE).join("records").join(id(&out)).is_dir());
}

fn predecessor(home: &Path) -> Option<PathBuf> {
    let old = PathBuf::from(std::env::var_os("TASKFLEET_TEST_PREDECESSOR")?)
        .canonicalize()
        .unwrap();
    let version = ok(cmd(&old, home).arg("version").output().unwrap());
    assert!(matches!(
        version["version"].as_str(),
        Some("0.28.0" | "0.28.1")
    ));
    assert_eq!(version["state_schema_version"], 3);
    Some(old)
}

fn staged_gate(home: &Path, old: &Path) -> Command {
    let mut gate = cmd(NATIVE, home);
    gate.args(["run", "upgrade-lock", "--legacy-predecessor"])
        .arg(old)
        .arg("--predecessor-sha256")
        .arg(format!("{:x}", Sha256::digest(fs::read(old).unwrap())));
    gate
}

#[cfg(target_os = "linux")]
#[test]
fn later_predecessor_work_stays_separate_until_explicit_enrollment() {
    let dir = TestHome::new();
    let home = dir.path().canonicalize().unwrap();
    let Some(old) = predecessor(&home) else {
        return;
    };
    ok(init(&home).output().unwrap());
    let isolated = ok(create(NATIVE, &home, "native").output().unwrap());
    let legacy = ok(create(&old, &home, "legacy").output().unwrap());
    let legacy_id = id(&legacy);
    let legacy_path = home.join("runs").join(legacy_id);
    assert_eq!(schema(&legacy_path.join("manifest.json")), 3);
    let events = fs::read(legacy_path.join("events.jsonl")).unwrap();
    let listed = cmd(NATIVE, &home).args(["run", "list"]).output().unwrap();
    assert!(listed.status.success(), "{listed:?}");
    let listed: Value = serde_json::from_slice(&listed.stdout).unwrap();
    assert_eq!(listed["data"]["runs"].as_array().unwrap().len(), 2);
    assert!(listed["warnings"].as_array().unwrap().iter().any(|w| {
        w.as_str()
            .is_some_and(|s| s.contains(legacy_id) && s.contains("unqualified"))
    }));
    error(
        cmd(NATIVE, &home)
            .args(["run", "cancel", legacy_id])
            .output()
            .unwrap(),
        "legacy_writer_unqualified",
    );
    error(
        create(NATIVE, &home, "legacy").output().unwrap(),
        "legacy_writer_unqualified",
    );
    assert_eq!(fs::read(legacy_path.join("events.jsonl")).unwrap(), events);
    assert!(!home.join(STORE).join("records").join(legacy_id).exists());
    assert_eq!(
        ok(init(&home).output().unwrap())["already_initialized"],
        true
    );
    error(
        cmd(NATIVE, &home)
            .args(["run", "upgrade-lock", "--", "/bin/true"])
            .output()
            .unwrap(),
        "upgrade_empty_home_required",
    );
    assert!(!home.join(".worker-admission-inhibited").exists());

    let activation = ok(staged_gate(&home, &old)
        .args([
            "--allow-live-runs",
            "--target-state-schema",
            "4",
            "--",
            "/bin/true",
        ])
        .output()
        .unwrap());
    assert_eq!(
        activation["state_transition"]["active_policy"]["legacy_writer"],
        "retained-predecessor"
    );
    assert_eq!(
        id(&ok(create(NATIVE, &home, "legacy").output().unwrap())),
        legacy_id
    );
    ok(cmd(NATIVE, &home)
        .args(["run", "cancel", legacy_id])
        .output()
        .unwrap());
    assert_eq!(schema(&legacy_path.join("manifest.json")), 3);
    assert_eq!(
        schema(
            &home
                .join(STORE)
                .join("records")
                .join(id(&isolated))
                .join("manifest.json")
        ),
        4
    );
}

#[cfg(target_os = "linux")]
#[test]
fn telemetry_waiting_on_stdin_cannot_write_late_legacy_work() {
    let dir = TestHome::new();
    let home = dir.path().canonicalize().unwrap();
    let Some(old) = predecessor(&home) else {
        return;
    };
    let mut child = cmd(NATIVE, &home)
        .args(["node", "telemetry", "update", "--input-file", "-"])
        .env("TASKFLEET_LOG", "info")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let log = home.join("logs/taskfleet.log.jsonl");
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
    while !fs::read_to_string(&log).is_ok_and(|text| text.contains("Telemetry")) {
        if std::time::Instant::now() >= deadline {
            let _ = child.kill();
            panic!(
                "telemetry did not reach stdin: {:?}",
                child.wait_with_output().unwrap()
            );
        }
        std::thread::sleep(std::time::Duration::from_millis(10));
    }
    ok(init(&home).output().unwrap());
    let legacy = ok(create(&old, &home, "late-telemetry").output().unwrap());
    let run_id = id(&legacy);
    let payload = home.join("node.json");
    write_private_file(&payload, br#"{"kind":"spinoff"}"#);
    ok(cmd(&old, &home)
        .args([
            "event",
            "create",
            run_id,
            "--kind",
            "node.created",
            "--node-id",
            "n-0001",
            "--from-file",
        ])
        .arg(&payload)
        .output()
        .unwrap());
    serde_json::to_writer(
        child.stdin.take().unwrap(),
        &json!({
            "schema_version": 1,
            "protocol_version": 1,
            "run_id": run_id,
            "node_id": "n-0001",
            "attempt": 0,
            "state": "agent_active"
        }),
    )
    .unwrap();
    error(child.wait_with_output().unwrap(), "run_store_changed");
}

#[test]
fn predecessor_routes_legacy_mutations_but_cannot_write_native_run_or_reclaim_key() {
    let dir = TestHome::new();
    let home = dir.path().canonicalize().unwrap();
    let Some(old) = predecessor(&home) else {
        return;
    };
    let legacy = ok(create(&old, &home, "legacy").output().unwrap());
    error(
        staged_gate(&home, &old)
            .args([
                "--allow-live-runs",
                "--target-state-schema",
                "3",
                "--",
                "/bin/true",
            ])
            .output()
            .unwrap(),
        "upgrade_state_schema_incompatible",
    );
    assert!(!home.join(STORE).exists());
    assert!(!home.join(".worker-admission-inhibited").exists());
    let activation = ok(staged_gate(&home, &old)
        .args([
            "--allow-live-runs",
            "--target-state-schema",
            "4",
            "--",
            "/bin/true",
        ])
        .output()
        .unwrap());
    assert_eq!(
        activation["accepted_live_runs"][0]["state_schemas"],
        json!([3])
    );
    assert_eq!(
        activation["state_transition"]["new_run_store"],
        "formats/4/records"
    );
    let replay = ok(create(NATIVE, &home, "legacy").output().unwrap());
    assert_eq!(id(&replay), id(&legacy));
    assert_eq!(replay["idempotent_replay"], true);

    let isolated = ok(create(NATIVE, &home, "isolated").output().unwrap());
    let root = home.join(STORE);
    let path = root.join("records").join(id(&isolated));
    let events = fs::read(path.join("events.jsonl")).unwrap();
    for selected_home in [&home, &root] {
        let denied = cmd(&old, selected_home)
            .args(["run", "cancel", id(&isolated)])
            .output()
            .unwrap();
        assert!(!denied.status.success(), "{denied:?}");
        assert_eq!(fs::read(path.join("events.jsonl")).unwrap(), events);
    }
    error(
        create(&old, &home, "isolated").output().unwrap(),
        "idempotency_record_unsupported",
    );
    let upgraded = ok(cmd(NATIVE, &home)
        .args([
            "run",
            "upgrade-lock",
            "--allow-live-runs",
            "--target-state-schema",
            "4",
            "--",
            "/bin/true",
        ])
        .output()
        .unwrap());
    assert_eq!(upgraded["accepted_live_runs"].as_array().unwrap().len(), 2);
    assert_eq!(upgraded["checked_runs"], 2);
    let list = ok(cmd(NATIVE, &home).args(["run", "list"]).output().unwrap());
    assert_eq!(list["runs"].as_array().unwrap().len(), 2);
    // A replacement PATH version cannot claim either record.
    let old_dir = old.parent().unwrap();
    ok(cmd(NATIVE, &home)
        .env("PATH", old_dir)
        .args(["run", "cancel", id(&legacy)])
        .output()
        .unwrap());
    assert_eq!(
        schema(&home.join("runs").join(id(&legacy)).join("manifest.json")),
        3
    );
    ok(cmd(NATIVE, &home)
        .args(["run", "cancel", id(&isolated)])
        .output()
        .unwrap());
    assert_eq!(schema(&path.join("manifest.json")), 4);
    let wait = ok(cmd(NATIVE, &home)
        .args([
            "run",
            "wait",
            id(&isolated),
            id(&legacy),
            "--terminal",
            "--timeout",
            "1s",
        ])
        .output()
        .unwrap());
    assert_eq!(wait["runs"].as_array().unwrap().len(), 2);
    // Start the retained personal CLI again after the bundled selector is
    // already active. A fresh router process finds those late writes too.
    let late = ok(create(&old, &home, "late").output().unwrap());
    let late = ok(cmd(NATIVE, &home)
        .args(["run", "show", id(&late)])
        .output()
        .unwrap());
    assert_eq!(late["manifest"]["schema_version"], 3);

    install_policy(&home, None);
    error(
        cmd(NATIVE, &home)
            .args(["run", "cancel", id(&legacy)])
            .output()
            .unwrap(),
        "legacy_writer_unavailable",
    );
    assert_eq!(
        ok(cmd(NATIVE, &home).args(["run", "list"]).output().unwrap())["runs"]
            .as_array()
            .unwrap()
            .len(),
        3
    );
}

#[test]
fn predecessor_staging_requires_proof_and_failed_activation_recovers_in_place() {
    let dir = TestHome::new();
    let home = dir.path().canonicalize().unwrap();
    let Some(old) = predecessor(&home) else {
        return;
    };
    let created = ok(create(&old, &home, "interrupted").output().unwrap());
    let run = id(&created);
    // Reconstruct the last pre-publication state with the actual predecessor's
    // projection/event bytes and key, not a schema-4 fixture restamped to 3.
    let staged = home.join(".creating/runs").join(run);
    fs::create_dir_all(staged.parent().unwrap()).unwrap();
    fs::rename(home.join("runs").join(run), &staged).unwrap();
    let events = fs::read(staged.join("events.jsonl")).unwrap();
    let reservation = fs::read_dir(home.join("idempotency"))
        .unwrap()
        .map(|entry| entry.unwrap().path())
        .find(|path| path.is_file() && path.extension().is_none())
        .expect("0.28.x created a keyed reservation");
    let reserved = fs::read(&reservation).unwrap();
    let marker = home.join(".worker-admission-inhibited");
    for exe in [&old, Path::new(NATIVE)] {
        let mut gate = if exe == old {
            cmd(exe, &home)
        } else {
            staged_gate(&home, &old)
        };
        if exe == old {
            gate.args(["run", "upgrade-lock"]);
        }
        error(
            gate.args(["--", "/bin/true"]).output().unwrap(),
            "upgrade_state_unverifiable",
        );
    }
    let pid = staged.join("supervisor.pid");
    fs::write(&pid, b"unreadable\n").unwrap();
    error(
        staged_gate(&home, &old)
            .args(["--abandon-stale-creations", "--", "/bin/true"])
            .output()
            .unwrap(),
        "upgrade_state_unverifiable",
    );
    assert_eq!(fs::read(staged.join("events.jsonl")).unwrap(), events);
    assert!(!marker.exists() && !home.join(STORE).exists());
    fs::remove_file(pid).unwrap();

    error(
        staged_gate(&home, &old)
            .args(["--abandon-stale-creations", "--", "/bin/false"])
            .output()
            .unwrap(),
        "upgrade_command_failed",
    );
    assert!(marker.is_file() && home.join(STORE).is_dir() && !staged.exists());
    assert_eq!(
        fs::metadata(&marker).unwrap().permissions().mode() & 0o7777,
        0o600
    );
    let old_activation = home.join("old-gate-ran");
    error(
        cmd(&old, &home)
            .args([
                "run",
                "upgrade-lock",
                "--recover",
                "--confirm-quiescent",
                "--",
                "/usr/bin/touch",
            ])
            .arg(&old_activation)
            .output()
            .unwrap(),
        "upgrade_state_unverifiable",
    );
    assert!(marker.is_file() && !old_activation.exists());
    let archived = home.join("abandoned-creations").join(run);
    assert_eq!(fs::read(archived.join("run/events.jsonl")).unwrap(), events);
    assert_eq!(schema(&archived.join("run/manifest.json")), 3);
    assert_eq!(fs::read(reservation).unwrap(), reserved);
    let receipts: Vec<_> = fs::read_dir(home.join("upgrade-receipts"))
        .unwrap()
        .collect();
    assert_eq!(receipts.len(), 1);
    let receipt: Value = serde_json::from_slice(
        &fs::read(receipts.into_iter().next().unwrap().unwrap().path()).unwrap(),
    )
    .unwrap();
    assert_eq!(receipt["outcome"], "failed");
    assert_eq!(receipt["abandoned_creations"][0]["creation_id"], run);
    error(
        create(&old, &home, "inhibited-old").output().unwrap(),
        "upgrade_inhibited",
    );
    error(
        create(NATIVE, &home, "inhibited-new").output().unwrap(),
        "upgrade_inhibited",
    );
    ok(staged_gate(&home, &old)
        .args(["--recover", "--confirm-quiescent", "--", "/bin/true"])
        .output()
        .unwrap());
    assert!(!marker.exists());
    let native = ok(create(NATIVE, &home, "new-after-recovery")
        .output()
        .unwrap());
    let native_staged = home.join(STORE).join(".stage/records").join(id(&native));
    fs::rename(
        home.join(STORE).join("records").join(id(&native)),
        &native_staged,
    )
    .unwrap();
    let data = ok(cmd(NATIVE, &home)
        .args([
            "run",
            "upgrade-lock",
            "--abandon-stale-creations",
            "--",
            "/bin/true",
        ])
        .output()
        .unwrap());
    assert_eq!(data["abandoned_creations"][0]["creation_id"], id(&native));
    assert_eq!(
        schema(
            &home
                .join(STORE)
                .join("abandoned")
                .join(id(&native))
                .join("run/manifest.json")
        ),
        4
    );
}

#[test]
fn activation_stays_inhibited_when_a_live_launcher_loses_its_writer() {
    let dir = TestHome::new();
    let home = dir.path().canonicalize().unwrap();
    let Some(old) = predecessor(&home) else {
        return;
    };
    let legacy = ok(create(&old, &home, "live-launcher").output().unwrap());
    let launcher_writer = home.join("launcher-writer");
    fs::copy(&old, &launcher_writer).unwrap();
    fs::write(
        home.join("runs")
            .join(id(&legacy))
            .join("candidate-launch-0.sh"),
        format!(
            "'{}' 'worker-handshake' '--path' 'fixture'\n",
            launcher_writer.display()
        ),
    )
    .unwrap();
    error(
        staged_gate(&home, &old)
            .args([
                "--allow-live-runs",
                "--target-state-schema",
                "4",
                "--",
                "/bin/cp",
                NATIVE,
            ])
            .arg(&launcher_writer)
            .output()
            .unwrap(),
        "upgrade_predecessor_unavailable",
    );
    assert!(home.join(".worker-admission-inhibited").is_file());
    assert!(home.join(STORE).is_dir());
    error(
        create(&old, &home, "before-recovery").output().unwrap(),
        "upgrade_inhibited",
    );
    let recover = || {
        let mut recovery = staged_gate(&home, &old);
        recovery.args([
            "--recover",
            "--confirm-quiescent",
            "--allow-live-runs",
            "--target-state-schema",
            "4",
            "--",
        ]);
        recovery
    };
    error(
        recover().arg("/bin/true").output().unwrap(),
        "upgrade_predecessor_unavailable",
    );
    assert!(home.join(".worker-admission-inhibited").is_file());
    ok(recover()
        .arg("/bin/cp")
        .arg(&old)
        .arg(&launcher_writer)
        .output()
        .unwrap());
    assert!(!home.join(".worker-admission-inhibited").exists());
}

#[test]
fn activation_refuses_unpartitioned_four_even_when_terminal() {
    let dir = TestHome::new();
    let home = dir.path().canonicalize().unwrap();
    let Some(old) = predecessor(&home) else {
        return;
    };
    error(
        cmd(NATIVE, &home)
            .args(["run", "upgrade-lock", "--legacy-predecessor"])
            .arg(home.join("missing-predecessor"))
            .args(["--predecessor-sha256", &"0".repeat(64), "--", "/bin/true"])
            .output()
            .unwrap(),
        "legacy_writer_unavailable",
    );
    let native = ok(create(NATIVE, &home, "unpartitioned").output().unwrap());
    ok(cmd(NATIVE, &home)
        .args(["run", "cancel", id(&native)])
        .output()
        .unwrap());
    error(
        staged_gate(&home, &old)
            .args(["--", "/bin/true"])
            .output()
            .unwrap(),
        "upgrade_state_schema_incompatible",
    );
    assert!(!home.join(STORE).exists());
    assert!(!home.join(".worker-admission-inhibited").exists());
}

#[test]
fn predecessor_key_races_and_unpublished_caller_retry_have_one_owner() {
    let dir = TestHome::new();
    let home = dir.path().canonicalize().unwrap();
    let Some(old) = predecessor(&home) else {
        return;
    };
    // The legacy caller preflight requires private directories even when
    // its ordinary creator ran with a permissive test-process umask first.
    create_private_dir_all(&home.join(".creating/runs"));
    create_private_dir_all(&home.join("runs"));
    ok(staged_gate(&home, &old)
        .args(["--", "/bin/true"])
        .output()
        .unwrap());
    let workspace = common::private_tempdir();
    let workspace_path = workspace.path().canonicalize().unwrap();
    let repo = workspace_path.join("repo");
    fs::create_dir(&repo).unwrap();
    let git = |args: &[&str]| {
        let out = Command::new(fixture_git_binary())
            .current_dir(&repo)
            .args(args)
            .output()
            .unwrap();
        assert!(out.status.success(), "{out:?}");
        String::from_utf8(out.stdout).unwrap()
    };
    git(&["init", "-qb", "main"]);
    git(&[
        "-c",
        "user.name=Test",
        "-c",
        "user.email=test@example.invalid",
        "commit",
        "--allow-empty",
        "-qm",
        "initial",
    ]);
    let caller = |exe: &Path, key: &str| {
        let mut cmd = cmd(exe, &home);
        cmd.args([
            "run",
            "create",
            "--kind",
            "spinoff",
            "--title",
            "Store caller fixture",
            "--agent-owner",
            "caller",
            "--source-repo",
        ])
        .arg(&repo)
        .args([
            "--source-branch",
            "main",
            "--task",
            "Caller fixture",
            "--idempotency-key",
            key,
        ]);
        cmd
    };
    let race = |mut previous: Command, mut next: Command| {
        let old_child = previous
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        let data = ok(next.output().unwrap());
        let old_result = old_child.wait_with_output().unwrap();
        if old_result.status.success() {
            assert_eq!(id(&ok(old_result)), id(&data));
        } else {
            error(old_result, "idempotency_record_unsupported");
        }
        data
    };
    race(create(&old, &home, "race"), create(NATIVE, &home, "race"));
    race(caller(&old, "race"), caller(Path::new(NATIVE), "race"));
    assert_eq!(
        git(&["worktree", "list", "--porcelain"])
            .matches("worktree ")
            .count(),
        2
    );

    let crashed = caller(Path::new(NATIVE), "interrupted")
        .env("TASKFLEET_TEST_CALLER_CRASH_AT", "staged")
        .output()
        .unwrap();
    assert!(!crashed.status.success(), "{crashed:?}");
    let staged = home.join(STORE).join(".stage/records");
    let dirs = fs::read_dir(&staged)
        .unwrap()
        .collect::<Result<Vec<_>, _>>()
        .unwrap();
    assert_eq!(dirs.len(), 1);
    let staged_id = dirs[0].file_name();
    let before = fs::read(dirs[0].path().join("events.jsonl")).unwrap();
    error(
        caller(&old, "interrupted").output().unwrap(),
        "idempotency_record_unsupported",
    );
    assert_eq!(
        fs::read(dirs[0].path().join("events.jsonl")).unwrap(),
        before
    );
    let recovered = ok(caller(Path::new(NATIVE), "interrupted").output().unwrap());
    assert_eq!(id(&recovered), staged_id.to_str().unwrap());
    assert_eq!(
        git(&["worktree", "list", "--porcelain"])
            .matches("worktree ")
            .count(),
        3
    );
    let listed = ok(cmd(NATIVE, &home).args(["run", "list"]).output().unwrap());
    assert_eq!(listed["runs"].as_array().unwrap().len(), 3);
}
