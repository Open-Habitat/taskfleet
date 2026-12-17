#![cfg(target_os = "linux")]

mod common;

use std::io::Write;
use std::os::unix::fs::PermissionsExt;
use std::os::unix::process::ExitStatusExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};

use serde_json::Value;
use taskfleet_core::structured::{
    AttemptChange, AttemptClaim, AttemptEpoch, AttemptTransition, OwnerObservation, ProcessBirth,
    ATTEMPT_TRANSITION,
};
use taskfleet_core::{NodeId, RunPaths};
use uuid::Uuid;

const INPUT: &[u8] = b"private fixture canary\n";
const FIXTURE: &str = "#!/bin/sh\nprintf 'worker entered\n' > .entered\nprintf 'READY\n'\n";

struct Fixture {
    home: common::TestHome,
    repo: PathBuf,
    executable: PathBuf,
    manager: PathBuf,
    preflight: PathBuf,
    manager_log: PathBuf,
    pi: bool,
}

impl Fixture {
    fn new() -> Self {
        let home = common::TestHome::new();
        let root = home.path().canonicalize().unwrap();
        let repo = root.join("repo");
        std::fs::create_dir(&repo).unwrap();
        for args in [
            vec!["init", "-q", "--initial-branch=main"],
            vec![
                "-c",
                "user.name=Alice",
                "-c",
                "user.email=alice@example.org",
                "commit",
                "-q",
                "--allow-empty",
                "-m",
                "initial",
            ],
        ] {
            checked(
                Command::new("git")
                    .current_dir(&repo)
                    .args(args)
                    .env("GIT_CONFIG_GLOBAL", "/dev/null")
                    .output()
                    .unwrap(),
            );
        }
        // Trusted preparation hook leaves evidence we can count after a crash.
        std::fs::write(
            repo.join(".workmux.yaml"),
            "post_create:\n  - echo setup >> .setup-count\n",
        )
        .unwrap();
        let executable = root.join("fixture");
        exec_file(&executable, FIXTURE);
        let manager_log = root.join("manager.log");
        let manager = root.join("systemd-run");
        exec_file(
            &manager,
            r"#!/usr/bin/python3
import json, os, sys
args = sys.argv[1:]
if '--version' in args:
    assert args == ['--user', '--expand-environment=no', '--version']
    print('systemd ' + os.environ.get('FAKE_SYSTEMD_VERSION', '255'))
    sys.exit(0)
assert '--service-type=exec' in args
assert '--property=KillMode=control-group' in args
assert '--property=Restart=no' in args
assert '--property=Delegate=no' in args
assert '--property=TimeoutStopSec=3s' in args
assert '--property=StandardError=null' in args
command = args[args.index('--')+1:]
assert len(command) == 5 and command[1:3] == ['attempt', 'owner']
with open(os.environ['FAKE_MANAGER_LOG'], 'a') as f:
    f.write(json.dumps(args) + '\n')
# Acknowledging StartTransientUnit does not prove a claim or grant retry.
",
        );
        let preflight = root.join("systemctl");
        exec_file(
            &preflight,
            "#!/bin/sh\n[ -z \"$FAKE_NO_MANAGER\" ] || exit 1\nprintf '255.1\\n'\n",
        );
        let this = Self {
            home,
            repo,
            executable,
            manager,
            preflight,
            manager_log,
            pi: false,
        };
        common::create_private_dir_all(&this.root().join("runtime"));
        this
    }

    fn root(&self) -> PathBuf {
        self.home.path().canonicalize().unwrap()
    }

    fn cmd(&self) -> Command {
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_taskfleet"));
        cmd.env("TASKFLEET_HOME", self.root())
            .env("TASKFLEET_TEST_STRUCTURED_HOME", self.root())
            .env("TASKFLEET_TEST_SYSTEMCTL_BIN", &self.preflight)
            .env("HOME", self.root())
            .env("XDG_RUNTIME_DIR", self.root().join("runtime"))
            .env("SYSTEMD_RUN_BIN", &self.manager)
            .env("FAKE_MANAGER_LOG", &self.manager_log)
            .env("TMUX_BIN", "/nonexistent/tmux")
            .env("WORKMUX_BIN", "/nonexistent/workmux")
            .env_remove("TMUX")
            .env_remove("FAKE_NO_MANAGER")
            .env_remove("FAKE_SYSTEMD_VERSION")
            .env_remove("TASKFLEET_TEST_DIRECT_CRASH_AT");
        cmd
    }

    fn create(&self, cut: Option<&str>, no_hooks: bool) -> Output {
        let mut cmd = self.cmd();
        cmd.args(["attempt", "create", "--repo"])
            .arg(&self.repo)
            .args(["--source", "main", "--fixture"])
            .arg(&self.executable)
            .args(["--key", "same-operation"]);
        if let Some(cut) = cut {
            cmd.env("TASKFLEET_TEST_DIRECT_CRASH_AT", cut);
        }
        if no_hooks {
            cmd.arg("--no-hooks");
        }
        if self.pi {
            cmd.arg("--pi-rpc-fixture");
        }
        let mut cmd = cmd
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        cmd.stdin.take().unwrap().write_all(INPUT).unwrap();
        cmd.wait_with_output().unwrap()
    }

    fn publish(&self) -> String {
        assert_eq!(
            self.create(Some("published"), true).status.signal(),
            Some(libc::SIGKILL)
        );
        let output = checked(self.create(None, true));
        let data: Value = serde_json::from_slice(&output.stdout).unwrap();
        assert_eq!(data["phase"], "published");
        data["run_id"].as_str().unwrap().into()
    }

    fn paths(&self, id: &str) -> RunPaths {
        RunPaths::new(self.root().join("runs").join(id), id).unwrap()
    }

    fn node(&self, id: &str) -> taskfleet_core::Node {
        taskfleet_core::read_node(&self.paths(id), &NodeId::parse_str("n-0001").unwrap()).unwrap()
    }
}

fn exec_file(path: &Path, text: &str) {
    std::fs::write(path, text).unwrap();
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o700)).unwrap();
}

fn checked(output: Output) -> Output {
    assert!(
        output.status.success(),
        "{}\n{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    output
}

#[test]
fn creator_death_preserves_one_reservation_and_never_reruns_setup() {
    for cut in [
        "reservation",
        "request",
        "intent",
        "git",
        "setup",
        "manifest",
        "node",
        "delivery-body-written",
        "delivery-file-synced",
        "delivery-directory-synced",
        "delivery-intent",
        "prepared",
        "published",
    ] {
        let f = Fixture::new();
        assert_eq!(
            f.create(Some(cut), false).status.signal(),
            Some(libc::SIGKILL),
            "{cut}"
        );
        let replay = f.create(None, false);
        if cut == "published" {
            checked(replay);
        } else {
            assert!(!replay.status.success());
            assert!(
                String::from_utf8_lossy(&replay.stderr).contains("reserved but not published"),
                "{cut}: {:?}",
                replay.stderr
            );
        }
        assert!(
            !f.manager_log.exists(),
            "{cut}: no owner requested from staging or a lookup"
        );
        let worktrees = f.root().join("repo__worktrees");
        if let Ok(entries) = std::fs::read_dir(worktrees) {
            let entries: Vec<_> = entries.map(|e| e.unwrap().path()).collect();
            assert_eq!(entries.len(), 1, "{cut}");
            assert!(!entries[0].join(".entered").exists());
            let setup = std::fs::read_to_string(entries[0].join(".setup-count")).ok();
            assert_eq!(
                setup.as_deref(),
                (cut != "git").then_some("setup\n"),
                "{cut}"
            );
        }
    }
}

#[test]
fn fixture_requires_opt_in_and_failed_preflight_leaves_the_start_unspent() {
    let f = Fixture::new();
    let refused = f
        .cmd()
        .env_remove("TASKFLEET_TEST_STRUCTURED_HOME")
        .args(["attempt", "create", "--repo"])
        .arg(&f.repo)
        .args(["--source", "main", "--fixture"])
        .arg(&f.executable)
        .args(["--key", "not-opted-in"])
        .stdin(Stdio::null())
        .output()
        .unwrap();
    assert!(!refused.status.success());
    assert!(!f.root().join(".creating").exists());
    let id = f.publish();
    for (flag, value) in [("FAKE_SYSTEMD_VERSION", "253"), ("FAKE_NO_MANAGER", "yes")] {
        let refused = f
            .cmd()
            .env(flag, value)
            .args(["supervise", &id, "--once"])
            .output()
            .unwrap();
        assert!(!refused.status.success());
        assert!(f.node(&id).structured_attempt.unwrap().unit.is_none());
        assert!(!f.manager_log.exists());
    }
    checked(f.cmd().args(["supervise", &id, "--once"]).output().unwrap());
    assert_eq!(
        std::fs::read_to_string(&f.manager_log)
            .unwrap()
            .lines()
            .count(),
        1
    );
}

#[test]
fn supervisor_death_before_or_after_manager_request_never_requests_a_second_unit() {
    for (cut, effects) in [("launch-intent", 0), ("unit-requested", 1)] {
        let f = Fixture::new();
        let id = f.publish();
        let supervisor = f
            .cmd()
            .args(["supervise", &id, "--once"])
            .env("TASKFLEET_TEST_DIRECT_CRASH_AT", cut)
            .output()
            .unwrap();
        assert_eq!(
            supervisor.status.signal(),
            Some(libc::SIGKILL),
            "{cut}: {:?}",
            supervisor.stderr
        );
        checked(f.cmd().args(["supervise", &id, "--once"]).output().unwrap());
        let argv = std::fs::read_to_string(&f.manager_log).unwrap_or_default();
        assert_eq!(argv.lines().count(), effects);
        assert!(!argv.contains("private fixture canary"));
        let events = std::fs::read_to_string(f.paths(&id).events()).unwrap();
        assert_eq!(events.matches("launch-requested").count(), 1);
        assert!(!events.contains("private fixture canary"));
        assert!(f.node(&id).structured_attempt.unwrap().claim.is_none());
    }
}

fn transition(paths: &RunPaths, epoch: &AttemptEpoch, change: AttemptChange) {
    taskfleet_core::append_and_apply_event(
        paths,
        ATTEMPT_TRANSITION,
        Some(&epoch.node_id),
        None,
        serde_json::to_value(AttemptTransition {
            epoch: epoch.clone(),
            change,
        })
        .unwrap(),
    )
    .unwrap();
}

fn birth(pid: u32) -> ProcessBirth {
    let stat = std::fs::read_to_string(format!("/proc/{pid}/stat")).unwrap();
    let fields = stat.rsplit_once(") ").unwrap().1;
    ProcessBirth {
        pid,
        start_ticks: fields
            .split_ascii_whitespace()
            .nth(19)
            .unwrap()
            .parse()
            .unwrap(),
    }
}

#[test]
fn shim_requires_release_and_exact_registered_birth_in_a_published_tree() {
    for behavior in [
        "eof",
        "unregistered",
        "cancelled",
        "registered",
        "pi-pinned",
        "pi-incompatible",
    ] {
        let mut f = Fixture::new();
        f.pi = behavior.starts_with("pi-");
        if f.pi {
            let version = if behavior == "pi-pinned" {
                "1.10.0"
            } else {
                "9.9.9"
            };
            exec_file(
                &f.executable,
                &format!(
                    r"#!/usr/bin/python3
import os, sys
args = sys.argv[1:]
if args == ['--version']:
    assert os.getcwd() == os.environ['HOME']
    print('{version}')
    sys.exit(0)
assert args[:3] == ['--mode', 'rpc', '--session']
assert args[4:] == ['--provider', 'fixture', '--model', 'model', '--no-approve',
    '--no-extensions', '--no-context-files', '--no-prompt-templates', '--no-skills',
    '--no-themes', '--agent-dir', os.path.join(os.environ['HOME'], 'pi-rpc-config')]
assert args[3] == os.path.join(os.environ['HOME'], 'pi-rpc-session.jsonl')
assert 'TASKFLEET_HOME' not in os.environ and 'TMUX' not in os.environ
open('.entered', 'w').close()
"
                ),
            );
        }
        let id = f.publish();
        let paths = f.paths(&id);
        let node = f.node(&id);
        let checkout = node.worktree_path.unwrap();
        if f.pi {
            use sha2::{Digest, Sha256};
            let hash = Sha256::digest(format!("taskfleet-pi-session-v1\0{id}"));
            let session_id = Uuid::from_bytes(hash[..16].try_into().unwrap());
            let header =
                serde_json::json!({"type":"session", "version":3, "id":session_id,"cwd":checkout});
            common::write_private_file(
                &paths.root.join("pi-rpc-session.jsonl"),
                format!("{header}\n").as_bytes(),
            );
            common::create_private_dir_all(&paths.root.join("pi-rpc-config"));
        }
        let entry = PathBuf::from(checkout).join(".entered");
        let epoch = node.structured_attempt.unwrap().epoch;
        let unit = "fixture-held-exec.service".to_owned();
        let inv = Uuid::new_v4();
        transition(
            &paths,
            &epoch,
            AttemptChange::LaunchRequested { unit: unit.clone() },
        );
        transition(
            &paths,
            &epoch,
            AttemptChange::Claimed {
                unit,
                claim: AttemptClaim {
                    invocation_id: inv,
                    boot_id: Uuid::new_v4(),
                    uid: unsafe { libc::geteuid() },
                    owner: birth(std::process::id()),
                },
            },
        );
        let mut child = f
            .cmd()
            .args(["attempt", "held-exec", &id, &epoch.generation.to_string()])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        assert!(!entry.exists());
        if behavior != "unregistered" {
            transition(
                &paths,
                &epoch,
                AttemptChange::ChildRegistered {
                    observation: OwnerObservation {
                        invocation_id: inv,
                        seq: 1,
                    },
                    child: birth(child.id()),
                },
            );
        }
        if behavior == "cancelled" {
            checked(f.cmd().args(["attempt", "cancel", &id]).output().unwrap());
        }
        let mut input = child.stdin.take().unwrap();
        if behavior != "eof" {
            input.write_all(b"X").unwrap();
        }
        drop(input);
        let output = child.wait_with_output().unwrap();
        assert_eq!(
            output.status.success(),
            matches!(behavior, "registered" | "pi-pinned"),
            "{behavior}: {:?}",
            String::from_utf8_lossy(&output.stderr)
        );
        assert_eq!(
            entry.exists(),
            matches!(behavior, "registered" | "pi-pinned")
        );
    }
}
