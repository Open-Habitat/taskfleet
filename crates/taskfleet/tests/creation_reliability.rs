//! Creation transaction reliability on the native materializer.

use std::os::unix::fs::PermissionsExt as _;
use std::process::Command;
use std::time::{Duration, Instant};

use tempfile::TempDir;

mod common;
use common::{NativeSpawnTools, TestHome};

fn executable(path: &std::path::Path, body: &str) {
    std::fs::write(path, body).unwrap();
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o755)).unwrap();
}

/// Owns the interrupted creator and its deliberately blocking workmux child.
/// Drop runs during assertion panic as well as success, so this failure-path
/// test cannot leave either process behind.
struct InterruptedChildren {
    creator: Option<std::process::Child>,
    owned_pids: Vec<std::path::PathBuf>,
}

impl Drop for InterruptedChildren {
    fn drop(&mut self) {
        if let Some(child) = &mut self.creator {
            let _ = child.kill();
            let _ = child.wait();
        }
        for pid_file in &self.owned_pids {
            if let Ok(pid) = std::fs::read_to_string(pid_file) {
                if let Ok(pid) = pid.trim().parse::<libc::pid_t>() {
                    unsafe { libc::kill(pid, libc::SIGTERM) };
                }
            }
        }
    }
}

fn profile(home: &TestHome, scratch: &TempDir) {
    let worker = scratch.path().join("worker.sh");
    executable(&worker, "#!/bin/sh\nexec /bin/sleep 30\n");
    std::fs::write(
        home.path().join("config.toml"),
        format!(
            r#"[profiles.test]
description="test"
capability="fast"
residency="local"
agents=[{{harness="pi",command=["{}"],telemetry="worker-v1"}}]
[profile]
default="test"
"#,
            worker.display()
        ),
    )
    .unwrap();
}

#[test]
fn missing_candidate_fails_before_publication_and_rolls_back() {
    let home = TestHome::new();
    let tools = NativeSpawnTools::new();
    std::fs::write(
        home.path().join("config.toml"),
        r#"[profiles.test]
description="test"
capability="fast"
residency="local"
agents=[{harness="pi",command=["/definitely/missing/taskfleet-agent"],telemetry="worker-v1"}]
[profile]
default="test"
"#,
    )
    .unwrap();
    let worktree = tools.worktree("worktree");
    let mut command = Command::new(env!("CARGO_BIN_EXE_taskfleet"));
    command
        .env("TASKFLEET_HOME", home.path())
        .env("HOME", home.path());
    tools.configure(&mut command, &worktree, "headless");
    let output = command
        .args([
            "--output",
            "json",
            "run",
            "create",
            "--kind",
            "spinoff",
            "--headless",
            "--title",
            "missing",
            "--task",
            "work",
        ])
        .output()
        .unwrap();
    assert!(!output.status.success());
    assert!(std::fs::read_dir(home.path().join("runs"))
        .map_or(true, |mut entries| entries.next().is_none()));
    assert!(!worktree.exists(), "rollback removes fake workmux worktree");
}

#[test]
fn immediate_exit_candidate_fails_before_publication() {
    let home = TestHome::new();
    let tools = NativeSpawnTools::new();
    std::fs::write(
        home.path().join("config.toml"),
        r#"[profiles.test]
description="test"
capability="fast"
residency="local"
agents=[{harness="pi",command=["/usr/bin/true"],telemetry="worker-v1"}]
[profile]
default="test"
"#,
    )
    .unwrap();
    let worktree = tools.worktree("worktree");
    let mut command = Command::new(env!("CARGO_BIN_EXE_taskfleet"));
    command
        .env("TASKFLEET_HOME", home.path())
        .env("HOME", home.path());
    tools.configure(&mut command, &worktree, "headless");
    let output = command
        .args([
            "--output",
            "json",
            "run",
            "create",
            "--kind",
            "spinoff",
            "--headless",
            "--title",
            "immediate-exit",
            "--task",
            "work",
        ])
        .output()
        .unwrap();
    assert!(!output.status.success());
    assert!(std::fs::read_dir(home.path().join("runs"))
        .map_or(true, |mut entries| entries.next().is_none()));
    assert!(!worktree.exists());
}

#[test]
fn interrupted_native_materialization_never_publishes_zero_node_run() {
    let home = TestHome::new();
    let scratch = TempDir::new().unwrap();
    let tools = NativeSpawnTools::new();
    profile(&home, &scratch);
    let started = scratch.path().join("started");
    let workmux_pid = scratch.path().join("workmux.pid");
    let sleeper_pid = scratch.path().join("sleeper.pid");
    let workmux = scratch.path().join("blocking-workmux.sh");
    executable(
        &workmux,
        &format!(
            "#!/bin/sh\nif [ \"$1\" = add ]; then echo $$ > '{}'; : > '{}'; /bin/sleep 30 & echo $! > '{}'; wait; exit 1; fi\nexit 1\n",
            workmux_pid.display(),
            started.display(),
            sleeper_pid.display()
        ),
    );
    let worktree = tools.worktree("worktree");
    let mut command = Command::new(env!("CARGO_BIN_EXE_taskfleet"));
    command
        .env("TASKFLEET_HOME", home.path())
        .env("HOME", home.path());
    tools.configure(&mut command, &worktree, "headless");
    command.env("WORKMUX_BIN", &workmux).args([
        "--output",
        "json",
        "run",
        "create",
        "--kind",
        "spinoff",
        "--headless",
        "--title",
        "interrupt",
        "--task",
        "work",
    ]);
    let mut children = InterruptedChildren {
        creator: Some(command.spawn().unwrap()),
        owned_pids: vec![workmux_pid, sleeper_pid],
    };
    // A full no-fail-fast release run starts many process-heavy integration
    // tests concurrently. On macOS the creator can be descheduled for more than
    // 10 seconds before the blocking workmux fixture gets CPU; keep this bounded
    // without confusing scheduler delay with a publication failure.
    let deadline = Instant::now() + Duration::from_secs(30);
    while !started.exists() && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(20));
    }
    assert!(started.exists());
    unsafe {
        libc::kill(
            children.creator.as_ref().unwrap().id() as libc::pid_t,
            libc::SIGKILL,
        );
    }
    let _ = children.creator.as_mut().unwrap().wait();
    children.creator = None;
    assert!(std::fs::read_dir(home.path().join("runs"))
        .map_or(true, |mut entries| entries.next().is_none()));
}

#[test]
fn supervisor_boot_failure_is_loud_after_native_publication() {
    let home = TestHome::new();
    let scratch = TempDir::new().unwrap();
    let tools = NativeSpawnTools::new();
    profile(&home, &scratch);
    let worktree = tools.worktree("worktree");
    let mut command = Command::new(env!("CARGO_BIN_EXE_taskfleet"));
    command
        .env("TASKFLEET_HOME", home.path())
        .env("HOME", home.path());
    tools.configure(&mut command, &worktree, "headless");
    let output = command
        .env("TASKFLEET_SUPERVISE_BIN", "/bin/false")
        .args([
            "--output",
            "json",
            "run",
            "create",
            "--kind",
            "spinoff",
            "--headless",
            "--title",
            "bad supervisor",
            "--task",
            "work",
        ])
        .output()
        .unwrap();
    assert!(!output.status.success());
    assert!(
        String::from_utf8_lossy(&output.stderr).contains("spawn_failed"),
        "stderr={}",
        String::from_utf8_lossy(&output.stderr)
    );
    let run = std::fs::read_dir(home.path().join("runs"))
        .unwrap()
        .next()
        .unwrap()
        .unwrap()
        .path();
    let node = projection(&run, "nodes/n-0001.json");
    let pid = node["agent_pid"].as_i64().unwrap() as libc::pid_t;
    assert!(pid > 0);
    // The node was published with a live worker, not a skeleton. The worker
    // must be gone when create returns, even though no supervisor ever ran.
    assert_eq!(unsafe { libc::kill(pid, 0) }, -1);
    assert_eq!(node["status"], "failed");
    assert_eq!(projection(&run, "manifest.json")["status"], "failed");
    assert!(worktree.exists(), "failure must preserve the checkout");
}

fn projection(run: &std::path::Path, name: &str) -> serde_json::Value {
    serde_json::from_slice(&std::fs::read(run.join(name)).unwrap()).unwrap()
}

#[cfg(target_os = "linux")]
#[test]
fn supervisor_boots_after_manager_loses_callers_cwd() {
    let home = TestHome::new();
    let scratch = TempDir::new().unwrap();
    let tools = NativeSpawnTools::new();
    profile(&home, &scratch);
    let caller = scratch.path().join("private");
    std::fs::create_dir(&caller).unwrap();
    std::fs::write(caller.join("brief"), "caller-local prompt").unwrap();
    let manager = scratch.path().join("manager");
    executable(
        &manager,
        r#"#!/bin/sh
for arg do
    if [ "$arg" = notify ]; then
        /bin/mv "$FIXTURE_CALLER" "$FIXTURE_CALLER.hidden" || exit 1
        break
    fi
done
exec "$FIXTURE_MANAGER" "$@"
"#,
    );
    let worktree = tools.worktree("worktree");
    let mut command = Command::new(env!("CARGO_BIN_EXE_taskfleet"));
    command
        .current_dir(&caller)
        .env("HOME", home.path())
        .env("TASKFLEET_HOME", home.path());
    tools.configure(&mut command, &worktree, "headless");
    let stub = command
        .get_envs()
        .find_map(|(key, value)| (key == "SYSTEMD_RUN_BIN").then(|| value.unwrap().to_os_string()))
        .unwrap();
    let output = command
        .env("SYSTEMD_RUN_BIN", manager)
        .env("FIXTURE_MANAGER", stub)
        .env("FIXTURE_CALLER", &caller)
        .args([
            "run",
            "create",
            "--kind",
            "spinoff",
            "--title",
            "private cwd",
            "--headless",
            "--json",
            "--source-repo",
        ])
        .arg(tools.repo_path())
        .args(["--prompt-file", "brief"])
        .output()
        .unwrap();
    assert!(
        !caller.exists(),
        "the manager fixture did not hide the caller cwd"
    );
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let run = std::fs::read_dir(home.path().join("runs"))
        .unwrap()
        .next()
        .unwrap()
        .unwrap()
        .path();
    assert!(std::fs::read_to_string(run.join("prompt.md"))
        .unwrap()
        .contains("caller-local prompt"));
}

#[cfg(target_os = "linux")]
#[test]
fn cancel_without_supervisor_stops_worker_before_discard() {
    let home = TestHome::new();
    let scratch = TempDir::new().unwrap();
    let tools = NativeSpawnTools::new();
    profile(&home, &scratch);
    let worktree = tools.worktree("worktree");
    let supervisor = scratch.path().join("exiting-supervisor");
    // Confirm boot, then leave without a supervisor to do the teardown. The
    // dedicated manager stub consumes the same readiness protocol as production.
    executable(
        &supervisor,
        r"#!/usr/bin/python3
import os, socket
with open(os.environ['TASKFLEET_READINESS_FILE'], 'w') as receipt:
    receipt.write(f'R{os.getpid()}\n')
socket.socket(socket.AF_UNIX, socket.SOCK_DGRAM).sendto(b'READY=1', os.environ['NOTIFY_SOCKET'])
",
    );
    let cli = || {
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_taskfleet"));
        cmd.env("HOME", home.path())
            .env("TASKFLEET_HOME", home.path());
        tools.configure(&mut cmd, &worktree, "headless");
        cmd
    };
    let output = cli()
        .env("TASKFLEET_SUPERVISE_BIN", supervisor)
        .args([
            "run",
            "create",
            "--kind",
            "spinoff",
            "--title",
            "cancel",
            "--task",
            "noop",
            "--source-branch",
            "main",
            "--headless",
            "--json",
        ])
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let json: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
    let id = json["data"]["run_id"].as_str().unwrap();
    let run = home.path().join("runs").join(id);
    assert!(!run.join("supervisor.pid").exists());
    let pid = projection(&run, "nodes/n-0001.json")["agent_pid"]
        .as_i64()
        .unwrap() as libc::pid_t;
    assert!(pid > 0);
    assert_eq!(unsafe { libc::kill(pid, 0) }, 0);
    let output = cli()
        .args(["run", "cancel", id, "--node", "n-0001"])
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let output = cli()
        .args([
            "run",
            "discard",
            id,
            "--reason",
            "fixture settled",
            "--force",
        ])
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
}

fn git_in(repo: &std::path::Path, args: &[&str]) -> std::process::Output {
    Command::new("git")
        .arg("-C")
        .arg(repo)
        .args(args)
        .output()
        .unwrap()
}

/// A failed creation rolls back only its own worktree, branch and workmux
/// section. A foreign worktree registered in the same repository survives even
/// while its checkout is invisible to the rolling-back process (another mount
/// namespace in the field, a moved-aside directory here), which a
/// repository-wide `git worktree prune` would have unregistered.
#[test]
fn rollback_leaves_foreign_worktree_with_invisible_checkout_registered() {
    let home = TestHome::new();
    let tools = NativeSpawnTools::new();
    std::fs::write(
        home.path().join("config.toml"),
        r#"[profiles.test]
description="test"
capability="fast"
residency="local"
agents=[{harness="pi",command=["/usr/bin/true"],telemetry="worker-v1"}]
[profile]
default="test"
"#,
    )
    .unwrap();
    let repo = tools.repo_path().to_path_buf();
    let scratch = TempDir::new().unwrap();
    let foreign = scratch.path().join("foreign-gate");
    let hidden = scratch.path().join("hidden");
    let foreign_str = foreign.to_str().unwrap();
    assert!(
        git_in(&repo, &["worktree", "add", "-q", "--detach", foreign_str])
            .status
            .success()
    );
    assert!(git_in(
        &repo,
        &["config", "workmux.worktree.foreign-gate.mode", "window"]
    )
    .status
    .success());
    let admin = String::from_utf8(
        git_in(
            &foreign,
            &["rev-parse", "--path-format=absolute", "--git-dir"],
        )
        .stdout,
    )
    .unwrap();
    let admin = std::path::PathBuf::from(admin.trim());
    assert!(admin.is_dir());
    std::fs::rename(&foreign, &hidden).unwrap();

    let worktree = tools.worktree("worktree");
    let mut command = Command::new(env!("CARGO_BIN_EXE_taskfleet"));
    command
        .env("TASKFLEET_HOME", home.path())
        .env("HOME", home.path());
    tools.configure(&mut command, &worktree, "headless");
    let output = command
        .args([
            "--output",
            "json",
            "run",
            "create",
            "--kind",
            "spinoff",
            "--headless",
            "--title",
            "foreign",
            "--task",
            "work",
        ])
        .output()
        .unwrap();
    assert!(!output.status.success());
    assert!(
        std::fs::read_to_string(tools.workmux_cwd_path()).is_ok(),
        "the failure must come after `workmux add` materialized the worktree"
    );
    assert!(!worktree.exists(), "rollback removes its own worktree");

    std::fs::rename(&hidden, &foreign).unwrap();
    assert!(admin.is_dir(), "foreign registration must survive rollback");
    assert!(
        git_in(&foreign, &["status", "--porcelain"])
            .status
            .success(),
        "foreign checkout is still a working tree"
    );
    let config = String::from_utf8(git_in(&repo, &["config", "--local", "--list"]).stdout).unwrap();
    assert!(
        config.contains("workmux.worktree.foreign-gate.mode=window"),
        "foreign workmux section untouched: {config}"
    );
    assert!(
        !config.contains("workmux.worktree.worktree."),
        "own workmux section removed: {config}"
    );
    let branches = String::from_utf8(git_in(&repo, &["branch", "--list", "wt/*"]).stdout).unwrap();
    assert!(branches.trim().is_empty(), "own branch removed: {branches}");
}
