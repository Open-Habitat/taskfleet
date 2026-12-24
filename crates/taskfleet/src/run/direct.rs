//! Direct local materialization. Git side effects follow a durable intent.
//! The tmux pane runs a bounded gate until its exact identity is on disk.
//! An incomplete attempt is evidence, not permission to start another worker
//! or remove the checkout; only the pane we can still prove we own is closed.

use std::io::{self, Write as _};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::Duration;

use serde::{Deserialize, Serialize};
use serde_json::json;
use taskfleet_core::{AgentSelection, TmuxIdentity};

use super::spawn::{self, AgentLauncher, LaunchFailure, LaunchGate, SpawnOutcome, SpawnRequest};
use crate::error::CliError;
use crate::git::repo::Git;

#[derive(Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Plan {
    run_id: String,
    attempt: u32,
    repo: PathBuf,
    pub source: String,
    pub base: String,
    pub branch: String,
    pub checkout: String,
}

#[derive(Debug)]
pub(crate) struct DirectOutcome {
    pub(super) plan: Plan,
    ledger: PathBuf,
    pane: Option<TmuxIdentity>,
    worker: Option<(u32, String)>,
    delivery: &'static str,
}

impl DirectOutcome {
    pub(super) fn commit(&mut self) {
        self.pane = None;
        self.worker = None;
    }

    pub(crate) fn provenance(&self) -> (&str, &str) {
        (&self.plan.source, &self.plan.base)
    }

    pub(crate) fn failure(&mut self, e: CliError) -> CliError {
        let (closed, worker_stopped) = self.close();
        let message = format!(
            "{}; direct attempt retained at {}; inspect the recorded checkout and pane before retrying",
            e.message, self.ledger.display()
        );
        CliError { message, ..e }.with_details(json!({
            "run_id": self.plan.run_id, "attempt": self.plan.attempt, "intent": self.ledger,
            "branch": self.plan.branch, "worktree_path": self.plan.checkout,
            "setup_log": self.ledger.with_extension("setup.log").is_file().then(|| self.ledger.with_extension("setup.log")),
            "delivery": self.delivery, "pane_absent_after_rollback": closed,
            "identified_worker_stopped": worker_stopped, "retry_safe": false,
        }))
    }

    fn close(&mut self) -> (Option<bool>, Option<bool>) {
        let closed = self.pane.take().map(|pane| {
            crate::session::close_exact_pane(&crate::multiplexer::tmux::tmux_bin(), &pane)
        });
        let stopped = self
            .worker
            .take()
            .map(|(pid, start)| super::worker::stop_identified_worker(pid, &start).is_ok());
        (closed, stopped)
    }
}

impl Drop for DirectOutcome {
    fn drop(&mut self) {
        self.close();
    }
}

#[derive(Default, Deserialize)]
struct Setup {
    window_prefix: Option<String>,
    #[serde(default)]
    post_create: Vec<String>,
}

impl Setup {
    fn load(repo: &Path) -> Result<Self, CliError> {
        let path = repo.join(".workmux.yaml");
        let bytes = match std::fs::read(&path) {
            Ok(bytes) => bytes,
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(Self::default()),
            Err(e) => return Err(io_error(&path, e)),
        };
        let setup: Self = serde_norway::from_slice::<Option<Self>>(&bytes)
            .map_err(|e| {
                CliError::user("invalid_direct_setup", format!("{}: {e}", path.display()))
            })?
            .unwrap_or_default();
        if setup
            .window_prefix
            .as_deref()
            .is_some_and(|s| s.chars().any(char::is_control))
        {
            return Err(CliError::user(
                "invalid_direct_setup",
                "window_prefix contains a control character",
            ));
        }
        if setup
            .post_create
            .iter()
            .any(|hook| hook.trim().is_empty() || hook.contains('\0'))
        {
            return Err(CliError::user(
                "invalid_direct_setup",
                "post_create contains a blank command or NUL",
            ));
        }
        Ok(setup)
    }

    fn run(&self, plan: &Plan, main: &Path, handle: &str, log: &Path) -> Result<(), CliError> {
        use std::os::unix::fs::OpenOptionsExt as _;
        // Direct launch does not load Workmux's global config.
        let mut hooks = self
            .post_create
            .iter()
            .enumerate()
            .filter(|(_, hook)| *hook != "<global>")
            .peekable();
        if hooks.peek().is_none() {
            return Ok(());
        }
        let file = std::fs::OpenOptions::new()
            .create_new(true)
            .write(true)
            .mode(0o600)
            .open(log)
            .map_err(|e| io_error(log, e))?;
        for (index, hook) in hooks {
            let clone_log = || {
                file.try_clone()
                    .map(Stdio::from)
                    .map_err(|e| io_error(log, e))
            };
            let status = Command::new("bash")
                .arg("-c")
                .arg(hook)
                .current_dir(&plan.checkout)
                .env("WM_HANDLE", handle)
                .env("WM_WORKTREE_PATH", &plan.checkout)
                .env("WM_PROJECT_ROOT", main)
                .env("WM_CONFIG_DIR", &plan.checkout)
                .stdin(Stdio::null())
                .stderr(clone_log()?)
                .stdout(clone_log()?)
                .status()
                .map_err(|e| {
                    CliError::system(
                        "direct_setup_failed",
                        format!("start post_create command {}: {e}", index + 1),
                    )
                })?;
            if !status.success() {
                return Err(CliError::user(
                    "direct_setup_failed",
                    format!("post_create command {} exited with {status}", index + 1),
                ));
            }
        }
        Ok(())
    }
}

pub(super) fn intent(dir: &Path, attempt: u32) -> PathBuf {
    dir.join(format!("direct-launch-{attempt}.json"))
}

fn io_error(path: &Path, e: io::Error) -> CliError {
    CliError::system("direct_io_failed", format!("{}: {e}", path.display()))
}

fn record(path: &Path, value: &impl Serialize) -> Result<(), CliError> {
    let parent = path.parent().expect("direct launch record has a parent");
    let mut temp = tempfile::NamedTempFile::new_in(parent).map_err(|e| io_error(path, e))?;
    serde_json::to_writer(&mut temp, value).map_err(|e| {
        CliError::system("direct_record_failed", format!("{}: {e}", path.display()))
    })?;
    temp.write_all(b"\n")
        .and_then(|()| temp.as_file().sync_all())
        .map_err(|e| io_error(path, e))?;
    temp.persist_noclobber(path)
        .map_err(|e| io_error(path, e.error))?;
    // The creation directory itself may not yet be durable under its name.
    for dir in [Some(parent), parent.parent()].into_iter().flatten() {
        std::fs::File::open(dir)
            .and_then(|f| f.sync_all())
            .map_err(|e| io_error(dir, e))?;
    }
    Ok(())
}

fn text(path: &Path) -> Result<&str, CliError> {
    path.to_str().ok_or_else(|| {
        CliError::user(
            "invalid_direct_path",
            format!("path is not UTF-8: {}", path.display()),
        )
    })
}

fn git(cwd: &Path, args: &[&str]) -> Result<String, CliError> {
    let args: Vec<_> = args.iter().map(|s| (*s).into()).collect();
    let out = spawn::command_output("git", &args, cwd, "direct_git_failed")?;
    if !out.status.success() {
        return Err(CliError::system(
            "direct_git_failed",
            format!(
                "git {}: {}",
                args[0],
                String::from_utf8_lossy(&out.stderr).trim_end()
            ),
        ));
    }
    String::from_utf8(out.stdout)
        .map(|s| s.trim_end_matches('\n').to_owned())
        .map_err(|e| CliError::system("direct_git_failed", format!("Git output is not UTF-8: {e}")))
}

fn write_comparison_base(plan: &Plan) -> Result<(), CliError> {
    let key = format!("branch.{}.workmux-base", plan.branch);
    let write = || git(&plan.repo, &["config", "--local", &key, &plan.source]).map(drop);
    // All worktrees share .git/config. Git refuses immediately when another
    // writer holds its lock; setting this exact value is safe to retry.
    for delay_ms in [25, 50, 100, 200, 400] {
        if write().is_ok() {
            return Ok(());
        }
        std::thread::sleep(Duration::from_millis(delay_ms));
    }
    write()
}

fn real_directory(path: &Path) -> Result<(), CliError> {
    match std::fs::create_dir(path) {
        Ok(()) => {}
        Err(e) if e.kind() == io::ErrorKind::AlreadyExists => {}
        Err(e) => return Err(io_error(path, e)),
    }
    if !path.symlink_metadata().is_ok_and(|m| m.is_dir()) {
        return Err(CliError::user(
            "invalid_direct_path",
            format!("not a real directory: {}", path.display()),
        ));
    }
    Ok(())
}

fn verify(plan: &Plan) -> Result<(), CliError> {
    verify_registration(plan)?;
    if git(
        Path::new(&plan.checkout),
        &["rev-parse", "--verify", "HEAD"],
    )? != plan.base
    {
        return Err(CliError::system(
            "direct_checkout_unverified",
            "checkout HEAD differs from the recorded base",
        ));
    }
    Ok(())
}

fn verify_registration(plan: &Plan) -> Result<(), CliError> {
    let expected = format!("refs/heads/{}", plan.branch);
    let checkout = Path::new(&plan.checkout);
    if checkout.canonicalize().ok().as_deref() != Some(checkout)
        || !Git::with_bin(crate::supervise::cleanup::git_bin())
            .worktree_registrations(text(&plan.repo)?)
            .is_some_and(|rows| {
                rows.iter()
                    .any(|r| r.path == plan.checkout && r.branch.as_deref() == Some(&plan.branch))
            })
        || git(checkout, &["symbolic-ref", "HEAD"])? != expected
    {
        return Err(CliError::system(
            "direct_checkout_unverified",
            "checkout did not match the recorded Git registration, branch and base",
        ));
    }
    Ok(())
}

fn install_brief(prompt: &Path, checkout: &Path, handle: &str) -> Result<(), CliError> {
    use std::os::unix::fs::OpenOptionsExt as _;
    // The checkout can contain tracked symlinks. Never follow one when copying
    // the brief, or overwrite an existing file in the user's tree.
    let mut dest = checkout.to_path_buf();
    for part in ["history", ".worktree", "wt"] {
        dest.push(part);
        real_directory(&dest)?;
    }
    let leaf = handle.strip_prefix("wt-").unwrap_or(handle);
    dest.push(format!("{leaf}.md"));
    let mut file = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(&dest)
        .map_err(|e| io_error(&dest, e))?;
    let mut input = std::fs::File::open(prompt).map_err(|e| io_error(prompt, e))?;
    io::copy(&mut input, &mut file).map_err(|e| io_error(&dest, e))?;
    Ok(())
}

pub(super) fn crash_at(boundary: &str) {
    // Test seam also exercised in the release-mode gate.
    if std::env::var("TASKFLEET_TEST_DIRECT_CRASH_AT").is_ok_and(|v| v == boundary) {
        unsafe { libc::kill(libc::getpid(), libc::SIGKILL) };
    }
}

type BuilderResult = Result<AgentLauncher, CliError>;
type Materialized = (SpawnOutcome, AgentLauncher, Option<String>);

pub(super) fn materialize(
    req: &SpawnRequest<'_>,
    run_dir: &Path,
    attempt: u32,
    resolver: Option<&str>,
    selection: &mut AgentSelection,
    build: impl FnOnce(
        &AgentSelection,
        Option<super::model_resolver::RouteEnvironment>,
    ) -> BuilderResult,
) -> Result<Materialized, LaunchFailure> {
    let (plan, preparation) = plan_checkout(
        req.cwd.unwrap_or_else(|| Path::new(".")),
        req.source_branch,
        req.base_ref,
        req.branch,
        run_dir,
        attempt,
    )?;
    let mut owned = DirectOutcome {
        ledger: intent(run_dir, attempt),
        plan,
        pane: None,
        worker: None,
        delivery: "unsent",
    };
    match start(req, &mut owned, &preparation, resolver, selection, build) {
        Ok((identity, handshake, launcher, model)) => {
            let outcome = SpawnOutcome::from_direct(preparation.name, handshake, owned, identity);
            Ok((outcome, launcher, model))
        }
        Err(LaunchFailure::Launch(e)) => Err(owned.failure(e).into()),
        Err(e @ LaunchFailure::Model(_)) => Err(e),
    }
}

fn plan_checkout(
    repo: &Path,
    source_branch: Option<&str>,
    base_ref: Option<&str>,
    branch: &str,
    run_dir: &Path,
    attempt: u32,
) -> Result<(Plan, Preparation), CliError> {
    let repo = PathBuf::from(git(repo, &["rev-parse", "--show-toplevel"])?);
    let repo = repo.canonicalize().map_err(|e| io_error(&repo, e))?;
    let main = Git::with_bin(crate::supervise::cleanup::git_bin())
        .main_worktree(text(&repo)?)
        .map(PathBuf::from)
        .ok_or_else(|| {
            CliError::user("invalid_direct_path", "cannot determine main Git worktree")
        })?;
    let main = main.canonicalize().map_err(|e| io_error(&main, e))?;
    let project = main.file_name().and_then(|n| n.to_str()).ok_or_else(|| {
        CliError::user(
            "invalid_direct_path",
            "main Git worktree has no UTF-8 directory name",
        )
    })?;
    let parent = main.with_file_name(format!("{project}__worktrees"));
    let handle = branch.replace('/', "-");
    let checkout = parent.join(&handle);
    if spawn::path_presence(&checkout) != Some(false) {
        return Err(CliError::user(
            "direct_checkout_exists",
            format!(
                "checkout already exists or could not be checked: {}",
                checkout.display()
            ),
        ));
    }
    let source = match source_branch {
        Some(source) => source.to_owned(),
        None => git(&repo, &["symbolic-ref", "HEAD"]).ok()
            .and_then(|reference| reference.strip_prefix("refs/heads/").map(str::to_owned))
            .ok_or_else(|| CliError::user("invalid_source_branch", "direct launch from a detached checkout requires --source-branch <local-branch>"))?,
    };
    let reference = format!("refs/heads/{source}");
    git(&repo, &["check-ref-format", &reference]).map_err(|_| {
        CliError::user(
            "invalid_source_branch",
            format!("direct launch requires a local branch, got {source:?}"),
        )
    })?;
    let base = git(
        &repo,
        &[
            "rev-parse",
            "--verify",
            "--end-of-options",
            &format!("{}^{{commit}}", base_ref.unwrap_or(&reference)),
        ],
    )?;
    let setup = Setup::load(&repo)?;
    let name = format!(
        "{}{handle}",
        setup
            .window_prefix
            .as_deref()
            .unwrap_or("wm-")
            .replace("{project}", project)
    );
    let ledger = intent(run_dir, attempt);
    let plan = Plan {
        run_id: text(
            run_dir
                .file_name()
                .map(Path::new)
                .expect("run directory has an id"),
        )?
        .into(),
        attempt,
        repo,
        source,
        base,
        branch: branch.into(),
        checkout: text(&checkout)?.into(),
    };
    record(&ledger, &plan)?;
    crash_at("intent");
    Ok((
        plan,
        Preparation {
            setup,
            main,
            handle,
            name,
        },
    ))
}

#[cfg(target_os = "linux")]
pub(super) fn prepare_structured(
    repo: &Path,
    source: Option<&str>,
    branch: &str,
    dir: &Path,
    no_hooks: bool,
) -> Result<Plan, CliError> {
    let (plan, preparation) = plan_checkout(repo, source, None, branch, dir, 0)?;
    prepare_checkout(&plan, &intent(dir, 0), &preparation, no_hooks)?;
    Ok(plan)
}

#[cfg(target_os = "linux")]
pub(super) fn verify_structured(
    dir: &Path,
    run_id: &str,
    attempt: u32,
    checkout: &str,
    initial: bool,
) -> Result<(), CliError> {
    let ledger = intent(dir, attempt);
    let plan: Plan =
        serde_json::from_slice(&std::fs::read(&ledger).map_err(|e| io_error(&ledger, e))?)
            .map_err(|e| CliError::system("direct_record_failed", e.to_string()))?;
    if plan.run_id != run_id || plan.attempt != attempt || plan.checkout != checkout {
        return Err(CliError::system(
            "direct_checkout_unverified",
            "checkout does not match the journaled preparation",
        ));
    }
    if initial {
        verify(&plan)
    } else {
        verify_registration(&plan)
    }
}

struct Preparation {
    setup: Setup,
    main: PathBuf,
    handle: String,
    name: String,
}

fn start(
    req: &SpawnRequest<'_>,
    owned: &mut DirectOutcome,
    preparation: &Preparation,
    resolver: Option<&str>,
    selection: &mut AgentSelection,
    build: impl FnOnce(
        &AgentSelection,
        Option<super::model_resolver::RouteEnvironment>,
    ) -> BuilderResult,
) -> Result<
    (
        TmuxIdentity,
        crate::worker_handshake::WorkerHandshake,
        AgentLauncher,
        Option<String>,
    ),
    LaunchFailure,
> {
    let plan = &owned.plan;
    let dir = owned
        .ledger
        .parent()
        .expect("direct launch intent has a parent");
    prepare_checkout(plan, &owned.ledger, preparation, req.no_hooks)?;
    let checkout = Path::new(&plan.checkout);
    let (model, route) = match resolver {
        Some(resolver) => {
            let approval = super::model_resolver::resolve(resolver, selection, checkout, None)
                .map_err(LaunchFailure::Model)?;
            (Some(approval.model), Some(approval.route))
        }
        None => (None, None),
    };
    let launcher = build(selection, route)?;
    let prompt = req
        .prompt_file
        .canonicalize()
        .map_err(|e| io_error(req.prompt_file, e))?;
    install_brief(&prompt, checkout, &preparation.handle)?;
    let gate = LaunchGate::new(dir)?;
    let session = spawn::ensure_session(req.parent_session, &plan.repo)?;
    let identity = new_pane(
        &plan.repo,
        &session,
        &preparation.name,
        checkout,
        &gate.waiting,
    )?;
    crash_at("window");
    owned.pane = Some(identity.clone());
    record(
        &dir.join(format!("direct-pane-{}.json", plan.attempt)),
        &identity,
    )?;
    crash_at("pane-recorded");
    crate::session::keep_exact_pane(&crate::multiplexer::tmux::tmux_bin(), &identity)?;
    // No claim of delivery is justified just because `new-window` succeeded.
    // Record the point after which release may have happened, before touching it.
    record(
        &dir.join(format!("direct-release-{}.json", plan.attempt)),
        &true,
    )?;
    owned.delivery = "uncertain";
    crash_at("release-recorded");
    let pane = identity
        .pane_id
        .as_deref()
        .expect("direct pane ID checked at creation");
    gate.release(checkout, &launcher, Some((&prompt, pane)))?;
    crash_at("released");
    let handshake = spawn::await_handshake(
        &launcher,
        Duration::from_secs(req.agent_startup_timeout.into()),
    )?;
    if Some(handshake.tmux_pane_id.as_str()) != identity.pane_id.as_deref() {
        return Err(CliError::system(
            "direct_pane_mismatch",
            "handshake came from a pane other than the one created for this attempt",
        )
        .into());
    }
    owned.delivery = "handshaken";
    owned.worker = Some((handshake.pid, handshake.start_identity.clone()));
    crash_at("handshaken");
    std::thread::sleep(Duration::from_millis(100));
    spawn::verify_identity(
        handshake.pid,
        handshake.start_time,
        &handshake.start_identity,
    )?;
    Ok((identity, handshake, launcher, model))
}

fn prepare_checkout(
    plan: &Plan,
    ledger: &Path,
    preparation: &Preparation,
    no_hooks: bool,
) -> Result<(), CliError> {
    let checkout = Path::new(&plan.checkout);
    real_directory(checkout.parent().expect("checkout has a parent"))?;
    // `git worktree add` can adopt an empty directory. Never adopt one.
    if spawn::path_presence(checkout) != Some(false) {
        return Err(CliError::user(
            "direct_checkout_exists",
            format!("checkout path is no longer absent: {}", plan.checkout),
        ));
    }
    git(
        &plan.repo,
        &[
            "worktree",
            "add",
            "--no-track",
            "-b",
            &plan.branch,
            &plan.checkout,
            &plan.base,
        ],
    )?;
    crash_at("git");
    verify(plan)?;
    write_comparison_base(plan)?;
    if !no_hooks {
        preparation.setup.run(
            plan,
            &preparation.main,
            &preparation.handle,
            &ledger.with_extension("setup.log"),
        )?;
        verify(plan)?;
    }
    crash_at("setup");
    Ok(())
}

fn new_pane(
    repo: &Path,
    session: &str,
    name: &str,
    checkout: &Path,
    gate: &Path,
) -> Result<TmuxIdentity, CliError> {
    let mut args = vec![
        "new-window".into(),
        "-d".into(),
        "-P".into(),
        "-F".into(),
        "#{socket_path}\t#{session_name}\t#{window_id}\t#{pane_id}\t#{pid}\t#{HOMEBASE_TMUX_OWNER}"
            .into(),
        "-t".into(),
        format!("={session}:"),
        "-n".into(),
        name.into(),
        "-c".into(),
        text(checkout)?.replace('#', "##"),
    ];
    // A user-selected tmux server may predate this state home or PATH. Pin
    // both for the worker rather than importing a login shell's environment.
    args.extend([
        "-e".into(),
        format!("TASKFLEET_HOME={}", text(&crate::home::logical_root()?)?),
    ]);
    if let Some(path) = std::env::var_os("PATH") {
        let path = path
            .to_str()
            .ok_or_else(|| CliError::user("invalid_direct_path", "PATH is not UTF-8"))?;
        args.extend(["-e".into(), format!("PATH={path}")]);
    }
    // Multiple arguments force tmux's direct exec path. Neither argument
    // contains the prompt or depends on login/interactive shell initialization.
    args.extend(["/bin/sh".into(), text(gate)?.into()]);
    let out = spawn::command_output("tmux", &args, repo, "direct_tmux_failed")?;
    if !out.status.success() {
        return Err(CliError::system(
            "direct_tmux_failed",
            format!(
                "tmux new-window: {}",
                String::from_utf8_lossy(&out.stderr).trim()
            ),
        ));
    }
    let invalid = || {
        CliError::system(
            "tmux_identity_unavailable",
            "tmux did not return the exact new pane and server identity",
        )
    };
    let reply = std::str::from_utf8(&out.stdout)
        .map_err(|_| invalid())?
        .trim_end_matches('\n');
    let fields: Vec<_> = reply.split('\t').collect();
    let [socket, got_session, window, pane, pid, marker] = fields.as_slice() else {
        return Err(invalid());
    };
    let id = |s: &str, sigil| {
        s.strip_prefix(sigil)
            .is_some_and(|n| !n.is_empty() && n.bytes().all(|b| b.is_ascii_digit()))
    };
    if !Path::new(socket).is_absolute()
        || *got_session != session
        || !id(window, '@')
        || !id(pane, '%')
    {
        return Err(invalid());
    }
    let pid: u32 = pid.parse().map_err(|_| invalid())?;
    let server_pid_start_secs =
        crate::supervise::watchdog::pid_start_time(pid).ok_or_else(invalid)?;
    let server_pid_start_identity =
        crate::supervise::watchdog::direct_tmux_start_identity(pid).ok_or_else(invalid)?;
    Ok(TmuxIdentity {
        socket: Some((*socket).into()),
        session: session.into(),
        window_id: (*window).into(),
        pane_id: Some((*pane).into()),
        server_pid: Some(pid),
        server_pid_start_secs: Some(server_pid_start_secs),
        server_pid_start_identity: Some(server_pid_start_identity),
        server_marker: (!marker.is_empty()).then(|| (*marker).into()),
    })
}
