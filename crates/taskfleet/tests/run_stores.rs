//! The release gate exercises the router in disposable homes. The two
//! predecessor tests additionally run the actual 0.28.1 executable when
//! `TASKFLEET_TEST_PREDECESSOR` names the predecessor release artifact.
mod common;

use std::fs;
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
    // Emulate the future admission step, including the missing writer case.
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
    assert_eq!(version["version"], "0.28.1");
    assert_eq!(version["state_schema_version"], 3);
    Some(old)
}

#[test]
fn predecessor_routes_legacy_mutations_but_cannot_write_native_run_or_reclaim_key() {
    let dir = TestHome::new();
    let home = dir.path().canonicalize().unwrap();
    let Some(old) = predecessor(&home) else {
        return;
    };
    let legacy = ok(create(&old, &home, "legacy").output().unwrap());
    install_policy(&home, Some(&old));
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
        2
    );
}

#[test]
fn predecessor_key_races_and_unpublished_caller_retry_have_one_owner() {
    let dir = TestHome::new();
    let home = dir.path().canonicalize().unwrap();
    let Some(old) = predecessor(&home) else {
        return;
    };
    install_policy(&home, Some(&old));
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
