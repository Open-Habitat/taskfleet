//! End-to-end continuation chain with real materialized processes in an
//! isolated `TASKFLEET_HOME` and a disposable Git repository.

use std::os::unix::fs::PermissionsExt as _;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use serde_json::{json, Value};
use tempfile::TempDir;

mod common;
use common::{NativeSpawnTools, TestHome};

fn executable(path: &Path, body: &str) {
    std::fs::write(path, body).unwrap();
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o755)).unwrap();
}

fn run_ok(command: &mut Command) -> Value {
    let output = command.output().unwrap();
    assert!(
        output.status.success(),
        "stderr={}",
        String::from_utf8_lossy(&output.stderr)
    );
    serde_json::from_slice(&output.stdout).unwrap()
}

fn git(repo: &Path, args: &[&str]) -> String {
    let output = Command::new("git")
        .current_dir(repo)
        .args(args)
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "git {args:?}: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    String::from_utf8(output.stdout).unwrap().trim().to_string()
}

fn commit(repo: &Path, file: &str, body: &str) {
    std::fs::write(repo.join(file), body).unwrap();
    git(repo, &["add", "-A"]);
    git(
        repo,
        &[
            "-c",
            "user.name=Fixture",
            "-c",
            "user.email=fixture@example.invalid",
            "commit",
            "-qm",
            file,
        ],
    );
}

fn commit_amend(repo: &Path, file: &str, body: &str) {
    std::fs::write(repo.join(file), body).unwrap();
    git(repo, &["add", "-A"]);
    git(
        repo,
        &[
            "-c",
            "user.name=Fixture",
            "-c",
            "user.email=fixture@example.invalid",
            "commit",
            "--amend",
            "-qm",
            "rewritten by successor",
        ],
    );
}

fn wait_event(path: &Path, kind: &str) {
    let deadline = Instant::now() + Duration::from_secs(30);
    while Instant::now() < deadline {
        if std::fs::read_to_string(path)
            .unwrap_or_default()
            .lines()
            .filter_map(|line| serde_json::from_str::<Value>(line).ok())
            .any(|event| event["kind"] == kind)
        {
            return;
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    panic!(
        "timed out waiting for {kind}: {}",
        std::fs::read_to_string(path).unwrap_or_default()
    );
}

fn bin(home: &Path) -> Command {
    let mut command = Command::new(env!("CARGO_BIN_EXE_taskfleet"));
    command
        .env("TASKFLEET_HOME", home)
        .env("HOME", home)
        .env_remove("TMUX")
        .args(["--output", "json"]);
    command
}

fn show(home: &Path, run_id: &str) -> Value {
    run_ok(bin(home).args(["run", "show", run_id]))["data"].clone()
}

fn list_row(home: &Path, run_id: &str) -> Value {
    let listed = run_ok(bin(home).args(["run", "list"]));
    listed["data"]["runs"]
        .as_array()
        .unwrap()
        .iter()
        .find(|row| row["run_id"] == run_id)
        .cloned()
        .unwrap()
}

fn wait_run(home: &Path, run_id: &str) -> Value {
    run_ok(bin(home).args(["run", "wait", run_id, "--timeout", "30s"]))["data"]["runs"][0].clone()
}

fn node_field(home: &Path, run_id: &str, field: &str) -> Value {
    run_ok(bin(home).args(["node", "show", run_id, "n-0001"]))["data"][field].clone()
}

fn pid_alive(pid: i32) -> bool {
    // SAFETY: signal 0 only probes existence for a positive pid.
    unsafe { libc::kill(pid, 0) == 0 }
}

fn wait_pid_gone(pid: i32) {
    let deadline = Instant::now() + Duration::from_secs(10);
    while Instant::now() < deadline {
        if !pid_alive(pid) {
            return;
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    panic!("worker pid {pid} still alive");
}

fn worker_profile(dir: &Path, name: &str, marker: &Path, wait_for_marker: bool) -> String {
    let script = dir.join(format!("{name}.sh"));
    let body = if wait_for_marker {
        format!(
            "#!/bin/sh\nwhile [ ! -f '{}' ]; do /bin/sleep 0.05; done\nexit 0\n",
            marker.display()
        )
    } else {
        "#!/bin/sh\nexec /bin/sleep 120\n".to_string()
    };
    executable(&script, &body);
    format!(
        "[profiles.{name}]\ndescription=\"{name}\"\ncapability=\"fast\"\nresidency=\"local\"\nagents=[{{harness=\"pi\",command=[\"{}\"],telemetry=\"worker-v1\"}}]\n",
        script.display()
    )
}

#[test]
fn continuation_chain_handover_refusal_race_and_discard() {
    let home = TestHome::new();
    let scratch = TempDir::new().unwrap();
    let tools = NativeSpawnTools::new();
    git(tools.repo_path(), &["config", "user.name", "Fixture"]);
    git(
        tools.repo_path(),
        &["config", "user.email", "fixture@example.invalid"],
    );

    let marker1 = scratch.path().join("one.stop");
    let marker3 = scratch.path().join("three.stop");
    let mut config = String::new();
    config.push_str(&worker_profile(scratch.path(), "one", &marker1, true));
    config.push_str(&worker_profile(
        scratch.path(),
        "two",
        &scratch.path().join("unused-two"),
        false,
    ));
    config.push_str(&worker_profile(scratch.path(), "three", &marker3, true));
    config.push_str("[profile]\ndefault=\"one\"\n");
    std::fs::write(home.path().join("config.toml"), config).unwrap();

    let worktree1 = tools.worktree("run-one");
    let mut cmd_one = bin(home.path());
    tools.configure(&mut cmd_one, &worktree1, "headless");
    let created1 = run_ok(cmd_one.args([
        "run",
        "create",
        "--kind",
        "spinoff",
        "--title",
        "continuation fixture",
        "--profile",
        "one",
        "--headless",
        "--source-repo",
        tools.repo_path().to_str().unwrap(),
        "--source-branch",
        "main",
        "--task",
        "ORIGINAL BRIEF FOR CHAIN",
    ]));
    let run1 = created1["data"]["run_id"].as_str().unwrap().to_string();
    let events1 = home.path().join("runs").join(&run1).join("events.jsonl");
    wait_event(&events1, "supervisor.started");

    // Refuses while the old worker is alive.
    let worktree2 = tools.worktree("run-two");
    let mut refused_cmd = bin(home.path());
    tools.configure(&mut refused_cmd, &worktree2, "headless");
    let refused = refused_cmd
        .args([
            "run",
            "create",
            "--continue-from",
            &run1,
            "--profile",
            "two",
            "--headless",
        ])
        .output()
        .unwrap();
    assert!(!refused.status.success());
    let refused_err: Value = serde_json::from_slice(&refused.stderr).unwrap();
    assert_eq!(refused_err["error"]["code"], "predecessor_alive");

    // Old worker commits one change and ends with a handoff report.
    commit(&worktree1, "one.txt", "from worker one\n");
    std::fs::write(worktree1.join("leftover.txt"), "uncommitted leftover\n").unwrap();
    let report1 = scratch.path().join("report-one.json");
    std::fs::write(
        &report1,
        serde_json::to_vec(&json!({
            "success": true,
            "outcome": "handed-over",
            "summary": "handed over after one piece",
            "handoff_message": "MESSAGE-FROM-ONE: finish the chain carefully."
        }))
        .unwrap(),
    )
    .unwrap();
    run_ok(bin(home.path()).args([
        "node",
        "report",
        &run1,
        "n-0001",
        "--from-file",
        report1.to_str().unwrap(),
    ]));
    let outcome1 = wait_run(home.path(), &run1);
    assert_eq!(outcome1["status"], "handed-over");
    run_ok(bin(home.path()).args(["run", "wait", &run1, "--fail-on-error", "--timeout", "10s"]));
    wait_event(&events1, "supervisor.exited");
    assert_eq!(show(home.path(), &run1)["status"], "handed-over");
    assert_eq!(list_row(home.path(), &run1)["status"], "handed-over");
    let listed = run_ok(bin(home.path()).args(["run", "list", "--status", "handed-over"]));
    assert!(listed["data"]["runs"]
        .as_array()
        .unwrap()
        .iter()
        .any(|row| row["run_id"] == run1));
    let raw_manifest: Value = serde_json::from_slice(
        &std::fs::read(home.path().join("runs").join(&run1).join("manifest.json")).unwrap(),
    )
    .unwrap();
    // State format 5 keeps the old terminal word for older readers.
    assert_eq!(raw_manifest["status"], "done");
    assert!(worktree1.is_dir());
    assert_ne!(git(tools.repo_path(), &["branch", "--list", "wt/*"]), "");

    // Let the old worker exit cleanly, then create its successor.
    std::fs::write(&marker1, b"").unwrap();
    wait_event(&events1, "worker.exited");

    let mut cmd_two = bin(home.path());
    tools.configure(&mut cmd_two, &worktree2, "headless");
    let created2 = run_ok(cmd_two.args([
        "run",
        "create",
        "--continue-from",
        &run1,
        "--profile",
        "two",
        "--headless",
        "--task",
        "PARENT-NOTE-FOR-TWO",
    ]));
    let run2 = created2["data"]["run_id"].as_str().unwrap().to_string();
    assert_eq!(created2["data"]["predecessor_run_id"], run1);
    assert_eq!(created2["data"]["kind"], "spinoff");
    assert!(created2["data"]["branch"].as_str().unwrap().contains("wt/"));
    assert_ne!(worktree2, worktree1);
    assert!(
        !worktree2.join("leftover.txt").exists(),
        "nothing copied silently"
    );

    let brief2 =
        std::fs::read_to_string(home.path().join("runs").join(&run2).join("prompt.md")).unwrap();
    assert!(brief2.contains("ORIGINAL BRIEF FOR CHAIN"));
    assert!(brief2.contains("MESSAGE-FROM-ONE: finish the chain carefully."));
    assert!(brief2.contains("Commits on the old branch (oldest first)"));
    assert!(brief2.contains("one.txt"));
    assert!(brief2.contains("PARENT-NOTE-FOR-TWO"));
    assert!(brief2.contains("leftover.txt"));
    assert!(brief2.contains("nothing was copied") || brief2.contains("Nothing was copied"));
    assert!(brief2.contains("facts win over the handoff message"));
    assert!(brief2.contains(&format!("run `{run2}`")));
    assert!(brief2.contains("pi-session.original.jsonl"));
    assert!(!brief2.contains("events.jsonl"));
    assert!(brief2.contains("tail -n 50"));
    assert!(brief2.contains("grep -n -i"));
    assert!(brief2.contains(" | cut -c1-300"));
    assert_eq!(show(home.path(), &run1)["successor_run_id"], run2);
    assert_eq!(show(home.path(), &run2)["predecessor_run_id"], run1);

    // The second worker is killed with uncommitted work.
    let worktree2_actual = show(home.path(), &run2)["worktree_path"]
        .as_str()
        .unwrap()
        .to_string();
    let path2 = PathBuf::from(&worktree2_actual);
    std::fs::write(path2.join("dirty.txt"), "uncommitted work in second\n").unwrap();
    let pid2 = node_field(home.path(), &run2, "agent_pid")
        .as_i64()
        .unwrap() as i32;
    // SAFETY: this is the exact worker pid recorded by the isolated fixture.
    unsafe { libc::kill(pid2, libc::SIGKILL) };
    wait_pid_gone(pid2);
    let outcome2 = wait_run(home.path(), &run2);
    assert_eq!(outcome2["status"], "failed");
    let events2 = home.path().join("runs").join(&run2).join("events.jsonl");
    wait_event(&events2, "supervisor.exited");
    assert!(path2.join("dirty.txt").exists());

    // Same command twice at once: both return one successor.
    let worktree3 = tools.worktree("run-three");
    let mut cmd_a = bin(home.path());
    tools.configure(&mut cmd_a, &worktree3, "headless");
    let mut cmd_b = bin(home.path());
    tools.configure(&mut cmd_b, &worktree3, "headless");
    let args = [
        "run",
        "create",
        "--continue-from",
        &run2,
        "--profile",
        "three",
        "--headless",
    ];
    let child_a = cmd_a
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let child_b = cmd_b
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let out_a = child_a.wait_with_output().unwrap();
    let out_b = child_b.wait_with_output().unwrap();
    assert!(
        out_a.status.success(),
        "a stderr={}",
        String::from_utf8_lossy(&out_a.stderr)
    );
    assert!(
        out_b.status.success(),
        "b stderr={}",
        String::from_utf8_lossy(&out_b.stderr)
    );
    let a: Value = serde_json::from_slice(&out_a.stdout).unwrap();
    let b: Value = serde_json::from_slice(&out_b.stdout).unwrap();
    let run3 = a["data"]["run_id"].as_str().unwrap().to_string();
    assert_eq!(run3, b["data"]["run_id"].as_str().unwrap());
    assert_eq!(a["data"]["predecessor_run_id"], run2);
    assert_eq!(show(home.path(), &run2)["successor_run_id"], run3);
    assert_eq!(show(home.path(), &run3)["predecessor_run_id"], run2);

    let worktree3_actual = show(home.path(), &run3)["worktree_path"]
        .as_str()
        .unwrap()
        .to_string();
    let path3 = PathBuf::from(&worktree3_actual);
    let brief3 =
        std::fs::read_to_string(home.path().join("runs").join(&run3).join("prompt.md")).unwrap();
    assert!(brief3.contains("ORIGINAL BRIEF FOR CHAIN"));
    assert!(brief3.contains("PARENT-NOTE-FOR-TWO"));
    assert_eq!(brief3.matches("Successor of run").count(), 1);
    assert!(brief3.contains("dirty.txt"));
    assert!(brief3.contains("No handoff message was recorded"));

    // Third worker rewrites the predecessor's commit with its own work and
    // lands; the merge lands both old and new content.
    commit_amend(&path3, "three.txt", "from worker three\n");
    run_ok(bin(home.path()).args(["run", "merge", &run3, "--source", "main"]));
    let events3 = home.path().join("runs").join(&run3).join("events.jsonl");
    wait_event(&events3, "supervisor.exited");
    let outcome3 = wait_run(home.path(), &run3);
    assert_eq!(outcome3["status"], "done");
    assert_eq!(
        git(tools.repo_path(), &["show", "main:one.txt"]),
        "from worker one"
    );
    assert_eq!(
        git(tools.repo_path(), &["show", "main:three.txt"]),
        "from worker three"
    );

    let shown1 = show(home.path(), &run1);
    let shown2 = show(home.path(), &run2);
    assert_eq!(shown1["status"], "handed-over");
    assert_eq!(shown1["landed"], true);
    assert_eq!(shown1["landed_method"], "successor-merged");
    assert_eq!(shown2["status"], "failed");
    assert_eq!(shown2["landed"], true);
    assert_eq!(shown2["landed_method"], "successor-merged");
    assert_eq!(show(home.path(), &run3)["successor_run_id"], Value::Null);

    // Both preserved predecessor copies discard without --force once the
    // successor landed, even the second's dirty worktree.
    let discard1 =
        run_ok(bin(home.path()).args(["run", "discard", &run1, "--reason", "successor landed"]));
    assert_eq!(discard1["data"]["discarded"], true);
    assert_eq!(discard1["data"]["force_required"], false);
    assert_eq!(discard1["data"]["successor_run_id"], run3);
    let discard2 =
        run_ok(bin(home.path()).args(["run", "discard", &run2, "--reason", "successor landed"]));
    assert_eq!(discard2["data"]["discarded"], true);
    assert_eq!(discard2["data"]["force_required"], false);
    assert_eq!(discard2["data"]["successor_run_id"], run3);
    assert!(!worktree1.exists());
    assert!(!path2.exists());
    assert!(!Path::new(&worktree2_actual).exists());
    assert_eq!(git(tools.repo_path(), &["branch", "--list", "wt/*"]), "");

    // Let the third worker script exit too.
    std::fs::write(&marker3, b"").unwrap();
    wait_event(&events3, "worker.exited");
}
