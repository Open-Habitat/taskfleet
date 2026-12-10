//! Pi project trust for Taskfleet-launched Pi workers.
//!
//! Pi asks for project trust when its cwd carries trust-requiring project
//! resources (`.pi/settings.json`, `.pi/skills`, `.agents/skills` in the cwd
//! or an ancestor, …). A worker's worktree is a fresh path that Pi's trust
//! store (`<agent dir>/trust.json`) does not name unless an ancestor does, so
//! a plain `pi` stops at an interactive prompt nobody answers in an unattended
//! run.
//!
//! The launcher therefore passes Pi's own one-run override, `--approve` or
//! `--no-approve`, carrying the decision the person already made for the run's
//! source checkout: Pi's nearest trust-store entry for that path, read with
//! Pi's semantics (`ProjectTrustStore.get`). Nothing is written to the store,
//! so removed worktrees leave no entries behind. An autonomous worker may
//! use a recorded caller default only when the source has no saved decision.
//! With no default, or if the store or source cannot be judged, unattended
//! workers get `--no-approve`. Interactive workers still get no flag in those
//! cases. A trust flag already in the profile argv stays in force.

use std::path::{Component, Path, PathBuf};

use taskfleet_core::schema::{PiTrustDecision, PiTrustDefault, PiTrustSource};

/// Pi's trust-override words (Pi's `cli/args.js`).
const TRUST_FLAGS: &[&str] = &["--approve", "-a", "--no-approve", "-na"];

/// The largest trust store this reader parses; Pi's store is a small map.
const MAX_STORE_BYTES: u64 = 1 << 20;

/// What the launcher appends to a Pi worker's argv, and why.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PiTrust {
    /// The source checkout is trusted: `--approve`.
    Approve,
    /// The source checkout is not trusted, or the decision cannot be made for
    /// an unattended worker: `--no-approve`.
    NoApprove(NoApproveReason),
    CallerDefault(PiTrustDefault),
    /// No appended flag: the profile argv already chooses.
    Profile,
    /// No appended flag: keep Pi's interactive behavior.
    Unchanged,
}

/// Why a worker gets `--no-approve`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NoApproveReason {
    /// The person saved "do not trust" for the source or an ancestor.
    Distrusted,
    /// No entry decides the source; an autonomous worker cannot be asked.
    Undecided,
    /// The trust store or the source could not be judged.
    Unjudgeable,
}

impl PiTrust {
    /// The argv word to append, if any.
    #[must_use]
    pub fn flag(self) -> Option<&'static str> {
        match self {
            Self::Approve => Some("--approve"),
            Self::NoApprove(_) => Some("--no-approve"),
            Self::CallerDefault(value) => Some(match value {
                PiTrustDefault::Approve => "--approve",
                PiTrustDefault::NoApprove => "--no-approve",
            }),
            Self::Profile | Self::Unchanged => None,
        }
    }

    /// What to record for this attempt; never used to resolve future launches.
    pub fn decision(self) -> PiTrustDecision {
        use PiTrustDefault::{Approve, NoApprove};
        use PiTrustSource::{CallerDefault, Fallback, Interactive, Profile, Store};
        let (flag, source) = match self {
            Self::Approve => (Some(Approve), Store),
            Self::NoApprove(NoApproveReason::Distrusted) => (Some(NoApprove), Store),
            Self::NoApprove(_) => (Some(NoApprove), Fallback),
            Self::CallerDefault(value) => (Some(value), CallerDefault),
            Self::Profile => (None, Profile),
            Self::Unchanged => (None, Interactive),
        };
        PiTrustDecision { flag, source }
    }

    /// A short, path-free description for the generated launcher's comment.
    #[must_use]
    pub fn describe(self) -> &'static str {
        match self {
            Self::Approve => "approve: the source checkout is trusted in Pi's trust store",
            Self::NoApprove(NoApproveReason::Distrusted) => {
                "no-approve: the source checkout is not trusted in Pi's trust store"
            }
            Self::NoApprove(NoApproveReason::Undecided) => {
                "no-approve: no trust decision for the source checkout; unattended worker"
            }
            Self::NoApprove(NoApproveReason::Unjudgeable) => {
                "no-approve: Pi's trust store or the source checkout cannot be judged"
            }
            Self::CallerDefault(PiTrustDefault::Approve) => "approve: caller default",
            Self::CallerDefault(PiTrustDefault::NoApprove) => "no-approve: caller default",
            Self::Profile => "unchanged: profile already chooses",
            Self::Unchanged => "unchanged: interactive worker",
        }
    }
}

/// Resolve Pi trust at launch. An unattended run with a caller default uses
/// its creator's recorded agent directory, not the current launcher environment.
///
/// `command` is the selected candidate argv (its first word is the program),
/// `source` the run's recorded source checkout, `autonomous` whether nobody
/// is expected to answer the worker's terminal.
#[must_use]
pub fn resolve(
    command: &[String],
    source: Option<&Path>,
    autonomous: bool,
    caller_default: Option<PiTrustDefault>,
    recorded_agent_dir: Option<&Path>,
) -> PiTrust {
    let inherited;
    let agent_dir = if autonomous && caller_default.is_some() {
        recorded_agent_dir.filter(|p| p.is_absolute())
    } else {
        inherited = configured_agent_dir();
        inherited.as_deref()
    };
    resolve_inner(
        command,
        source,
        autonomous,
        caller_default,
        agent_dir,
        main_checkout,
    )
}

/// Resolve the creator's agent directory without opening its store.
pub fn configured_agent_dir() -> Option<PathBuf> {
    let home = std::env::var_os("HOME").map(PathBuf::from);
    let agent_dir = std::env::var_os("PI_CODING_AGENT_DIR").map(PathBuf::from);
    agent_dir_path(home.as_deref(), agent_dir.as_deref())
}

fn main_checkout(source: &Path) -> Result<Option<PathBuf>, ()> {
    let git = crate::git::repo::Git::with_bin(crate::supervise::cleanup::git_bin());
    let main = git
        .worktree_registrations(source.to_str().ok_or(())?)
        .ok_or(())?;
    let path = PathBuf::from(&main.first().ok_or(())?.path);
    // The first entry is Git's main checkout (or the bare origin).
    let main = std::fs::canonicalize(path).map_err(|_| ())?;
    let source = std::fs::canonicalize(source).map_err(|_| ())?;
    Ok((source != main).then_some(main))
}

/// [`resolve`] with the environment passed explicitly (for tests).
#[cfg(test)]
fn resolve_with(
    command: &[String],
    source: Option<&Path>,
    autonomous: bool,
    caller_default: Option<PiTrustDefault>,
    home: Option<&Path>,
    agent_dir_env: Option<&Path>,
) -> PiTrust {
    resolve_inner(
        command,
        source,
        autonomous,
        caller_default,
        agent_dir_path(home, agent_dir_env).as_deref(),
        |_| Ok(None),
    )
}

fn resolve_inner(
    command: &[String],
    source: Option<&Path>,
    autonomous: bool,
    caller_default: Option<PiTrustDefault>,
    agent_dir: Option<&Path>,
    main_checkout: impl FnOnce(&Path) -> Result<Option<PathBuf>, ()>,
) -> PiTrust {
    if command
        .iter()
        .skip(1)
        .any(|arg| TRUST_FLAGS.contains(&arg.as_str()))
    {
        return PiTrust::Profile;
    }
    let decision = source.ok_or(()).and_then(|source| {
        let store = agent_dir.ok_or(())?.join("trust.json");
        let with_default = autonomous && caller_default.is_some();
        let decision = nearest_decision(&store, source, with_default)?;
        if decision.is_none() && with_default {
            if let Some(main) = main_checkout(source)? {
                return nearest_decision(&store, &main, true);
            }
        }
        Ok(decision)
    });
    match decision {
        Ok(Some(true)) => PiTrust::Approve,
        Ok(Some(false)) => PiTrust::NoApprove(NoApproveReason::Distrusted),
        Ok(None) if autonomous => caller_default.map_or(
            PiTrust::NoApprove(NoApproveReason::Undecided),
            PiTrust::CallerDefault,
        ),
        Err(()) if autonomous => PiTrust::NoApprove(NoApproveReason::Unjudgeable),
        Ok(None) | Err(()) => PiTrust::Unchanged,
    }
}

/// Pi's trust store: `PI_CODING_AGENT_DIR` (with Pi's `~`, `~/` and
/// `file://` forms) or `~/.pi/agent`, plus `trust.json`. Pi resolves a
/// relative agent directory against its own cwd, the worker's worktree, which
/// is not known here, so a relative one is not judged.
fn agent_dir_path(home: Option<&Path>, agent_dir_env: Option<&Path>) -> Option<PathBuf> {
    let home = home.filter(|h| h.is_absolute());
    let dir = match agent_dir_env.filter(|d| !d.as_os_str().is_empty()) {
        None => home?.join(".pi").join("agent"),
        Some(dir) => {
            let text = dir.to_str()?;
            if text == "~" {
                home?.to_path_buf()
            } else if let Some(rest) = text.strip_prefix("~/") {
                home?.join(rest)
            } else if let Some(rest) = text.strip_prefix("file://") {
                // Only the local, unescaped form; anything else is not judged.
                if rest.starts_with('/') && !rest.contains('%') {
                    PathBuf::from(rest)
                } else {
                    return None;
                }
            } else {
                dir.to_path_buf()
            }
        }
    };
    dir.is_absolute().then_some(dir)
}

/// Pi's nearest trust entry for `source`: `Ok(Some(decision))`, `Ok(None)`
/// when no entry decides it (including a missing store), and `Err` when the
/// store or the path cannot be judged. Pi compares canonical paths against
/// its keys resolved as absolute paths; a `null` value means "no decision" and
/// the walk continues to the parent.
fn nearest_decision(store: &Path, source: &Path, strict: bool) -> Result<Option<bool>, ()> {
    let canonical = std::fs::canonicalize(source).map_err(|_| ())?;
    let bytes = match std::fs::metadata(store) {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            // A dangling store symlink is not evidence that the store is empty.
            if strict
                && !matches!(std::fs::symlink_metadata(store), Err(e) if e.kind() == std::io::ErrorKind::NotFound)
            {
                return Err(());
            }
            return Ok(None);
        }
        Err(_) => return Err(()),
        Ok(meta) if !meta.is_file() || meta.len() > MAX_STORE_BYTES => return Err(()),
        Ok(_) => std::fs::read(store).map_err(|_| ())?,
    };
    let text = std::str::from_utf8(&bytes).map_err(|_| ())?;
    let text = text.strip_prefix('\u{feff}').unwrap_or(text);
    let serde_json::Value::Object(map) = serde_json::from_str(text).map_err(|_| ())? else {
        return Err(());
    };
    let mut entries = Vec::with_capacity(map.len());
    for (key, value) in &map {
        let decision = match value {
            serde_json::Value::Bool(b) => Some(*b),
            serde_json::Value::Null => None,
            _ => return Err(()),
        };
        // Pi resolves a relative key against its cwd; such a key cannot be
        // compared here and could only name a path relative to the worktree.
        if let Some(decision) = decision {
            match lexical_absolute(Path::new(key)) {
                Some(key) => entries.push((key, decision)),
                // Pi doesn't write relative keys; without knowing its cwd here,
                // don't let a caller default treat them as absence of policy.
                None if strict => return Err(()),
                None => (),
            }
        }
    }
    let mut dir = Some(canonical.as_path());
    while let Some(current) = dir {
        if let Some((_, decision)) = entries.iter().find(|(key, _)| key == current) {
            return Ok(Some(*decision));
        }
        dir = current.parent();
    }
    Ok(None)
}

/// Node's `path.resolve` for an absolute path: drop `.` and empty components,
/// apply `..` lexically. `None` for a relative path.
fn lexical_absolute(path: &Path) -> Option<PathBuf> {
    if !path.is_absolute() {
        return None;
    }
    let mut out = PathBuf::new();
    for component in path.components() {
        match component {
            Component::RootDir | Component::Prefix(_) => out.push(component.as_os_str()),
            Component::CurDir => {}
            Component::ParentDir => {
                out.pop();
            }
            Component::Normal(part) => out.push(part),
        }
    }
    Some(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn pi() -> Vec<String> {
        vec!["pi".into()]
    }

    struct Fixture {
        _tmp: tempfile::TempDir,
        home: PathBuf,
        repo: PathBuf,
    }

    fn fixture(store: Option<&str>) -> Fixture {
        let tmp = tempfile::tempdir().unwrap();
        let home = tmp.path().canonicalize().unwrap().join("home");
        let repo = home.join("src").join("project");
        std::fs::create_dir_all(&repo).unwrap();
        std::fs::create_dir_all(home.join(".pi/agent")).unwrap();
        if let Some(store) = store {
            let body = store.replace("$HOME", home.to_str().unwrap());
            std::fs::write(home.join(".pi/agent/trust.json"), body).unwrap();
        }
        Fixture {
            _tmp: tmp,
            home,
            repo,
        }
    }

    fn run(f: &Fixture, command: &[String], autonomous: bool) -> PiTrust {
        with_default(f, command, autonomous, None)
    }

    fn with_default(
        f: &Fixture,
        command: &[String],
        autonomous: bool,
        value: Option<PiTrustDefault>,
    ) -> PiTrust {
        resolve_with(
            command,
            Some(&f.repo),
            autonomous,
            value,
            Some(&f.home),
            None,
        )
    }

    #[test]
    fn trusted_source_approves() {
        let f = fixture(Some(r#"{"$HOME/src/project": true}"#));
        assert_eq!(run(&f, &pi(), true), PiTrust::Approve);
        assert_eq!(run(&f, &pi(), false), PiTrust::Approve);
    }

    #[test]
    fn nearest_ancestor_decides() {
        let f = fixture(Some(r#"{"$HOME/src": true, "$HOME/src/project/": false}"#));
        assert_eq!(
            run(&f, &pi(), true),
            PiTrust::NoApprove(NoApproveReason::Distrusted)
        );
        let f = fixture(Some(r#"{"$HOME/src": true, "$HOME/src/project": null}"#));
        assert_eq!(run(&f, &pi(), true), PiTrust::Approve);
        let f = fixture(Some(r#"{"$HOME": false, "$HOME/src/./x/..": true}"#));
        assert_eq!(run(&f, &pi(), true), PiTrust::Approve);
    }

    #[test]
    fn a_decision_below_the_source_does_not_count() {
        let f = fixture(Some(r#"{"$HOME/src/project/sub": true}"#));
        assert_eq!(
            run(&f, &pi(), true),
            PiTrust::NoApprove(NoApproveReason::Undecided)
        );
    }

    #[test]
    fn undecided_source_is_no_approve_only_when_autonomous() {
        for store in [None, Some("{}"), Some("\u{feff}{\"relative/key\": true}")] {
            let f = fixture(store);
            assert_eq!(
                run(&f, &pi(), true),
                PiTrust::NoApprove(NoApproveReason::Undecided),
                "{store:?}"
            );
            assert_eq!(run(&f, &pi(), false), PiTrust::Unchanged, "{store:?}");
        }
    }

    #[test]
    fn caller_default_only_applies_when_autonomous_and_undecided() {
        use PiTrustDefault::{Approve, NoApprove};
        for store in [None, Some("{}"), Some(r#"{"$HOME/src/project": null}"#)] {
            let f = fixture(store);
            for value in [Approve, NoApprove] {
                assert_eq!(
                    with_default(&f, &pi(), true, Some(value)),
                    PiTrust::CallerDefault(value)
                );
                assert_eq!(
                    with_default(&f, &pi(), false, Some(value)),
                    PiTrust::Unchanged
                );
            }
        }
        let f = fixture(Some(r#"{"$HOME/src": false, "$HOME/src/project": true}"#));
        assert_eq!(
            with_default(&f, &pi(), true, Some(NoApprove)),
            PiTrust::Approve
        );
        assert_eq!(
            with_default(&f, &pi(), false, Some(NoApprove)),
            PiTrust::Approve
        );
        let f = fixture(Some(r#"{"$HOME/src": true, "$HOME/src/project": false}"#));
        assert_eq!(
            with_default(&f, &pi(), true, Some(Approve)),
            PiTrust::NoApprove(NoApproveReason::Distrusted)
        );
    }

    #[test]
    fn linked_source_checks_main_checkout_before_using_default() {
        let f = fixture(None);
        let git = |args: &[&str]| {
            let out = std::process::Command::new("git")
                .current_dir(&f.repo)
                .args(args)
                .output()
                .unwrap();
            assert!(
                out.status.success(),
                "{args:?}: {}",
                String::from_utf8_lossy(&out.stderr)
            );
        };
        git(&["init"]);
        git(&[
            "-c",
            "user.name=Fixture",
            "-c",
            "user.email=fixture@example.invalid",
            "commit",
            "--allow-empty",
            "-m",
            "base",
        ]);
        let linked = f.home.join("linked");
        git(&[
            "worktree",
            "add",
            "--detach",
            linked.to_str().unwrap(),
            "HEAD",
        ]);
        let agent = f.home.join(".pi/agent");
        let decide = || {
            resolve(
                &pi(),
                Some(&linked),
                true,
                Some(PiTrustDefault::Approve),
                Some(&agent),
            )
        };
        assert_eq!(decide(), PiTrust::CallerDefault(PiTrustDefault::Approve));
        std::fs::write(
            agent.join("trust.json"),
            serde_json::json!({f.repo.to_str().unwrap(): false}).to_string(),
        )
        .unwrap();
        assert_eq!(decide(), PiTrust::NoApprove(NoApproveReason::Distrusted));
        std::fs::write(
            agent.join("trust.json"),
            serde_json::json!({f.repo.to_str().unwrap(): false, linked.to_str().unwrap(): true})
                .to_string(),
        )
        .unwrap();
        assert_eq!(decide(), PiTrust::Approve);
    }

    #[test]
    fn non_file_store_fails_closed_even_with_approve_default() {
        let f = fixture(None);
        std::fs::create_dir(f.home.join(".pi/agent/trust.json")).unwrap();
        assert_eq!(
            with_default(&f, &pi(), true, Some(PiTrustDefault::Approve)),
            PiTrust::NoApprove(NoApproveReason::Unjudgeable)
        );
    }

    #[test]
    fn unjudgeable_store_never_approves() {
        for store in ["not json", "[]", r#"{"/x": "yes"}"#] {
            let f = fixture(Some(store));
            assert_eq!(
                with_default(&f, &pi(), true, Some(PiTrustDefault::Approve)),
                PiTrust::NoApprove(NoApproveReason::Unjudgeable),
                "{store}"
            );
            assert_eq!(run(&f, &pi(), false), PiTrust::Unchanged, "{store}");
        }
        let f = fixture(Some(r#"{"$HOME/src": true}"#));
        assert_eq!(
            resolve_with(
                &pi(),
                None,
                true,
                Some(PiTrustDefault::Approve),
                Some(&f.home),
                None
            ),
            PiTrust::NoApprove(NoApproveReason::Unjudgeable)
        );
        assert_eq!(
            resolve_with(
                &pi(),
                Some(&f.repo),
                true,
                Some(PiTrustDefault::Approve),
                None,
                None
            ),
            PiTrust::NoApprove(NoApproveReason::Unjudgeable)
        );
        assert_eq!(
            resolve_with(
                &pi(),
                Some(&f.repo),
                true,
                Some(PiTrustDefault::Approve),
                Some(&f.home),
                Some(Path::new("rel"))
            ),
            PiTrust::NoApprove(NoApproveReason::Unjudgeable)
        );
    }

    #[test]
    fn agent_dir_env_forms() {
        let f = fixture(None);
        let alt = f.home.join("alt");
        std::fs::create_dir_all(&alt).unwrap();
        std::fs::write(
            alt.join("trust.json"),
            format!(r#"{{"{}": true}}"#, f.repo.display()),
        )
        .unwrap();
        for env in [
            alt.display().to_string(),
            "~/alt".to_string(),
            format!("file://{}", alt.display()),
        ] {
            assert_eq!(
                resolve_with(
                    &pi(),
                    Some(&f.repo),
                    true,
                    None,
                    Some(&f.home),
                    Some(Path::new(&env))
                ),
                PiTrust::Approve,
                "{env}"
            );
        }
    }

    #[test]
    fn profile_trust_flag_stands() {
        let f = fixture(Some(r#"{"$HOME/src/project": true}"#));
        for flag in TRUST_FLAGS {
            let command = vec!["pi".to_string(), (*flag).to_string()];
            assert_eq!(
                with_default(&f, &command, true, Some(PiTrustDefault::Approve)),
                PiTrust::Profile,
                "{flag}"
            );
        }
    }

    #[cfg(unix)]
    #[test]
    fn symlinked_source_is_judged_by_its_canonical_path() {
        let f = fixture(Some(r#"{"$HOME/src/project": true}"#));
        let link = f.home.join("link");
        std::os::unix::fs::symlink(&f.repo, &link).unwrap();
        assert_eq!(
            resolve_with(&pi(), Some(&link), true, None, Some(&f.home), None),
            PiTrust::Approve
        );
    }
}
