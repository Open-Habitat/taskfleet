//! Shared integration-test fixtures.
//!
//! [`TestHome`] is a `TempDir`-backed `TASKFLEET_HOME` that reaps every
//! supervisor process spawned beneath it when it drops, so the test suite
//! never leaks `taskfleet supervise` processes
//! (issue: supervise-test-teardown-leak).
//!
//! `#![allow(dead_code)]` because each integration-test binary compiles this
//! module independently and uses only the subset it needs.
#![allow(dead_code)]

use std::ops::Deref;
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::time::{Duration, Instant};

use tempfile::TempDir;

/// Native-spawn fake executables for integration tests. Unlike the removed
/// `TASKFLEET_CREATE_SH` seam, these exercise Taskfleet's production materializer:
/// typed git/workmux/tmux argv, generated launcher, PID handshake, and cleanup.
/// Resolve Git before a test strips PATH. Avoid depending on `which`, which a
/// bare CI runner need not provide, and never fall back to the user's repo.
pub fn fixture_git_binary() -> PathBuf {
    std::env::var_os("PATH")
        .into_iter()
        .flat_map(|path| std::env::split_paths(&path).collect::<Vec<_>>())
        .map(|dir| dir.join("git"))
        .find(|path| path.is_file())
        .expect("Git is required for disposable worktree tests")
}

pub struct NativeSpawnTools {
    dir: TempDir,
    repo: TempDir,
    worktrees: Mutex<Vec<PathBuf>>,
}

impl NativeSpawnTools {
    pub fn new() -> Self {
        use std::os::unix::fs::PermissionsExt as _;
        let dir = TempDir::new().expect("native spawn tools tempdir");
        let repo = TempDir::new().expect("native spawn disposable repository");
        let init = std::process::Command::new("git")
            .args(["init", "-q", "-b", "main"])
            .current_dir(repo.path())
            .status()
            .expect("start git for disposable repository");
        assert!(
            init.success(),
            "initialize disposable native-spawn repository"
        );
        let commit = std::process::Command::new("git")
            .args([
                "-c",
                "user.name=Taskfleet Test",
                "-c",
                "user.email=taskfleet@example.invalid",
                "commit",
                "--allow-empty",
                "-qm",
                "fixture base",
            ])
            .current_dir(repo.path())
            .status()
            .expect("start git commit for disposable repository");
        assert!(commit.success(), "commit disposable native-spawn base");
        let write = |name: &str, body: &str| {
            let path = dir.path().join(name);
            std::fs::write(&path, body).unwrap();
            std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
            path
        };
        write(
            "tmux",
            r#"#!/bin/sh
# This is a complete private fake server: its socket and inventory live only
# under NativeSpawnTools' cryptographically unique TempDir.
if [ "$1" = "-u" ]; then shift; fi
if [ "$1" = "-N" ]; then shift; fi
if [ "$1" = "-S" ]; then shift 2; fi
case "$1" in
  show-options|set-option) exit 0 ;;
  new-session|has-session) : > "$NATIVE_TEST_TMUX_STATE"; exit 0 ;;
  rename-window) exit 97 ;; # workmux, not Taskfleet, owns display naming
  kill-window|kill-session) /bin/rm -f "$NATIVE_TEST_TMUX_STATE"; exit 0 ;;
  respawn-pane|new-window)
    if [ -n "${NATIVE_TEST_ABORT_RESUME_GATE:-}" ]; then
      : > "$NATIVE_TEST_ABORT_RESUME_GATE/ready"
      i=0
      while [ ! -f "$NATIVE_TEST_ABORT_RESUME_GATE/abort" ] && [ "$i" -lt 200 ]; do
        /bin/sleep 0.05; i=$((i + 1))
      done
      exit 98
    fi
    # Resident resume (ADR 0003): run the trailing `<launcher> <message>` in
    # the requested directory, like a pane process with TMUX_PANE set.
    shift; dir=.
    while [ "$#" -gt 2 ]; do
      case "$1" in
        -c) dir=$2; shift 2 ;;
        -t|-n) shift 2 ;;
        *) shift ;;
      esac
    done
    printf '%s' "$NATIVE_TEST_WORKMUX_CONFIGURED_WINDOW_NAME" > "$NATIVE_TEST_WINDOW_NAME_STATE"
    : > "$NATIVE_TEST_TMUX_STATE"
    cd "$dir" || exit 1
    TMUX_PANE=%77 "$1" "$2" </dev/null >>"$NATIVE_TEST_AGENT_STDOUT" 2>>"$NATIVE_TEST_AGENT_STDERR" &
    pid=$!
    echo "$pid" > "$NATIVE_TEST_AGENT_PID"
    /bin/ps -o lstart= -p "$pid" > "$NATIVE_TEST_AGENT_START"
    printf '%%77\n'
    exit 0 ;;
  display-message)
    case "$*" in
      *'#{window_id}') [ -f "$NATIVE_TEST_TMUX_STATE" ] && printf '@77\n'; exit 0 ;;
    esac
    case " $* " in
      *" -t "*) printf '%s\t%s\t@77\t%s\t%s\t%s\n' "$NATIVE_TEST_TMUX_SOCKET" "${NATIVE_TEST_SESSION:-headless}" "$(/bin/cat "$NATIVE_TEST_WINDOW_NAME_STATE")" "${NATIVE_TEST_TMUX_SERVER_PID:-}" "${NATIVE_TEST_TMUX_SERVER_MARKER:-}" ;;
      *) printf '%s\n' "${NATIVE_TEST_SESSION:-fixture}" ;;
    esac
    exit 0 ;;
  list-windows) [ -f "$NATIVE_TEST_TMUX_STATE" ] && printf '@77\n'; exit 0 ;;
  list-panes)
    if [ -f "$NATIVE_TEST_TMUX_STATE" ]; then
      printf '%s\t%s\n' "$NATIVE_TEST_WORKTREE" "$NATIVE_TEST_WORKTREE"
    fi
    exit 0 ;;
  pipe-pane) exit 0 ;;
  capture-pane)
    # Opt-in realism: a closed window has no pane to capture.
    if [ -n "${NATIVE_TEST_CAPTURE_PANE_MISSING:-}" ] || { [ -n "${NATIVE_TEST_CAPTURE_REQUIRES_WINDOW:-}" ] && [ ! -f "$NATIVE_TEST_TMUX_STATE" ]; }; then
      echo "can't find pane" >&2; exit 1
    fi
    printf 'fixture final pane\n'
    exit 0 ;;
esac
exit 1
"#,
        );
        write(
            "workmux",
            r#"#!/bin/sh
# Auto-retry creates a fresh worktree before releasing the stale one.
if [ -n "${NATIVE_TEST_RETRY_PATHS:-}" ]; then
  case "${2:-}" in *-r[0-9]*) NATIVE_TEST_WORKTREE="$NATIVE_TEST_WORKTREE-retry";; esac
fi
case "$1" in
  add)
    /bin/pwd -P > "$NATIVE_TEST_WORKMUX_CWD"
    printf '%s' "$NATIVE_TEST_WORKMUX_CONFIGURED_WINDOW_NAME" > "$NATIVE_TEST_WINDOW_NAME_STATE"
    shift; branch=$1; shift; agent=; prompt=; base=HEAD
    while [ "$#" -gt 0 ]; do
      case "$1" in
        -a) agent=$2; shift 2 ;;
        -P) prompt=$2; shift 2 ;;
        --base) base=$2; shift 2 ;;
        *) shift ;;
      esac
    done
    "$GIT_BIN" -C "$NATIVE_TEST_REPO" worktree add -q -b "$branch" "$NATIVE_TEST_WORKTREE" "$base" || exit 1
    # Like workmux, keep per-worktree metadata under the checkout's basename.
    "$GIT_BIN" -C "$NATIVE_TEST_REPO" config "workmux.worktree.$(/usr/bin/basename "$NATIVE_TEST_WORKTREE").mode" window || exit 1
    text=$(/bin/cat "$prompt")
    # Model a persistent tmux server with an independently stale environment.
    if [ -n "${NATIVE_TEST_SERVER_CREATOR_SESSION:-}" ]; then
      export TASKFLEET_CREATOR_SESSION="$NATIVE_TEST_SERVER_CREATOR_SESSION"
    fi
    if [ "${NATIVE_TEST_STALE_ROUTE:-}" = 1 ]; then
      export ANTHROPIC_BASE_URL=https://stale.example.invalid CLAUDE_CONFIG_DIR=/stale-config
    fi
    if [ -n "${NATIVE_TEST_SERVER_PI_AGENT_DIR:-}" ]; then
      export PI_CODING_AGENT_DIR="$NATIVE_TEST_SERVER_PI_AGENT_DIR"
    fi
    cd "$NATIVE_TEST_WORKTREE" || exit 1
    : > "$NATIVE_TEST_TMUX_STATE"
    # Workmux may open a pane successfully while shell init drops its input.
    if [ "${NATIVE_TEST_SKIP_DISPATCH:-}" = 1 ]; then
      if [ "${NATIVE_TEST_DIRTY_HOOK:-}" = 1 ]; then printf 'hook output\n' > hook-output; fi
      exit 0
    fi
    if [ -n "${NATIVE_TEST_SKIP_FIRST_DISPATCH:-}" ] && [ ! -e "$NATIVE_TEST_SKIP_FIRST_DISPATCH" ]; then
      : > "$NATIVE_TEST_SKIP_FIRST_DISPATCH"
      exit 0
    fi
    if [ -n "${NATIVE_TEST_DELAY_FIRST_DISPATCH:-}" ] && [ ! -e "$NATIVE_TEST_DELAY_FIRST_DISPATCH" ]; then
      : > "$NATIVE_TEST_DELAY_FIRST_DISPATCH"
      (
        i=0
        while [ ! -e "${NATIVE_TEST_CLOSE_STARTED:-/nonexistent}" ] && [ "$i" -lt 500 ]; do
          /bin/sleep 0.01; i=$((i + 1))
        done
        /bin/sleep 0.05
        TMUX_PANE="${NATIVE_TEST_LAUNCH_PANE:-%77}" "$agent" -- "$text" </dev/null >>"$NATIVE_TEST_AGENT_STDOUT" 2>>"$NATIVE_TEST_AGENT_STDERR"
      ) </dev/null >>"$NATIVE_TEST_AGENT_STDOUT" 2>>"$NATIVE_TEST_AGENT_STDERR" &
      exit 0
    fi
    TMUX_PANE="${NATIVE_TEST_LAUNCH_PANE:-%77}" "$agent" -- "$text" </dev/null >"$NATIVE_TEST_AGENT_STDOUT" 2>"$NATIVE_TEST_AGENT_STDERR" &
    pid=$!
    echo "$pid" > "$NATIVE_TEST_AGENT_PID"
    /bin/ps -o lstart= -p "$pid" > "$NATIVE_TEST_AGENT_START"
    exit 0 ;;
  path) printf '%s\n' "$NATIVE_TEST_WORKTREE"; exit 0 ;;
  close)
    if [ -n "${NATIVE_TEST_CLOSE_STARTED:-}" ]; then
      : > "$NATIVE_TEST_CLOSE_STARTED"
      /bin/sleep 0.4
    fi
    if [ "${NATIVE_TEST_CLOSE_LEAVES_PANE:-}" = 1 ]; then exit 0; fi
    if [ -f "$NATIVE_TEST_AGENT_PID" ]; then kill "$(/bin/cat "$NATIVE_TEST_AGENT_PID")" 2>/dev/null || true; fi
    /bin/rm -f "$NATIVE_TEST_TMUX_STATE"
    exit 0 ;;
  remove)
    # Faithful to workmux's cleanup: it prunes every registration in the
    # repository, which is why Taskfleet must never call it.
    if [ -f "$NATIVE_TEST_AGENT_PID" ]; then kill "$(/bin/cat "$NATIVE_TEST_AGENT_PID")" 2>/dev/null || true; fi
    "$GIT_BIN" -C "$NATIVE_TEST_REPO" worktree remove --force "$NATIVE_TEST_WORKTREE" || exit 1
    "$GIT_BIN" -C "$NATIVE_TEST_REPO" worktree prune || exit 1
    "$GIT_BIN" -C "$NATIVE_TEST_REPO" config --remove-section "workmux.worktree.$(/usr/bin/basename "$NATIVE_TEST_WORKTREE")" 2>/dev/null
    exit 0 ;;
esac
exit 1
"#,
        );
        Self {
            dir,
            repo,
            worktrees: Mutex::new(Vec::new()),
        }
    }

    /// Return an unambiguously fixture-owned worktree path. Cleanup is allowed
    /// to force-remove only paths constructed through this method.
    pub fn worktree(&self, name: &str) -> PathBuf {
        assert!(
            !name.is_empty() && !name.contains('/') && name != "." && name != "..",
            "native fixture worktree name must be one safe path component"
        );
        self.dir.path().join("worktrees").join(name)
    }

    pub fn repo_path(&self) -> &Path {
        self.repo.path()
    }

    pub fn workmux_cwd_path(&self) -> PathBuf {
        self.dir.path().join("workmux.cwd")
    }

    /// Path to one of the fixture's fake tools (e.g. `workmux`, `tmux`).
    pub fn tool_path(&self, name: &str) -> PathBuf {
        self.dir.path().join(name)
    }

    pub fn configure(&self, command: &mut std::process::Command, worktree: &Path, session: &str) {
        #[cfg(target_os = "linux")]
        configure_linux_units(command, self.dir.path());
        let owned_root = self.dir.path().join("worktrees");
        assert!(
            worktree.starts_with(&owned_root),
            "native fixture refuses non-owned worktree path {} (root {})",
            worktree.display(),
            owned_root.display()
        );
        self.worktrees.lock().unwrap().push(worktree.to_path_buf());
        // Every production-path test that did not deliberately select another
        // disposable cwd runs from this fixture's real throwaway repository.
        // The explicit dependency fakes cannot touch the developer's repository
        // or default tmux server.
        if command.get_current_dir().is_none() {
            command.current_dir(self.repo.path());
        }
        command
            // Materialized tests must never inherit placement from the developer
            // shell or CI runner. Each create call must declare its isolated
            // `--headless` / `--tmux-session` placement through the public CLI.
            // Stripping TMUX here makes an omitted flag fail deterministically.
            .env_remove("TMUX")
            // Resolver tests opt in with a fixture after configuring the command.
            .env_remove("TASKFLEET_MODEL_RESOLVER")
            .env("GIT_BIN", fixture_git_binary())
            .env("NATIVE_TEST_REPO", self.repo.path())
            .env("TMUX_BIN", self.dir.path().join("tmux"))
            .env("WORKMUX_BIN", self.dir.path().join("workmux"))
            .env("NATIVE_TEST_WORKTREE", worktree)
            .env("NATIVE_TEST_SESSION", session)
            .env("NATIVE_TEST_AGENT_PID", self.dir.path().join("agent.pid"))
            .env(
                "NATIVE_TEST_AGENT_START",
                self.dir.path().join("agent.start"),
            )
            .env("NATIVE_TEST_TMUX_SOCKET", self.dir.path().join("tmux.sock"))
            .env("NATIVE_TEST_WORKMUX_CWD", self.workmux_cwd_path())
            // The fake workmux resolves this configured name and publishes it
            // through the fake tmux server. It is intentionally not a real
            // project's configured prefix.
            .env(
                "NATIVE_TEST_WORKMUX_CONFIGURED_WINDOW_NAME",
                "🧪 wm-owned-window",
            )
            .env(
                "NATIVE_TEST_WINDOW_NAME_STATE",
                self.dir.path().join("window-name.state"),
            )
            .env("NATIVE_TEST_TMUX_STATE", self.dir.path().join("tmux.state"))
            .env(
                "NATIVE_TEST_AGENT_STDOUT",
                self.dir.path().join("agent.stdout"),
            )
            .env(
                "NATIVE_TEST_AGENT_STDERR",
                self.dir.path().join("agent.stderr"),
            );
    }

    pub fn agent_stderr(&self) -> std::path::PathBuf {
        self.dir.path().join("agent.stderr")
    }
}

impl Drop for NativeSpawnTools {
    fn drop(&mut self) {
        // Assertion panics and failed/timeout paths still arrive here. Only an
        // identity-matching process recorded inside our private root may be
        // signalled; a recycled PID is left alone.
        let pid_path = self.dir.path().join("agent.pid");
        let start_path = self.dir.path().join("agent.start");
        if let (Some(pid), Ok(expected)) = (
            read_first_token_pid(&pid_path),
            std::fs::read_to_string(&start_path),
        ) {
            let actual = std::process::Command::new("/bin/ps")
                .args(["-o", "lstart=", "-p", &pid.to_string()])
                .output()
                .ok()
                .map(|out| String::from_utf8_lossy(&out.stdout).into_owned());
            if actual.as_deref() == Some(expected.as_str()) {
                unsafe { libc::kill(pid, libc::SIGTERM) };
            }
        }

        // These paths came from this fixture, not production state. Record
        // diagnostics before the TempDirs force-remove any failed-test residue.
        for path in self.worktrees.get_mut().unwrap().iter() {
            if path.exists() {
                eprintln!(
                    "native-spawn fixture cleanup: removing owned worktree {}",
                    path.display()
                );
                let _ = std::fs::remove_dir_all(path);
            }
        }
        let _ = std::fs::remove_file(self.dir.path().join("tmux.state"));
    }
}

/// Grace period between the polite SIGTERM and the SIGKILL escalation for a
/// supervisor that does not exit promptly.
const REAP_GRACE: Duration = Duration::from_secs(2);

/// A `TempDir` used as `TASKFLEET_HOME` that reaps the supervisor
/// processes spawned beneath it on drop.
///
/// `run create` (and `run reattach`) spawn a top-level supervisor that
/// double-forks and `setsid`s into its own session, reparenting to init — it
/// is therefore *not* a child of the test process (so `waitpid` cannot reap
/// it) and lives outside the test's own process group (so a harness-wide
/// `killpg` can never reach it). The authoritative handle is the PID each
/// supervisor writes into `<run-dir>/supervisor.pid`; on drop we scan every
/// run dir under the home and reap each still-live supervisor.
///
/// Derefs to the inner [`TempDir`] so existing helpers that take `&TempDir`
/// (and `home.path()`) keep working unchanged. The reap happens in
/// [`Drop::drop`] *before* the inner `TempDir` field is dropped, so the run
/// dirs — and their pid files — still exist when we read them.
pub struct TestHome {
    dir: TempDir,
}

impl TestHome {
    /// Create a fresh temp home. Panics on failure (a test cannot proceed
    /// without an isolated home), mirroring the previous
    /// `TempDir::new().unwrap()` call sites. The home is 0700 like a real
    /// state root, whatever the caller's umask.
    pub fn new() -> Self {
        Self {
            dir: private_tempdir(),
        }
    }
}

/// A temporary directory with mode 0700 regardless of the caller's umask.
///
/// `TempDir::new()` creates `0o777 & !umask`, so a fixture that production
/// later checks for privacy (state roots, runtime directories, the Pi session
/// path) would pass under umask 077 and fail under the common 0002. Fixtures
/// that need a private directory use this instead.
pub fn private_tempdir() -> TempDir {
    use std::os::unix::fs::PermissionsExt;
    let dir = TempDir::new().expect("create private temp dir");
    std::fs::set_permissions(dir.path(), std::fs::Permissions::from_mode(0o700))
        .expect("chmod private temp dir 0700");
    dir
}

/// Create `path` and any missing parents with mode 0700, independent of the
/// caller's umask.
pub fn create_private_dir_all(path: &Path) {
    use std::os::unix::fs::DirBuilderExt;
    std::fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(path)
        .expect("create private dir");
}

/// Write `contents` to `path` with mode 0600, independent of the caller's
/// umask.
pub fn write_private_file(path: &Path, contents: impl AsRef<[u8]>) {
    use std::os::unix::fs::PermissionsExt;
    std::fs::write(path, contents).expect("write private file");
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600))
        .expect("chmod private file 0600");
}

impl Default for TestHome {
    fn default() -> Self {
        Self::new()
    }
}

impl Deref for TestHome {
    type Target = TempDir;
    fn deref(&self) -> &TempDir {
        &self.dir
    }
}

impl Drop for TestHome {
    fn drop(&mut self) {
        reap_supervisors_under(self.dir.path());
        // `self.dir` (the TempDir) drops *after* this body, removing the tree.
    }
}

/// SIGTERM, then — after [`REAP_GRACE`] — SIGKILL every live supervisor whose
/// pid file lives under `<home>/runs/*/supervisor.pid`.
pub fn reap_supervisors_under(home: &Path) {
    // Only signal pids that are genuinely *our* detached supervisor processes
    // (command line names `taskfleet supervise`). A `supervisor.pid` file
    // can hold an unrelated pid — e.g. `run_error_envelopes` parks the test's
    // own pid to exercise the "supervisor already running" refusal — and a pid
    // can be recycled to a stranger after the supervisor exits; signalling
    // either would be a serious bug (we would SIGTERM the test runner itself).
    let pids: Vec<libc::pid_t> = scan_supervisor_pids(home)
        .into_iter()
        .filter(|&p| is_supervisor_process(p))
        .collect();
    if pids.is_empty() {
        return;
    }
    let our_pgid = unsafe { libc::getpgrp() };
    // Phase 1 — polite signal. A detached supervisor lives in its own session
    // (pgid != ours), so signal the whole process group and take down anything
    // it forked (child supervisors, create.sh helpers). A supervisor that is
    // *not* detached still shares our group, so signal only its pid — never
    // the group, or we would SIGTERM the test runner itself.
    for &pid in &pids {
        if process_gone(pid) {
            continue;
        }
        signal_target(pid, our_pgid, libc::SIGTERM);
    }
    // Phase 2 — escalate to SIGKILL on any that ignored SIGTERM. Identity-safe:
    // the moment `kill(pid, 0)` reports the pid gone or recycled to another
    // owner we stop, so we never SIGKILL a stranger.
    let deadline = Instant::now() + REAP_GRACE;
    for &pid in &pids {
        while !process_gone(pid) {
            if Instant::now() >= deadline {
                signal_target(pid, our_pgid, libc::SIGKILL);
                break;
            }
            std::thread::sleep(Duration::from_millis(20));
        }
    }
}

/// Signal `pid`'s detached process group when it has one distinct from ours,
/// otherwise just the pid. `getpgid` failing (e.g. the pid just exited) falls
/// back to a per-pid signal.
fn signal_target(pid: libc::pid_t, our_pgid: libc::pid_t, sig: libc::c_int) {
    let group = unsafe { libc::getpgid(pid) };
    if group > 1 && group != our_pgid {
        // Detached session created by the supervisor's `setsid`: the group
        // holds only its own lineage, so a group-wide signal is safe.
        unsafe { libc::kill(-group, sig) };
    } else {
        unsafe { libc::kill(pid, sig) };
    }
}

/// True once `pid` no longer names a process we may signal: `kill(pid, 0)`
/// fails with `ESRCH` (gone) or `EPERM` (recycled to another owner). Either
/// way our supervisor is gone and we must not escalate a signal to whatever
/// now holds the pid.
fn process_gone(pid: libc::pid_t) -> bool {
    unsafe { libc::kill(pid, 0) != 0 }
}

/// True iff `pid` names a live `taskfleet supervise <run-id>` process.
/// Matched via `ps`
/// (portable across macOS and Linux), so a parked test pid or recycled unrelated
/// pid is never mistaken for a supervisor. The `" supervise"` argument also
/// distinguishes the `supervise_gates` test binary from the actual subcommand.
fn is_supervisor_process(pid: libc::pid_t) -> bool {
    let Ok(out) = std::process::Command::new("ps")
        .args(["-o", "command=", "-p", &pid.to_string()])
        .output()
    else {
        return false;
    };
    if !out.status.success() {
        return false;
    }
    let command = String::from_utf8_lossy(&out.stdout);
    command.contains("taskfleet supervise")
}

/// Collect the deduplicated, positive supervisor PIDs recorded under
/// `<home>/runs/*/supervisor.pid`.
fn scan_supervisor_pids(home: &Path) -> Vec<libc::pid_t> {
    let mut pids = Vec::new();
    let stores = [
        home.join("runs"),
        home.join("formats/4/records"),
        home.join("formats/5/records"),
    ];
    let entries = stores
        .into_iter()
        .filter_map(|dir| std::fs::read_dir(dir).ok());
    for entry in entries.flatten().flatten() {
        let pid_file = entry.path().join("supervisor.pid");
        if let Some(pid) = read_first_token_pid(&pid_file) {
            if pid > 0 && !pids.contains(&pid) {
                pids.push(pid);
            }
        }
    }
    pids
}

/// Read the first whitespace-delimited token of a pid file as a `pid_t`. The
/// file holds `"<pid> <start_time>"` (or a legacy bare `"<pid>"`).
fn read_first_token_pid(path: &Path) -> Option<libc::pid_t> {
    let s = std::fs::read_to_string(path).ok()?;
    s.split_whitespace().next()?.parse::<libc::pid_t>().ok()
}

/// Explicit fake user-manager boundary for bare CI. This tests service argv,
/// `sd_notify` readiness and error propagation, NOT cgroup independence. The
/// real disposable-service test is scripts/linux-lifetime-smoke.py.
#[cfg(target_os = "linux")]
pub fn configure_linux_units(command: &mut std::process::Command, home: &Path) {
    use std::os::unix::fs::PermissionsExt;
    let runtime = home.join("unit-runtime");
    std::fs::create_dir_all(&runtime).unwrap();
    std::fs::set_permissions(&runtime, std::fs::Permissions::from_mode(0o700)).unwrap();
    let stub = runtime.join("systemd-run");
    std::fs::write(&stub, include_str!("systemd-run-stub.py")).unwrap();
    std::fs::set_permissions(&stub, std::fs::Permissions::from_mode(0o755)).unwrap();
    command
        .env("XDG_RUNTIME_DIR", runtime)
        .env("SYSTEMD_RUN_BIN", stub);
}
