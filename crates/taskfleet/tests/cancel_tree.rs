//! Tree cancellation (`run cancel <id> --with-children`) with real scripted
//! workers in an isolated `TASKFLEET_HOME`.

use std::os::unix::fs::PermissionsExt as _;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::{Duration, Instant};

use serde_json::Value;
use tempfile::TempDir;

mod common;
use common::{NativeSpawnTools, TestHome};

fn executable(path: &Path, body: &str) {
    std::fs::write(path, body).unwrap();
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o755)).unwrap();
}

fn bin(home: &TestHome) -> Command {
    let mut command = Command::new(env!("CARGO_BIN_EXE_taskfleet"));
    command
        .env("TASKFLEET_HOME", home.path())
        .env("HOME", home.path())
        .args(["--output", "json"]);
    command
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

fn profile(name: &str, script: &Path) -> String {
    format!(
        "[profiles.{name}]\ndescription=\"{name}\"\ncapability=\"fast\"\nresidency=\"local\"\nagents=[{{harness=\"pi\",command=[\"{}\"],telemetry=\"worker-v1\"}}]\n",
        script.display()
    )
}

fn run_by_title(home: &TestHome, title: &str) -> Option<(String, String)> {
    let listed = run_ok(bin(home).args(["run", "list"]));
    listed["data"]["runs"]
        .as_array()
        .unwrap()
        .iter()
        .find(|row| row["title"] == title)
        .map(|row| {
            (
                row["run_id"].as_str().unwrap().to_string(),
                row["status"].as_str().unwrap_or("").to_string(),
            )
        })
}

fn wait_for_runs(home: &TestHome, titles: &[&str]) -> Vec<String> {
    let deadline = Instant::now() + Duration::from_secs(45);
    while Instant::now() < deadline {
        let mut ids = Vec::new();
        for title in titles {
            if let Some((id, _)) = run_by_title(home, title) {
                ids.push(id);
            } else {
                ids.clear();
                break;
            }
        }
        if ids.len() == titles.len() {
            return ids;
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    panic!(
        "timed out waiting for runs {titles:?}: {}",
        run_ok(bin(home).args(["run", "list"]))
    );
}

fn wait_for_path(path: &Path, label: &str) {
    let deadline = Instant::now() + Duration::from_secs(45);
    while Instant::now() < deadline {
        if path.exists() {
            return;
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    panic!("timed out waiting for {label} at {}", path.display());
}

fn wait_for_nonempty(path: &Path, label: &str) -> String {
    let deadline = Instant::now() + Duration::from_secs(30);
    while Instant::now() < deadline {
        let text = std::fs::read_to_string(path).unwrap_or_default();
        if !text.trim().is_empty() {
            return text;
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    panic!("timed out waiting for {label} at {}", path.display());
}

fn node_show(home: &TestHome, run_id: &str) -> Value {
    run_ok(bin(home).args(["node", "show", run_id, "n-0001"]))["data"].clone()
}

fn run_show(home: &TestHome, run_id: &str) -> Value {
    run_ok(bin(home).args(["run", "show", run_id]))["data"].clone()
}

fn pid_alive(pid: i32) -> bool {
    unsafe { libc::kill(pid, 0) == 0 }
}

fn wait_pid_gone(pid: i32) {
    let deadline = Instant::now() + Duration::from_secs(10);
    while Instant::now() < deadline {
        if !pid_alive(pid) {
            return;
        }
        std::thread::sleep(Duration::from_millis(20));
    }
    panic!("worker pid {pid} still alive");
}

fn git(repo: &Path, args: &[&str]) -> String {
    let out = Command::new("git")
        .current_dir(repo)
        .args(args)
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "git {args:?}: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8(out.stdout).unwrap().trim().to_string()
}

/// Kill any scripted worker recorded in this test's private scratch directory
/// when a test fails before cancellation.
struct ScratchWorkers {
    scratch: PathBuf,
}

impl Drop for ScratchWorkers {
    fn drop(&mut self) {
        let Ok(entries) = std::fs::read_dir(&self.scratch) else {
            return;
        };
        for entry in entries.flatten() {
            let name = entry.file_name();
            let Some(name) = name.to_str() else { continue };
            if !name.starts_with("agent-")
                || entry.path().extension() != Some(std::ffi::OsStr::new("pid"))
            {
                continue;
            }
            let Ok(text) = std::fs::read_to_string(entry.path()) else {
                continue;
            };
            let Ok(pid) = text.trim().parse::<i32>() else {
                continue;
            };
            if pid > 1 && pid_alive(pid) {
                unsafe { libc::kill(pid, libc::SIGKILL) };
            }
        }
    }
}

fn cancel_event_count(home: &TestHome, run_id: &str) -> usize {
    std::fs::read_to_string(home.path().join("runs").join(run_id).join("events.jsonl"))
        .unwrap_or_default()
        .lines()
        .filter_map(|line| serde_json::from_str::<Value>(line).ok())
        .filter(|event| {
            event["idempotency_key"]
                .as_str()
                .is_some_and(|key| key.starts_with("run-cancel:"))
        })
        .count()
}

fn create_script(
    path: &Path,
    home: &Path,
    scratch: &Path,
    repo: &Path,
    binary: &Path,
    child_profile: &str,
    child_title: &str,
) {
    let body = format!(
        r#"#!/bin/sh
set -u
export TASKFLEET_HOME='{home}'
export HOME='{home}'
export NATIVE_TEST_REPO='{repo}'
export NATIVE_TEST_WORKTREE="{scratch}/wt-$TASKFLEET_RUN_ID"
export NATIVE_TEST_TMUX_STATE="{scratch}/tmux-$TASKFLEET_RUN_ID.state"
export NATIVE_TEST_WINDOW_NAME_STATE="{scratch}/window-$TASKFLEET_RUN_ID.state"
export NATIVE_TEST_WORKMUX_CWD="{scratch}/workmux-$TASKFLEET_RUN_ID.cwd"
export NATIVE_TEST_AGENT_PID="{scratch}/agent-$TASKFLEET_RUN_ID.pid"
export NATIVE_TEST_AGENT_START="{scratch}/agent-$TASKFLEET_RUN_ID.start"
export NATIVE_TEST_AGENT_STDOUT="{scratch}/agent-$TASKFLEET_RUN_ID.stdout"
export NATIVE_TEST_AGENT_STDERR="{scratch}/agent-$TASKFLEET_RUN_ID.stderr"
export NATIVE_TEST_TMUX_SOCKET="{scratch}/tmux-$TASKFLEET_RUN_ID.sock"
while ! '{binary}' run show --current --json > /dev/null 2>&1; do /bin/sleep 0.05; done
'{binary}' run create --kind spinoff --profile '{child_profile}' --title '{child_title}' --headless --source-repo '{repo}' --source-branch main --task 'idle' > "{scratch}/create-$TASKFLEET_RUN_ID.json" 2> "{scratch}/create-$TASKFLEET_RUN_ID.err"
echo $? > "{scratch}/create-$TASKFLEET_RUN_ID.exit"
exec /bin/sleep 300
"#,
        home = home.display(),
        scratch = scratch.display(),
        repo = repo.display(),
        binary = binary.display(),
    );
    executable(path, &body);
}

#[test]
fn depth_three_tree_dry_run_stop_escalation_and_repeat() {
    let home = TestHome::new();
    let scratch = TempDir::new().unwrap();
    let tools = NativeSpawnTools::new();
    let _workers = ScratchWorkers {
        scratch: scratch.path().to_path_buf(),
    };
    git(tools.repo_path(), &["config", "user.name", "Fixture"]);
    git(
        tools.repo_path(),
        &["config", "user.email", "fixture@example.invalid"],
    );

    let root_script = scratch.path().join("root.sh");
    let child_script = scratch.path().join("child.sh");
    let leaf_script = scratch.path().join("leaf.sh");
    create_script(
        &root_script,
        home.path(),
        scratch.path(),
        tools.repo_path(),
        Path::new(env!("CARGO_BIN_EXE_taskfleet")),
        "child",
        "depth child",
    );
    create_script(
        &child_script,
        home.path(),
        scratch.path(),
        tools.repo_path(),
        Path::new(env!("CARGO_BIN_EXE_taskfleet")),
        "leaf",
        "depth grandchild",
    );
    // The leaf ignores SIGTERM so cancellation must escalate to SIGKILL.
    executable(
        &leaf_script,
        "#!/bin/sh\ntrap '' TERM\nexec /bin/sleep 300\n",
    );
    let mut config = String::new();
    config.push_str(&profile("root", &root_script));
    config.push_str(&profile("child", &child_script));
    config.push_str(&profile("leaf", &leaf_script));
    config.push_str("[profile]\ndefault=\"root\"\n");
    std::fs::write(home.path().join("config.toml"), config).unwrap();

    let worktree = tools.worktree("depth-root");
    let mut create = Command::new(env!("CARGO_BIN_EXE_taskfleet"));
    create
        .env("TASKFLEET_HOME", home.path())
        .env("HOME", home.path());
    tools.configure(&mut create, &worktree, "headless");
    let created = run_ok(create.args([
        "run",
        "create",
        "--kind",
        "spinoff",
        "--profile",
        "root",
        "--title",
        "depth root",
        "--headless",
        "--source-repo",
        tools.repo_path().to_str().unwrap(),
        "--source-branch",
        "main",
        "--task",
        "spawn a tree",
    ]));
    let root_id = created["data"]["run_id"].as_str().unwrap().to_string();

    let ids = wait_for_runs(&home, &["depth root", "depth child", "depth grandchild"]);
    let child_id = ids[1].clone();
    let leaf_id = ids[2].clone();
    assert_eq!(ids[0], root_id);

    // Dirty every worktree so cancellation must preserve the uncommitted work.
    let mut node_info = Vec::new();
    for id in [&root_id, &child_id, &leaf_id] {
        let node = node_show(&home, id);
        let wt = PathBuf::from(node["worktree_path"].as_str().unwrap());
        std::fs::write(wt.join("UNCOMMITTED"), format!("kept for {id}\n")).unwrap();
        node_info.push((id.clone(), node, wt));
    }

    // Dry run shows the full tree without mutating anything.
    let preview =
        run_ok(bin(&home).args(["run", "cancel", &root_id, "--with-children", "--dry-run"]));
    assert_eq!(preview["data"]["dry_run"], true);
    let preview_runs = preview["data"]["runs"].as_array().unwrap();
    assert_eq!(preview_runs.len(), 3);
    assert_eq!(preview_runs[0]["title"], "depth root");
    assert_eq!(preview_runs[1]["title"], "depth child");
    assert_eq!(preview_runs[2]["title"], "depth grandchild");
    assert!(preview_runs
        .iter()
        .all(|run| run["outcome"] == "would_stop"));
    let preview_status = run_show(&home, &root_id)["status"]
        .as_str()
        .unwrap()
        .to_string();
    assert!(
        !matches!(preview_status.as_str(), "done" | "failed" | "cancelled"),
        "dry run did not change status: {preview_status}"
    );

    let cancelled = run_ok(bin(&home).args([
        "run",
        "cancel",
        &root_id,
        "--with-children",
        "--reason",
        "stop the fixture tree",
    ]));
    assert_eq!(cancelled["data"]["complete"], true);
    let rows = cancelled["data"]["runs"].as_array().unwrap();
    assert_eq!(rows.len(), 3);
    let mut titles: Vec<&str> = rows
        .iter()
        .map(|row| row["title"].as_str().unwrap())
        .collect();
    titles.sort_unstable();
    assert_eq!(
        titles,
        vec!["depth child", "depth grandchild", "depth root"]
    );
    assert!(
        rows.iter()
            .all(|row| row["outcome"] == "stopped" && row["proven_ended"] == true),
        "{rows:?}"
    );
    assert!(
        rows.iter().all(|row| row["status"] == "cancelled"),
        "{rows:?}"
    );

    for (id, node, wt) in &node_info {
        assert_eq!(run_show(&home, id)["status"], "cancelled");
        let pid = node["agent_pid"].as_i64().unwrap() as i32;
        wait_pid_gone(pid);
        assert_eq!(
            std::fs::read_to_string(wt.join("UNCOMMITTED")).unwrap(),
            format!("kept for {id}\n"),
            "uncommitted work preserved in {id}"
        );
        let branch = node["branch"].as_str().unwrap();
        assert!(
            !git(tools.repo_path(), &["branch", "--list", branch]).is_empty(),
            "branch {branch} preserved"
        );
    }

    // Repeated command converges without appending anything more.
    let event_counts: Vec<usize> = [&root_id, &child_id, &leaf_id]
        .into_iter()
        .map(|id| cancel_event_count(&home, id))
        .collect();
    let repeated = run_ok(bin(&home).args(["run", "cancel", &root_id, "--with-children"]));
    assert_eq!(repeated["data"]["complete"], true);
    assert!(repeated["data"]["runs"]
        .as_array()
        .unwrap()
        .iter()
        .all(|row| row["outcome"] == "already_ended"));
    let after_counts: Vec<usize> = [&root_id, &child_id, &leaf_id]
        .into_iter()
        .map(|id| cancel_event_count(&home, id))
        .collect();
    assert_eq!(event_counts, after_counts);
}

#[test]
fn create_racing_tree_cancel_cannot_escape() {
    let home = TestHome::new();
    let scratch = TempDir::new().unwrap();
    let tools = NativeSpawnTools::new();
    let _workers = ScratchWorkers {
        scratch: scratch.path().to_path_buf(),
    };
    git(tools.repo_path(), &["config", "user.name", "Fixture"]);
    git(
        tools.repo_path(),
        &["config", "user.email", "fixture@example.invalid"],
    );

    let release = scratch.path().join("race-release");
    let slow_workmux = scratch.path().join("slow-workmux.sh");
    executable(
        &slow_workmux,
        &format!(
            "#!/bin/sh\n: > '{scratch}/race-in-workmux'\nif [ \"$1\" = add ]; then while [ ! -e '{release}' ]; do /bin/sleep 0.05; done; fi\nexec '{real}' \"$@\"\n",
            scratch = scratch.path().display(),
            release = release.display(),
            real = tools.tool_path("workmux").display(),
        ),
    );

    let ready = scratch.path().join("race-ready");
    let trigger = scratch.path().join("race-trigger");
    let err = scratch.path().join("race-create.err");
    let json = scratch.path().join("race-create.json");
    let race_script = scratch.path().join("race-root.sh");
    let body = format!(
        r#"#!/bin/sh
set -u
export TASKFLEET_HOME='{home}'
export HOME='{home}'
export NATIVE_TEST_REPO='{repo}'
export NATIVE_TEST_WORKTREE="{scratch}/wt-$TASKFLEET_RUN_ID"
export NATIVE_TEST_TMUX_STATE="{scratch}/tmux-$TASKFLEET_RUN_ID.state"
export NATIVE_TEST_WINDOW_NAME_STATE="{scratch}/window-$TASKFLEET_RUN_ID.state"
export NATIVE_TEST_WORKMUX_CWD="{scratch}/workmux-$TASKFLEET_RUN_ID.cwd"
export NATIVE_TEST_AGENT_PID="{scratch}/agent-$TASKFLEET_RUN_ID.pid"
export NATIVE_TEST_AGENT_START="{scratch}/agent-$TASKFLEET_RUN_ID.start"
export NATIVE_TEST_AGENT_STDOUT="{scratch}/agent-$TASKFLEET_RUN_ID.stdout"
export NATIVE_TEST_AGENT_STDERR="{scratch}/agent-$TASKFLEET_RUN_ID.stderr"
export NATIVE_TEST_TMUX_SOCKET="{scratch}/tmux-$TASKFLEET_RUN_ID.sock"
while ! '{binary}' run show --current --json > /dev/null 2>&1; do /bin/sleep 0.05; done
: > '{ready}'
while [ ! -e '{trigger}' ]; do /bin/sleep 0.05; done
export WORKMUX_BIN='{slow}'
'{binary}' run create --kind spinoff --profile leaf --title 'race child' --headless --source-repo '{repo}' --source-branch main --task 'idle' > '{json}' 2> '{err}'
echo $? > "{scratch}/race-create.exit"
exec /bin/sleep 300
"#,
        home = home.path().display(),
        scratch = scratch.path().display(),
        repo = tools.repo_path().display(),
        ready = ready.display(),
        trigger = trigger.display(),
        slow = slow_workmux.display(),
        binary = env!("CARGO_BIN_EXE_taskfleet"),
        json = json.display(),
        err = err.display(),
    );
    executable(&race_script, &body);
    let leaf_script = scratch.path().join("race-leaf.sh");
    executable(&leaf_script, "#!/bin/sh\nexec /bin/sleep 300\n");
    let mut config = String::new();
    config.push_str(&profile("race", &race_script));
    config.push_str(&profile("leaf", &leaf_script));
    config.push_str("[profile]\ndefault=\"race\"\n");
    std::fs::write(home.path().join("config.toml"), config).unwrap();

    let worktree = tools.worktree("race-root");
    let mut create = Command::new(env!("CARGO_BIN_EXE_taskfleet"));
    create
        .env("TASKFLEET_HOME", home.path())
        .env("HOME", home.path());
    tools.configure(&mut create, &worktree, "headless");
    let created = run_ok(create.args([
        "run",
        "create",
        "--kind",
        "spinoff",
        "--profile",
        "race",
        "--title",
        "race root",
        "--headless",
        "--source-repo",
        tools.repo_path().to_str().unwrap(),
        "--source-branch",
        "main",
        "--task",
        "race a create",
    ]));
    let root_id = created["data"]["run_id"].as_str().unwrap().to_string();
    wait_for_path(&ready, "race worker ready");
    std::fs::write(&trigger, "go").unwrap();
    wait_for_path(
        &scratch.path().join("race-in-workmux"),
        "child create in workmux",
    );

    let cancelled = run_ok(bin(&home).args(["run", "cancel", &root_id, "--with-children"]));
    assert_eq!(cancelled["data"]["complete"], true);
    let rows = cancelled["data"]["runs"].as_array().unwrap();
    assert!(rows
        .iter()
        .any(|row| row["run_id"] == root_id && row["outcome"] == "stopped"));
    // Let the raced create proceed past workmux add into publication now that
    // the root is closed to new runs.
    std::fs::write(&release, "go").unwrap();

    // The racing create must be refused at publication, never leaving a live
    // child outside the tree.
    let error_text = wait_for_nonempty(&err, "racing create error");
    let error: Value = serde_json::from_str(error_text.trim().lines().last().unwrap()).unwrap();
    assert_eq!(error["error"]["code"], "run_closed", "{error}");
    assert!(run_by_title(&home, "race child").is_none());
}

#[test]
fn plain_cancel_names_live_children_and_repeat_converges() {
    let home = TestHome::new();
    let bin = |home: &TestHome| {
        let mut command = Command::new(env!("CARGO_BIN_EXE_taskfleet"));
        command
            .env("TASKFLEET_HOME", home.path())
            .env("HOME", home.path())
            .env("TASKFLEET_TEST_SKIP_MATERIALIZE", "1")
            .args(["--output", "json"]);
        command
    };
    let create = |home: &TestHome, args: &[&str]| -> String {
        let mut command = bin(home);
        command.args(["run", "create", "--kind", "spinoff", "--title", args[0]]);
        command.args(&args[1..]);
        let value = run_ok(&mut command);
        value["data"]["run_id"].as_str().unwrap().to_string()
    };
    let root = create(&home, &["plain root"]);
    let child = create(
        &home,
        &[
            "plain child",
            "--parent-run-id",
            &root,
            "--parent-node-id",
            "n-0001",
        ],
    );
    let leaf = create(
        &home,
        &[
            "plain grandchild",
            "--parent-run-id",
            &child,
            "--parent-node-id",
            "n-0001",
        ],
    );

    let plain = run_ok(bin(&home).args(["run", "cancel", &root, "--reason", "stop root"]));
    let live = plain["data"]["live_children"].as_array().unwrap();
    let ids: Vec<&str> = live
        .iter()
        .map(|child| child["run_id"].as_str().unwrap())
        .collect();
    assert!(ids.contains(&child.as_str()), "{plain}");
    assert!(ids.contains(&leaf.as_str()), "{plain}");
    assert_eq!(
        run_show(&home, &child)["status"],
        "pending",
        "plain cancel does not stop children"
    );

    let tree = run_ok(bin(&home).args(["run", "cancel", &root, "--with-children"]));
    assert_eq!(tree["data"]["complete"], true);
    let rows = tree["data"]["runs"].as_array().unwrap();
    for id in [&child, &leaf] {
        let row = rows
            .iter()
            .find(|row| row["run_id"] == id.as_str())
            .expect("child listed");
        assert_eq!(row["outcome"], "stopped", "{row}");
        assert_eq!(run_show(&home, id)["status"], "cancelled");
    }
    assert_eq!(
        rows.iter()
            .find(|row| row["run_id"] == root.as_str())
            .unwrap()["outcome"],
        "already_ended"
    );

    let repeated = run_ok(bin(&home).args(["run", "cancel", &root, "--with-children"]));
    assert_eq!(repeated["data"]["complete"], true);
    assert!(repeated["data"]["runs"]
        .as_array()
        .unwrap()
        .iter()
        .all(|row| row["outcome"] == "already_ended"));
}

#[test]
fn unstoppable_child_is_reported_not_stopped_then_repeat_converges() {
    let home = TestHome::new();
    let manifest = |home: &TestHome| {
        let mut command = Command::new(env!("CARGO_BIN_EXE_taskfleet"));
        command
            .env("TASKFLEET_HOME", home.path())
            .env("HOME", home.path())
            .env("TASKFLEET_TEST_SKIP_MATERIALIZE", "1")
            .args(["--output", "json"]);
        command
    };
    let root = {
        let out = run_ok(manifest(&home).args([
            "run",
            "create",
            "--kind",
            "spinoff",
            "--title",
            "unstoppable root",
        ]));
        out["data"]["run_id"].as_str().unwrap().to_string()
    };
    let child = {
        let out = run_ok(manifest(&home).args([
            "run",
            "create",
            "--kind",
            "spinoff",
            "--title",
            "unstoppable child",
            "--parent-run-id",
            &root,
            "--parent-node-id",
            "n-0001",
        ]));
        out["data"]["run_id"].as_str().unwrap().to_string()
    };
    let mut sleeper = Command::new("/bin/sleep")
        .arg("30")
        .spawn()
        .expect("spawn fixture sleeper");
    let pid = sleeper.id();
    let keep = TempDir::new().unwrap();
    let data = keep.path().join("node.json");
    std::fs::write(
        &data,
        serde_json::to_vec(&serde_json::json!({
            "kind": "spinoff",
            "agent_pid": pid,
        }))
        .unwrap(),
    )
    .unwrap();
    run_ok(manifest(&home).args([
        "event",
        "create",
        &child,
        "--kind",
        "node.created",
        "--node-id",
        "n-0001",
        "--from-file",
        data.to_str().unwrap(),
    ]));

    let output = bin(&home)
        .args(["run", "cancel", &root, "--with-children"])
        .output()
        .unwrap();
    assert!(!output.status.success(), "not stopped must exit non-zero");
    let stdout: Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(stdout["data"]["complete"], false);
    let rows = stdout["data"]["runs"].as_array().unwrap();
    let row = rows
        .iter()
        .find(|row| row["run_id"] == child.as_str())
        .expect("child in reply");
    assert_eq!(row["outcome"], "not_stopped", "{row}");
    assert_eq!(row["proven_ended"], false);
    assert!(
        row["reason"]
            .as_str()
            .is_some_and(|reason| reason.contains("worker_stop_failed")),
        "{row}"
    );
    let stderr: Value = serde_json::from_slice(&output.stderr).unwrap();
    assert_eq!(stderr["error"]["code"], "children_not_stopped");
    assert_eq!(
        stderr["error"]["details"]["runs"].as_array().unwrap().len(),
        rows.len()
    );

    // Once the unrecorded process is gone, repeating converges.
    let _ = sleeper.kill();
    let _ = sleeper.wait();
    let repeated = run_ok(bin(&home).args(["run", "cancel", &root, "--with-children"]));
    assert_eq!(repeated["data"]["complete"], true);
    assert!(repeated["data"]["runs"]
        .as_array()
        .unwrap()
        .iter()
        .all(|row| row["outcome"] != "not_stopped"));
}
