//! Real Git and a private real tmux on Linux; the user-manager and harness
//! executables are fixtures. The worker's PATH does not contain Workmux.
#![cfg(target_os = "linux")]

mod common;

use std::io;
use std::os::unix::{ffi::OsStrExt as _, fs::PermissionsExt as _, process::ExitStatusExt as _};
use std::path::{Path, PathBuf};
use std::process::{Command, Output};
use std::time::{Duration, Instant};

use serde_json::Value;
use sha2::{Digest as _, Sha256};

use common::{configure_linux_units, create_private_dir_all, TestHome};

const SESSION: &str = "fixture";
const WORKER: &str = "#!/bin/sh\nprintf '%s\\0' \"$@\" > \"$PWD/argv\"\nexec /bin/sleep 120\n";

struct Fixture {
    root: TestHome,
    repo: PathBuf,
    bin: PathBuf,
    socket: PathBuf,
    tmux: PathBuf,
}

impl Fixture {
    fn new() -> Self {
        Self::with_store(false)
    }

    fn with_store(isolated: bool) -> Self {
        let root = TestHome::new();
        let store = if isolated {
            let store = root.path().join("formats/5");
            create_private_dir_all(&store);
            common::write_private_file(
                &store.join("policy.json"),
                br#"{"four_writer":null,"legacy_writer":null}"#,
            );
            store
        } else {
            root.path().to_path_buf()
        };
        let repo = root.path().join("project");
        std::fs::create_dir(&repo).unwrap();
        let bin = root.path().join("bin");
        std::fs::create_dir(&bin).unwrap();
        let tool = |name| {
            std::env::split_paths(&std::env::var_os("PATH").unwrap())
                .map(|dir| dir.join(name))
                .find(|path| path.is_file())
                .unwrap_or_else(|| panic!("{name} required by direct launch tests"))
        };
        let tmux = tool("tmux");
        for name in ["git", "tmux", "python3", "ps", "ln", "grep", "bash", "sh"] {
            std::os::unix::fs::symlink(tool(name), bin.join(name)).unwrap();
        }
        let mut unused = Command::new("false");
        configure_linux_units(&mut unused, root.path());
        let hash = format!("{:x}", Sha256::digest(store.as_os_str().as_bytes()));
        let runtime = root.path().join("unit-runtime/taskfleet");
        create_private_dir_all(&runtime);
        let socket = runtime.join(format!("tmux-{}.sock", &hash[..20]));
        let f = Self {
            root,
            repo,
            bin,
            socket,
            tmux,
        };
        f.git(&["init", "-qb", "main"]);
        f.git(&["config", "user.name", "Fixture"]);
        f.git(&["config", "user.email", "fixture@example.invalid"]);
        f.git(&["config", "commit.gpgsign", "false"]);
        f.git(&["config", "core.excludesFile", "/dev/null"]);
        std::fs::write(f.repo.join(".gitignore"), "/history/\n/argv\n").unwrap();
        f.git(&["add", ".gitignore"]);
        f.git(&["commit", "-qm", "base"]);
        common::write_private_file(&f.root.path().join("brief"), "-one\nquote '$;\n\n");
        f.script("pi", WORKER);
        f.script("claude", WORKER);
        f.tmux(&[
            "-f",
            "/dev/null",
            "new-session",
            "-d",
            "-s",
            SESSION,
            "/bin/sleep",
            "120",
        ]);
        f
    }

    fn script(&self, name: &str, body: &str) -> PathBuf {
        let path = self.bin.join(name);
        std::fs::write(&path, body).unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o700)).unwrap();
        path
    }

    fn env(&self, command: &mut Command) {
        // Scrub host state and an enclosing worker's env, without changing
        // the test runner or any other test's environment.
        command
            .env_clear()
            .env("HOME", self.root.path())
            .env("PATH", &self.bin)
            .env("TASKFLEET_HOME", self.root.path())
            .env("LANG", "C.UTF-8")
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .current_dir(&self.repo);
    }

    fn git(&self, args: &[&str]) -> String {
        let mut cmd = Command::new(self.bin.join("git"));
        self.env(&mut cmd);
        text(success(cmd.args(args).output().unwrap()))
    }

    fn tmux(&self, args: &[&str]) -> String {
        let mut cmd = Command::new(&self.tmux);
        self.env(&mut cmd);
        text(success(
            cmd.arg("-S").arg(&self.socket).args(args).output().unwrap(),
        ))
    }

    fn cli(&self) -> Command {
        self.binary(env!("CARGO_BIN_EXE_taskfleet"))
    }

    fn binary(&self, path: impl AsRef<Path>) -> Command {
        let mut cmd = Command::new(path.as_ref());
        self.env(&mut cmd);
        configure_linux_units(&mut cmd, self.root.path());
        cmd
    }

    fn create(&self, title: &str) -> Command {
        let mut cmd = self.cli();
        cmd.args([
            "run",
            "create",
            "--kind",
            "spinoff",
            "--title",
            title,
            "--tmux-session",
            SESSION,
            "--prompt-file",
            self.root.path().join("brief").to_str().unwrap(),
            "--agent-startup-timeout",
            "3",
            "--json",
        ]);
        cmd
    }

    fn run(&self, args: &[&str]) -> Value {
        parse(&success(self.cli().args(args).output().unwrap()).stdout)
    }

    fn run_dirs(&self) -> Vec<PathBuf> {
        self.root
            .path()
            .join(".creating/runs")
            .read_dir()
            .unwrap()
            .map(|e| e.unwrap().path())
            .collect()
    }
}

impl Drop for Fixture {
    fn drop(&mut self) {
        let _ = Command::new(&self.tmux)
            .arg("-S")
            .arg(&self.socket)
            .arg("kill-server")
            .output();
    }
}

fn text(out: Output) -> String {
    String::from_utf8(out.stdout).unwrap().trim_end().to_owned()
}

fn success(out: Output) -> Output {
    assert!(
        out.status.success(),
        "{}\n{}\n{}",
        out.status,
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    out
}

fn parse(bytes: &[u8]) -> Value {
    serde_json::from_slice(bytes)
        .unwrap_or_else(|e| panic!("{e}: {}", String::from_utf8_lossy(bytes)))
}

fn wait_until(what: &str, pred: impl Fn() -> bool) {
    let deadline = Instant::now() + Duration::from_secs(8);
    while !pred() {
        assert!(Instant::now() < deadline, "timed out waiting for {what}");
        std::thread::sleep(Duration::from_millis(20));
    }
}

fn read(path: impl AsRef<Path>) -> Value {
    parse(&std::fs::read(path).unwrap())
}

#[test]
fn first_launch_matrix_and_exact_cleanup() {
    let f = Fixture::new();
    std::fs::write(
        f.root.path().join("config.toml"),
        "[tmux]\nworker_launch = 'direct'\n",
    )
    .unwrap();
    // If the worker were delivered as terminal input, this deliberately inert
    // default shell would never interpret it.
    let shell = f.script("login-shell", "#!/bin/sh\nexec /bin/sleep 120\n");
    f.tmux(&["set-option", "-g", "default-shell", shell.to_str().unwrap()]);
    f.git(&["checkout", "-qb", "feature"]);
    f.git(&["commit", "--allow-empty", "-qm", "distinct feature base"]);
    let base = f.git(&["rev-parse", "HEAD"]);
    std::fs::write(f.repo.join(".workmux.yaml"), r#"window_prefix: "lab {project} "
post_create:
  - '<global>'
  - 'ln -s .git linked-git'
  - 'test "$PWD" = "$WM_WORKTREE_PATH" && test "$PWD" = "$WM_CONFIG_DIR" && grep -q "ref:" "$WM_PROJECT_ROOT/.git/HEAD" && printf "%s" "$WM_HANDLE" > ready'
other_key: "ignored"
"#).unwrap();
    // Overlapping creators use the same named session and have distinct pane
    // IDs. Mix harnesses and lifecycle modes with no Workmux anywhere on PATH.
    let mut children = Vec::new();
    for (harness, interactive) in [
        ("pi", false),
        ("pi", true),
        ("claude", false),
        ("claude", true),
    ] {
        let mut cmd = f.create(&format!("{harness}-{interactive}"));
        cmd.args(["--harness", harness]);
        if interactive {
            cmd.arg("--interactive");
        } else {
            cmd.arg("--headless");
        }
        children.push((
            harness,
            interactive,
            cmd.stdout(std::process::Stdio::piped())
                .stderr(std::process::Stdio::piped())
                .spawn()
                .unwrap(),
        ));
    }
    let mut panes = std::collections::BTreeSet::new();
    for (harness, interactive, child) in children {
        let value = parse(&success(child.wait_with_output().unwrap()).stdout);
        let data = &value["data"];
        let run = data["run_id"].as_str().unwrap();
        let dir = Path::new(data["dir"].as_str().unwrap());
        let checkout = Path::new(data["worktree_path"].as_str().unwrap());
        let branch = data["branch"].as_str().unwrap();
        let plan = read(dir.join("direct-launch-0.json"));
        assert_eq!(plan["base"], base);
        assert_eq!(plan["source"], "feature");
        assert_eq!(
            f.git(&["config", "--get", &format!("branch.{branch}.workmux-base")]),
            "feature"
        );
        assert!(checkout.starts_with(f.root.path().join("project__worktrees")));
        let handle = branch.replace('/', "-");
        assert_eq!(
            std::fs::read_to_string(checkout.join("ready")).unwrap(),
            handle
        );
        assert!(checkout.join("linked-git").is_symlink());
        assert_eq!(data["tmux_window"], format!("lab project {handle}"));
        let node = read(dir.join("nodes/n-0001.json"));
        let pane = node["tmux_identity"]["pane_id"].as_str().unwrap();
        assert!(panes.insert(pane.to_owned()));
        wait_until("worker argv", || checkout.join("argv").is_file());
        let bytes = std::fs::read(checkout.join("argv")).unwrap();
        let args: Vec<_> = bytes.split(|&v| v == 0).collect();
        assert_eq!(args[args.len() - 3], b"--");
        assert!(args[args.len() - 2].ends_with(b"-one\nquote '$;\n\n"));
        assert_eq!(
            args.contains(&b"--print".as_slice()),
            harness == "claude" && !interactive
        );
        assert!(!f
            .tmux(&["display-message", "-p", "-t", pane, "#{pane_start_command}"])
            .contains("quote"));
        // An unrelated pane in the worker's own window must survive. Cancel
        // must also preserve the dirty checkout produced by the setup hook.
        let foreign = f.tmux(&[
            "split-window",
            "-d",
            "-P",
            "-F",
            "#{pane_id}",
            "-t",
            pane,
            "/bin/sleep",
            "120",
        ]);
        f.run(&["run", "cancel", run, "--json"]);
        wait_until("worker pane closed", || {
            !f.tmux(&["list-panes", "-s", "-t", SESSION, "-F", "#{pane_id}"])
                .lines()
                .any(|id| id == pane)
        });
        assert_eq!(
            f.tmux(&["display-message", "-p", "-t", &foreign, "#{pane_id}"]),
            foreign
        );
        assert!(checkout.join("ready").is_file());
    }
    let doctor = f.cli().args(["doctor", "--json"]).output().unwrap();
    assert!(!String::from_utf8_lossy(&doctor.stdout).contains("dep.workmux"));
    assert!(String::from_utf8_lossy(&doctor.stdout).contains("dep.git"));
}

#[test]
fn isolated_launch_and_cleanup_use_the_bound_store() {
    let f = Fixture::with_store(true);
    f.script("taskfleet", "#!/bin/sh\nexit 99\n");
    f.script(
        "pi",
        "#!/bin/sh\nset -e\ntaskfleet version --json > argv\nexec /bin/sleep 120\n",
    );
    let output = success(
        f.create("partitioned")
            .args([
                "--worker-launch",
                "direct",
                "--harness",
                "pi",
                "--headless",
                "--notify",
                "taskfleet version --json > \"$TASKFLEET_HOME/notified\"",
            ])
            .output()
            .unwrap(),
    );
    let data = &parse(&output.stdout)["data"];
    let id = data["run_id"].as_str().unwrap();
    let store = f.root.path().join("formats/5");
    let run = store.join("records").join(id);
    assert_eq!(Path::new(data["dir"].as_str().unwrap()), run);
    let checkout = Path::new(data["worktree_path"].as_str().unwrap());
    wait_until("worker's pinned CLI answered", || {
        std::fs::read(checkout.join("argv"))
            .is_ok_and(|bytes| serde_json::from_slice::<Value>(&bytes).is_ok())
    });
    assert_eq!(
        read(checkout.join("argv"))["data"]["state_schema_version"],
        5
    );
    assert!(store
        .join(".stage")
        .join(format!("message-{id}.ts"))
        .is_file());
    let shown = f.run(&["run", "show", id, "--json"]);
    assert_eq!(shown["data"]["manifest"]["run_id"], id);
    assert_eq!(shown["data"]["run_root"], format!("formats/5/records/{id}"));
    let live = &shown["data"]["node_transcripts"][0]["live"];
    assert_eq!(live["anchor"], "state-root");
    assert_eq!(live["availability"], "available");
    let relative = live["path"].as_str().unwrap();
    assert!(relative.starts_with("formats/5/.stage/pi-sessions/"));
    assert!(f.root.path().join(relative).is_file());
    let bin = store.join("bin");
    let saved_bin = store.join("bin-saved");
    std::fs::rename(&bin, &saved_bin).unwrap();
    std::fs::write(&bin, "temporarily unavailable").unwrap();
    f.run(&["run", "cancel", id, "--json"]);
    wait_until("notify reports its unavailable CLI binding", || {
        std::fs::read_to_string(f.root.path().join("logs/taskfleet.log.jsonl"))
            .is_ok_and(|text| text.contains("cannot bind notify hook to run writer"))
    });
    assert!(!std::fs::read_to_string(run.join("events.jsonl"))
        .unwrap()
        .contains("run.notified"));
    std::fs::remove_file(&bin).unwrap();
    std::fs::rename(saved_bin, bin).unwrap();
    wait_until("notify retries using the pinned CLI", || {
        std::fs::read(f.root.path().join("notified"))
            .is_ok_and(|bytes| serde_json::from_slice::<Value>(&bytes).is_ok())
    });
    assert_eq!(
        read(f.root.path().join("notified"))["data"]["state_schema_version"],
        5
    );
    wait_until("isolated control cleanup", || {
        !store
            .join(".stage")
            .join(format!("message-{id}.ts"))
            .exists()
    });
    assert!(!f.root.path().join("runs").join(id).exists());
}

#[test]
fn comparison_base_survives_a_busy_git_config() {
    let f = Fixture::new();
    let competed = f.root.path().join("competed");
    let wrapper = f.script(
        "git-with-busy-config",
        &format!(
            r#"#!/bin/sh
if [ "$1" = config ] && [ "$2" = --local ] && [ ! -e '{marker}' ]; then
    : > '{marker}'
    : > .git/config.lock
    '{git}' "$@"
    code=$?
    /bin/rm .git/config.lock
    exit "$code"
fi
exec '{git}' "$@"
"#,
            git = f.bin.join("git").display(),
            marker = competed.display()
        ),
    );
    let mut cmd = f.create("comparison base");
    let result = success(
        cmd.env("GIT_BIN", wrapper)
            .args(["--worker-launch", "direct", "--harness", "claude"])
            .output()
            .unwrap(),
    );
    assert!(competed.is_file());
    let value = parse(&result.stdout);
    let branch = value["data"]["branch"].as_str().unwrap();
    assert_eq!(
        f.git(&["config", "--get", &format!("branch.{branch}.workmux-base")]),
        "main"
    );
}

#[test]
fn setup_failure_retains_work_and_blocks_same_key() {
    let f = Fixture::new();
    std::fs::write(
        f.repo.join(".workmux.yaml"),
        "post_create: [': > made; exit 42']\n",
    )
    .unwrap();
    let create = || {
        f.create("setup")
            .args([
                "--worker-launch",
                "direct",
                "--harness",
                "claude",
                "--idempotency-key",
                "once",
            ])
            .output()
            .unwrap()
    };
    let failed = create();
    let error = parse(&failed.stderr);
    assert_eq!(error["error"]["code"], "direct_setup_failed");
    let details = &error["error"]["details"];
    assert_eq!(details["delivery"], "unsent");
    assert!(Path::new(details["worktree_path"].as_str().unwrap())
        .join("made")
        .is_file());
    assert!(Path::new(details["intent"].as_str().unwrap()).is_file());
    let replay = parse(&create().stderr);
    assert_eq!(replay["error"]["code"], "direct_creation_retained");
    assert_eq!(replay["error"]["details"]["run_id"], details["run_id"]);
    let bypass = f
        .create("skip setup")
        .args([
            "--worker-launch",
            "direct",
            "--harness",
            "claude",
            "--no-hooks",
        ])
        .output()
        .unwrap();
    let bypass = parse(&success(bypass).stdout);
    assert!(
        !Path::new(bypass["data"]["worktree_path"].as_str().unwrap())
            .join("made")
            .exists()
    );
}

#[test]
fn handshake_timeout_closes_only_the_recorded_pane_and_keeps_dirty_checkout() {
    let f = Fixture::new();
    // Replace only the test pane's command so it cannot acknowledge launch.
    let wrapper = f.script(
        "no-ack-tmux",
        &format!(
            r"#!/usr/bin/env python3
import os, subprocess, sys
args = sys.argv[1:]
if 'new-window' in args:
    args[-2:] = ['/bin/sleep', '120']
    subprocess.run(['{tmux}', *args], check=True)
    # The returned pane is ours even though its session is now renamed.
    subprocess.run(['{tmux}', *args[:args.index('new-window')], 'rename-session', '-t', 'fixture', 'renamed'], check=True)
else:
    os.execv('{tmux}', ['tmux', *args])
",
            tmux = f.tmux.display()
        ),
    );
    let foreign = f.tmux(&[
        "new-window",
        "-d",
        "-P",
        "-F",
        "#{pane_id}",
        "-t",
        SESSION,
        "-n",
        "foreign",
        "/bin/sleep",
        "120",
    ]);
    std::fs::write(f.repo.join(".workmux.yaml"), "post_create: [': > dirty']\n").unwrap();
    let failed = f
        .create("no acknowledgement")
        .env("TMUX_BIN", &wrapper)
        .args(["--worker-launch", "direct", "--harness", "claude"])
        .output()
        .unwrap();
    let error = parse(&failed.stderr);
    assert_eq!(error["error"]["code"], "worker_handshake_timeout");
    let details = &error["error"]["details"];
    assert_eq!(details["delivery"], "uncertain");
    assert_eq!(details["pane_absent_after_rollback"], true);
    let intent = Path::new(details["intent"].as_str().unwrap());
    let pane = read(intent.with_file_name("direct-pane-0.json"))["pane_id"]
        .as_str()
        .unwrap()
        .to_owned();
    assert!(!f
        .tmux(&["list-panes", "-a", "-F", "#{pane_id}"])
        .lines()
        .any(|id| id == pane));
    assert_eq!(details["retry_safe"], false);
    assert!(Path::new(details["worktree_path"].as_str().unwrap())
        .join("dirty")
        .exists());
    assert_eq!(
        f.tmux(&["display-message", "-p", "-t", &foreign, "#{pane_id}"]),
        foreign
    );
}

#[test]
fn recycled_pane_id_on_restarted_server_is_not_owned() {
    let f = Fixture::new();
    let created = success(
        f.create("restart")
            .args([
                "--worker-launch",
                "direct",
                "--interactive",
                "--harness",
                "claude",
            ])
            .output()
            .unwrap(),
    );
    let data = parse(&created.stdout)["data"].clone();
    let run = data["run_id"].as_str().unwrap();
    let dir = Path::new(data["dir"].as_str().unwrap());
    let node = read(dir.join("nodes/n-0001.json"));
    let identity = &node["tmux_identity"];
    f.tmux(&["kill-server"]);
    wait_until("old server down", || {
        std::os::unix::net::UnixStream::connect(&f.socket).is_err()
    });
    if f.socket.exists() {
        std::fs::remove_file(&f.socket).unwrap();
    }
    f.tmux(&[
        "-f",
        "/dev/null",
        "new-session",
        "-d",
        "-s",
        SESSION,
        "/bin/sleep",
        "120",
    ]);
    let foreign = f.tmux(&[
        "new-window",
        "-d",
        "-P",
        "-F",
        "#{pane_id}",
        "-t",
        SESSION,
        "-n",
        data["tmux_window"].as_str().unwrap(),
        "/bin/sleep",
        "120",
    ]);
    assert_eq!(foreign, identity["pane_id"]);
    f.run(&["run", "cancel", run, "--json"]);
    let checkout = Path::new(data["worktree_path"].as_str().unwrap());
    wait_until("cleanup completed", || !checkout.exists());
    assert_eq!(
        f.tmux(&["display-message", "-p", "-t", &foreign, "#{pane_id}"]),
        foreign
    );
}

#[test]
fn concurrent_keyed_create_dispatches_once() {
    let f = Fixture::new();
    let create = || {
        f.create("same request")
            .args([
                "--worker-launch",
                "direct",
                "--harness",
                "claude",
                "--idempotency-key",
                "once",
            ])
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped())
            .spawn()
            .unwrap()
    };
    let a = create();
    let b = create();
    let a = parse(&success(a.wait_with_output().unwrap()).stdout);
    let b = parse(&success(b.wait_with_output().unwrap()).stdout);
    assert_eq!(a["data"]["run_id"], b["data"]["run_id"]);
    assert_ne!(
        a["data"]["idempotent_replay"],
        b["data"]["idempotent_replay"]
    );
    assert_eq!(
        f.tmux(&["list-panes", "-s", "-t", SESSION, "-F", "#{pane_id}"])
            .lines()
            .count(),
        2
    );
}

#[test]
fn killed_creator_cannot_dispatch_or_duplicate_without_a_record() {
    let f = Fixture::new();
    for boundary in [
        "intent",
        "git",
        "setup",
        "window",
        "pane-recorded",
        "release-recorded",
        "released",
        "handshaken",
        "node-recorded",
        "published",
    ] {
        let create = || {
            let mut cmd = f.create(boundary);
            cmd.args([
                "--worker-launch",
                "direct",
                "--harness",
                "claude",
                "--idempotency-key",
                boundary,
            ]);
            cmd
        };
        let before = f.run_dirs_if_any();
        let dead = create()
            .env("TASKFLEET_TEST_DIRECT_CRASH_AT", boundary)
            .output()
            .unwrap();
        assert_eq!(
            dead.status.signal(),
            Some(libc::SIGKILL),
            "{boundary}: {}",
            String::from_utf8_lossy(&dead.stderr)
        );
        let replay = create().output().unwrap();
        if boundary == "published" {
            let rebound = parse(&success(replay).stdout);
            assert_eq!(rebound["data"]["idempotent_replay"], true);
            continue;
        }
        let new_dirs: Vec<_> = f
            .run_dirs()
            .into_iter()
            .filter(|dir| !before.contains(dir))
            .collect();
        assert_eq!(new_dirs.len(), 1, "{boundary}");
        let dir = &new_dirs[0];
        let plan = read(dir.join("direct-launch-0.json"));
        let checkout = Path::new(plan["checkout"].as_str().unwrap());
        let replay = parse(&replay.stderr);
        assert_eq!(
            replay["error"]["code"], "direct_creation_retained",
            "{replay}"
        );
        assert_eq!(replay["error"]["details"]["run_id"], plan["run_id"]);
        if matches!(boundary, "released" | "handshaken" | "node-recorded") {
            wait_until("single worker entry after release", || {
                checkout.join("argv").exists()
            });
            assert!(dir.join("direct-release-0.json").is_file());
        } else {
            assert_eq!(
                dir.join("direct-release-0.json").exists(),
                boundary == "release-recorded"
            );
            assert!(!checkout.join("argv").exists());
        }
    }
}

#[test]
fn resident_continues_in_same_worktree_and_claude_session() {
    let f = Fixture::new();
    f.script(
        "claude",
        r#"#!/bin/sh
if [ -f argv ]; then
    printf '%s\0' "$@" > second
    exec /bin/sleep 120
fi
printf '%s\0' "$@" > argv
while [ ! -f end ]; do /bin/sleep .05; done
"#,
    );
    let created = f
        .create("resident")
        .args([
            "--worker-launch",
            "direct",
            "--harness",
            "claude",
            "--resident",
            "--name",
            "test-resident",
        ])
        .output()
        .unwrap();
    let created = parse(&success(created).stdout);
    let data = &created["data"];
    let run = data["run_id"].as_str().unwrap();
    let dir = Path::new(data["dir"].as_str().unwrap());
    let checkout = Path::new(data["worktree_path"].as_str().unwrap());
    let node_path = dir.join("nodes/n-0001.json");
    let original = read(&node_path);
    f.run(&[
        "node",
        "round-report",
        run,
        "--summary",
        "first round",
        "--json",
    ]);
    std::fs::write(checkout.join("end"), "").unwrap();
    let pane = original["tmux_identity"]["pane_id"].as_str().unwrap();
    wait_until("resident round end", || {
        f.tmux(&["display-message", "-p", "-t", pane, "#{pane_dead}"]) == "1"
    });
    f.run(&["run", "message", run, "next round", "--json"]);
    let resumed = read(&node_path);
    assert_eq!(resumed["worktree_path"], original["worktree_path"]);
    assert_eq!(resumed["claude_session_id"], original["claude_session_id"]);
    let bytes = std::fs::read(checkout.join("second")).unwrap();
    let args: Vec<_> = bytes.split(|&v| v == 0).collect();
    assert!(args.windows(2).any(|p| p[0] == b"--resume"
        && p[1] == original["claude_session_id"].as_str().unwrap().as_bytes()));
    f.run(&["run", "cancel", run, "--json"]);
}

// Run with absolute paths to actual released binaries, without replacing an
// installed executable. The regular gate has no Workmux dependency.
#[test]
#[ignore = "requires TASKFLEET_V028_BIN and WORKMUX_RELEASE_BIN"]
fn old_workmux_loses_flushed_input_but_new_binary_can_attach_merge_cancel_and_clean() {
    let f = Fixture::new();
    let workmux = std::env::var_os("WORKMUX_RELEASE_BIN").unwrap();
    let old = std::env::var_os("TASKFLEET_V028_BIN").unwrap();
    assert!(Path::new(&workmux).is_absolute() && Path::new(&old).is_absolute());
    std::os::unix::fs::symlink(workmux, f.bin.join("workmux")).unwrap();
    // The Workmux pane's readiness shim invokes sh and stty by name.
    std::os::unix::fs::symlink("/bin/sh", f.bin.join("sh")).unwrap();
    std::os::unix::fs::symlink("/bin/stty", f.bin.join("stty")).unwrap();
    let marker = f.root.path().join("flushed");
    let shell = f.script(
        "flush-shell",
        &format!(
            r#"#!/bin/bash
if [[ "$#" = 1 && "$1" = -l && ! -e '{}' ]]; then
    : > '{}'
    /bin/sleep .7
    python3 -c 'import termios; termios.tcflush(0, termios.TCIFLUSH)'
fi
exec /bin/bash --noprofile --norc -i "$@"
"#,
            marker.display(),
            marker.display()
        ),
    );
    f.tmux(&["set-option", "-g", "default-shell", shell.to_str().unwrap()]);
    std::fs::write(
        f.repo.join(".workmux.yaml"),
        "nerdfont: false\nwindow_prefix: 'old-'\n",
    )
    .unwrap();
    let old_create = |title: &str| {
        f.binary(&old)
            .args([
                "run",
                "create",
                "--kind",
                "spinoff",
                "--interactive",
                "--harness",
                "claude",
                "--title",
                title,
                "--task",
                "fixture",
                "--tmux-session",
                SESSION,
                "--agent-startup-timeout",
                "3",
                "--json",
            ])
            .output()
            .unwrap()
    };
    let failed = old_create("lost input");
    assert_eq!(
        parse(&failed.stderr)["error"]["code"],
        "worker_handshake_timeout",
        "{}",
        String::from_utf8_lossy(&failed.stderr)
    );
    assert!(marker.is_file());
    // Workmux launches now get past the one-shot flush. Create both legacy
    // runs before invoking the new writer at all: schema upgrades are not a
    // promise of old-binary forwards compatibility.
    let legacy = [("legacy merge", "merge"), ("legacy cancel", "cancel")]
        .map(|(title, settlement)| (parse(&success(old_create(title)).stdout), settlement));
    common::reap_supervisors_under(f.root.path());
    for (created, settlement) in legacy {
        let id = created["data"]["run_id"].as_str().unwrap();
        let dir = Path::new(created["data"]["dir"].as_str().unwrap());
        let checkout = Path::new(created["data"]["worktree_path"].as_str().unwrap());
        assert_eq!(read(dir.join("manifest.json"))["schema_version"], 3);
        f.run(&["run", "attach", id, "--json"]);
        if settlement == "merge" {
            std::fs::write(checkout.join("landed"), "from the old run\n").unwrap();
            let cwd = checkout.to_str().unwrap();
            f.git(&["-C", cwd, "add", "landed"]);
            f.git(&["-C", cwd, "commit", "-qm", "old run commit"]);
        }
        // The new supervisor cleans up the old Workmux window and checkout.
        f.run(&["run", "reattach", id, "--json"]);
        f.run(&["run", settlement, id, "--json"]);
        wait_until("legacy worktree cleanup", || !checkout.exists());
    }
    assert!(f.repo.join("landed").is_file());
    std::fs::remove_file(&marker).unwrap();
    let direct = f
        .create("bypasses input")
        .args([
            "--worker-launch",
            "direct",
            "--interactive",
            "--harness",
            "claude",
        ])
        .output()
        .unwrap();
    let direct = parse(&success(direct).stdout);
    assert!(!marker.exists(), "direct worker invoked the login shell");
    f.run(&[
        "run",
        "cancel",
        direct["data"]["run_id"].as_str().unwrap(),
        "--json",
    ]);
}

impl Fixture {
    fn run_dirs_if_any(&self) -> Vec<PathBuf> {
        match self.root.path().join(".creating/runs").read_dir() {
            Ok(_) => self.run_dirs(),
            Err(e) if e.kind() == io::ErrorKind::NotFound => Vec::new(),
            Err(e) => panic!("{e}"),
        }
    }
}
