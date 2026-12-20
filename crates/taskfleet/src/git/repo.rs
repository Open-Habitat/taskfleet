//! The typed [`Git`] backend — one method per git subprocess the supervisor /
//! merge paths issue. See the [module docs](super) for provenance and the
//! fork-and-own drift policy.
//!
//! Every method is a mechanical extraction of a `Command::new(git)` call site
//! that used to live inline in [`crate::supervise::cleanup`]: same subcommand,
//! same args (including `-C <repo>`, `--end-of-options`, and the `--` before a
//! branch name), same stream redirection, and the same conservative-on-error
//! contract (a git error or non-zero exit reads as the *safe* verdict for that
//! call — "nothing unmerged" / "not merged" / "not clean" — never the reverse).
//! Do not soften these: they encode the branch-preservation and ancestry
//! invariants (root CLAUDE.md "State integrity invariants").

use std::collections::{BTreeMap, HashSet};
use std::path::Path;
use std::process::{Command, Stdio};

use tracing::{info, warn};

/// One registered worktree row from `git worktree list --porcelain`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WorktreeRegistration {
    pub path: String,
    /// Short local branch name, or `None` for a detached worktree.
    pub branch: Option<String>,
}

// Use the real, locally available graph. Deny transports too for Git
// versions that do not honor GIT_NO_LAZY_FETCH.
fn local_graph(cmd: &mut Command) {
    cmd.args(["-c", "advice.graftFileDeprecated=false"])
        // The recorded -C path and its own index, never a caller's Git view.
        .env_remove("GIT_DIR")
        .env_remove("GIT_COMMON_DIR")
        .env_remove("GIT_WORK_TREE")
        .env_remove("GIT_INDEX_FILE")
        .env("GIT_NO_LAZY_FETCH", "1")
        .env("GIT_ALLOW_PROTOCOL", "")
        .env("GIT_NO_REPLACE_OBJECTS", "1")
        .env("GIT_GRAFT_FILE", "/dev/null");
}

fn is_oid(oid: &str) -> bool {
    matches!(oid.len(), 40 | 64) && oid.bytes().all(|b| b.is_ascii_hexdigit())
}

fn parse_worktree_registrations(bytes: &[u8]) -> Option<Vec<WorktreeRegistration>> {
    let mut rows = Vec::new();
    let mut current: Option<WorktreeRegistration> = None;
    for field in bytes.split(|b| *b == 0) {
        if field.is_empty() {
            if let Some(row) = current.take() {
                rows.push(row);
            }
            continue;
        }
        let field = std::str::from_utf8(field).ok()?;
        if let Some(path) = field.strip_prefix("worktree ") {
            if current.is_some() || path.is_empty() {
                return None;
            }
            current = Some(WorktreeRegistration {
                path: path.to_string(),
                branch: None,
            });
        } else if let Some(branch) = field.strip_prefix("branch refs/heads/") {
            let row = current.as_mut()?;
            if branch.is_empty() {
                return None;
            }
            row.branch = Some(branch.to_string());
        }
    }
    if let Some(row) = current {
        rows.push(row);
    }
    (!rows.is_empty()).then_some(rows)
}

/// Typed git backend, pinned to a specific binary. Construct with
/// [`Git::with_bin`], threading the caller's already-resolved binary name (the
/// supervisor resolves it once via [`crate::supervise::cleanup::git_bin`], which
/// honors the `GIT_BIN` test override) — the same seam tests inject a fake git
/// through.
pub struct Git {
    bin: String,
    local_only: bool,
}

impl Git {
    /// A backend pinned to `bin` (the supervisor's already-resolved binary; also
    /// the seam tests inject a fake/real git through).
    pub fn with_bin(bin: impl Into<String>) -> Self {
        Self {
            bin: bin.into(),
            local_only: false,
        }
    }

    pub(crate) fn local_only(mut self) -> Self {
        self.local_only = true;
        self
    }

    /// A `Command` for `self.bin` rooted at `repo` (`git -C <repo> …`), matching
    /// how every extracted call site scoped its operation to a repo/worktree.
    fn at(&self, repo: &str) -> Command {
        let mut cmd = Command::new(&self.bin);
        cmd.arg("-C").arg(repo);
        if self.local_only {
            local_graph(&mut cmd);
        }
        cmd
    }

    fn containment_at(&self, repo: &str) -> Command {
        let mut cmd = self.at(repo);
        if !self.local_only {
            local_graph(&mut cmd);
        }
        cmd
    }

    /// Count distinct commits in the retained tips not covered by an actual
    /// source/upstream/remote-tracking ref. Each commit may be covered by a
    /// different ref. Merge commits require identity, not patch equivalence.
    /// Nothing about this observation establishes that `run merge` happened.
    pub(crate) fn uncontained_commits(
        &self,
        repo: &str,
        source: &str,
        worker_branch: Option<&str>,
        tips: &[String],
    ) -> Option<u64> {
        if source.is_empty() || worker_branch == Some(source) || tips.is_empty() {
            return None;
        }
        let shallow = self
            .containment_at(repo)
            .args(["rev-parse", "--is-shallow-repository"])
            .output()
            .ok()?;
        if !shallow.status.success() || shallow.stdout != b"false\n" || !shallow.stderr.is_empty() {
            return None;
        }
        let source = format!("refs/heads/{source}");
        let worker_ref = worker_branch.map(|b| format!("refs/heads/{b}"));
        let out = self
            .containment_at(repo)
            .args([
                "for-each-ref",
                "--format=%(refname)%09%(objectname)%09%(symref)%09%(upstream)",
                "refs/heads",
                "refs/remotes",
            ])
            .output()
            .ok()?;
        if !out.status.success() || !out.stderr.is_empty() {
            return None;
        }
        let mut refs = BTreeMap::new();
        for line in std::str::from_utf8(&out.stdout).ok()?.lines() {
            let mut fields = line.split('\t');
            let (name, oid, symref, upstream) = (
                fields.next()?,
                fields.next()?,
                fields.next()?,
                fields.next()?,
            );
            if fields.next().is_some() || !is_oid(oid) {
                return None;
            }
            if symref.is_empty() {
                refs.insert(name, (oid, upstream));
            }
        }
        // Prefer the source and its upstream to walking every fetched branch.
        let mut destinations = Vec::new();
        if let Some(&(oid, upstream)) = refs.get(source.as_str()) {
            destinations.push(oid);
            if Some(upstream) != worker_ref.as_deref() {
                if let Some(&(oid, _)) = refs.get(upstream) {
                    destinations.push(oid);
                }
            }
        }
        destinations.extend(
            refs.iter()
                .filter_map(|(name, &(oid, _))| name.starts_with("refs/remotes/").then_some(oid)),
        );
        let mut seen = HashSet::new();
        destinations.retain(|oid| seen.insert(*oid));
        let mut uncovered = HashSet::new();
        for tip in tips.iter().collect::<HashSet<_>>() {
            if !is_oid(tip) {
                return None;
            }
            let mut remaining: Option<HashSet<String>> = None;
            for dest in &destinations {
                // Do NOT pass --no-merges (as git cherry does): the patch ID
                // machinery cannot match merges, so non-identical merges must
                // stay in the unmatched set, never disappear from the proof.
                let out = self
                    .containment_at(repo)
                    .args([
                        "rev-list",
                        "--right-only",
                        "--cherry-pick",
                        &format!("{dest}...{tip}"),
                        "--",
                    ])
                    .output()
                    .ok()?;
                if !out.status.success() || !out.stderr.is_empty() {
                    return None;
                }
                let mut unmatched = HashSet::new();
                for oid in std::str::from_utf8(&out.stdout).ok()?.lines() {
                    if !is_oid(oid) {
                        return None;
                    }
                    unmatched.insert(oid.to_owned());
                }
                // A commit is still uncovered only if every destination
                // checked so far reported it unmatched.
                if let Some(remaining) = remaining.as_mut() {
                    remaining.retain(|oid| unmatched.contains(oid));
                } else {
                    remaining = Some(unmatched);
                }
                if remaining.as_ref().is_some_and(HashSet::is_empty) {
                    break;
                }
            }
            uncovered.extend(remaining?);
        }
        u64::try_from(uncovered.len()).ok()
    }

    /// Stash is shared across linked worktrees and cannot reliably be
    /// attributed to one. Any stash in this repository vetoes automatic disposal.
    pub(crate) fn stash_absent(&self, repo: &str) -> bool {
        self.containment_at(repo)
            .args(["for-each-ref", "--format=%(refname)", "refs/stash"])
            .output()
            .is_ok_and(|out| out.status.success() && out.stderr.is_empty() && out.stdout.is_empty())
    }

    /// `git -C <repo> rev-list --count <from>..<to>` → the number of commits
    /// reachable from `to` but not from `from`. `None` on a git error, a
    /// non-zero exit, or unparseable output, so a caller declines/decides
    /// conservatively rather than guess. This is the primitive behind both the
    /// source-relative unmerged-work check and the forward-advance check.
    pub fn rev_list_count(&self, repo: &str, from: &str, to: &str) -> Option<u64> {
        // Reject an empty endpoint: `git rev-list --count ..<to>` (or `<from>..`)
        // silently defaults the omitted side to the repo's ambient `HEAD`, so a
        // malformed empty `source`/`branch` would be measured against the wrong
        // base — a fail-OPEN a teardown safety check must never accept (issue
        // `detached-head-teardown-commit-loss`, review finding A). `--end-of-options`
        // additionally stops a ref that begins with `-` from being parsed as a flag.
        if from.is_empty() || to.is_empty() {
            return None;
        }
        let out = self
            .at(repo)
            .args([
                "rev-list",
                "--count",
                "--end-of-options",
                &format!("{from}..{to}"),
            ])
            .stderr(Stdio::null())
            .output()
            .ok()?;
        if !out.status.success() {
            return None;
        }
        String::from_utf8_lossy(&out.stdout)
            .trim()
            .parse::<u64>()
            .ok()
    }

    /// `git -C <dir> rev-parse HEAD` → the worktree's current HEAD commit oid.
    /// `None` on a git error, a non-zero exit, or empty output — so a caller
    /// treats an unreadable HEAD conservatively (preserve rather than remove).
    ///
    /// This resolves the ACTUAL checked-out commit, independent of any recorded
    /// branch name: it is the ground truth the detached-HEAD teardown guard
    /// (issue `detached-head-teardown-commit-loss`) measures against source, so a
    /// worktree on a detached HEAD (or a stale `Node.branch`) can still be proven
    /// safe-or-unsafe to remove.
    pub fn head_oid(&self, dir: &str) -> Option<String> {
        let out = self
            .at(dir)
            .args(["rev-parse", "HEAD"])
            .stderr(Stdio::null())
            .output()
            .ok()?;
        if !out.status.success() {
            return None;
        }
        let s = String::from_utf8_lossy(&out.stdout).trim().to_string();
        (!s.is_empty()).then_some(s)
    }

    /// `git -C <dir> symbolic-ref --quiet --short HEAD` → the branch HEAD is
    /// currently on, or `None` when HEAD is DETACHED or the ref cannot be read.
    ///
    /// A caller distinguishes the two `None` causes by pairing this with
    /// [`Self::head_oid`]: when `head_oid` succeeds but this returns `None`, HEAD
    /// is a valid-but-detached commit; when `head_oid` itself fails, HEAD is
    /// unreadable (a git error). The teardown guard treats those differently
    /// (detached → reachability check; unreadable → fail closed).
    pub fn head_branch(&self, dir: &str) -> Option<String> {
        let out = self
            .at(dir)
            .args(["symbolic-ref", "--quiet", "--short", "HEAD"])
            .stderr(Stdio::null())
            .output()
            .ok()?;
        if !out.status.success() {
            return None;
        }
        let s = String::from_utf8_lossy(&out.stdout).trim().to_string();
        (!s.is_empty()).then_some(s)
    }

    /// `git -C <repo> merge-base --is-ancestor <ancestor> <descendant>` — true
    /// when the command exits 0 (`ancestor` is reachable from `descendant`). A
    /// non-zero exit (not an ancestor, or exit 128 for an unknown ref) or a spawn
    /// failure → false. Parameters are named by their TOPOLOGICAL role: the
    /// "merged into source?" check passes `(branch, source)` while the
    /// "fast-forwards?" check passes `(source, branch)` — argument ORDER is what
    /// distinguishes them.
    pub fn is_ancestor(&self, repo: &str, ancestor: &str, descendant: &str) -> bool {
        self.at(repo)
            .args(["merge-base", "--is-ancestor", ancestor, descendant])
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .is_ok_and(|s| s.success())
    }

    /// `git -C <repo> merge-tree --write-tree <source> <branch>` — an in-memory
    /// three-way merge that writes only to the object store (never a worktree);
    /// exit 0 = clean, 1 = conflicts, ≥2 = git error. `true` only on a clean
    /// exit; any spawn failure or non-zero exit reads as "does not merge
    /// cleanly", so a transient git error never over-reports recoverability.
    /// Requires git ≥ 2.38 (`--write-tree`, Oct 2022).
    pub fn merge_tree_clean(&self, repo: &str, source: &str, branch: &str) -> bool {
        self.at(repo)
            .args(["merge-tree", "--write-tree", source, branch])
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .is_ok_and(|s| s.success())
    }

    /// `git -C <dir> status --porcelain --untracked-files=all` → the cleanliness
    /// of the tree as a THREE-state answer:
    ///
    /// - `Some(true)` — status ran and the output is empty: no tracked, staged, or
    ///   untracked changes.
    /// - `Some(false)` — status ran and reported changes: the tree is dirty.
    /// - `None` — status could not be run (spawn failure / non-zero exit): the
    ///   tree's cleanliness is UNVERIFIABLE. The caller decides how to treat that
    ///   (teardown fails closed → preserve).
    ///
    /// `--untracked-files=all` is load-bearing: without it a repo (or the user's
    /// global `~/.gitconfig`) setting `status.showUntrackedFiles=no` would hide an
    /// agent's untracked new files from the check, and a non-force
    /// [`Self::worktree_remove`] would then delete them (issue
    /// `non-merge-teardown-dirty-worktree`). Ignored files are deliberately NOT
    /// reported — they are disposable by policy, exactly as git's own non-force
    /// `worktree remove` treats them.
    pub fn worktree_status_clean(&self, dir: &str) -> Option<bool> {
        match self
            .at(dir)
            .args(["status", "--porcelain", "--untracked-files=all"])
            .stderr(Stdio::null())
            .output()
        {
            Ok(out) if out.status.success() => Some(out.stdout.iter().all(u8::is_ascii_whitespace)),
            _ => None,
        }
    }

    /// `status` may hide modifications to skip-worktree or assume-unchanged
    /// index entries. Do not treat such an index as proof of a clean checkout.
    pub(crate) fn worktree_containment_clean(&self, dir: &str) -> bool {
        let Ok(out) = self.at(dir).args(["ls-files", "-v", "-z"]).output() else {
            return false;
        };
        out.status.success()
            && out.stderr.is_empty()
            && out
                .stdout
                .split_inclusive(|byte| *byte == 0)
                .all(|entry| entry.starts_with(b"H ") && entry.ends_with(&[0]))
            && self.status_deep_clean(dir) == Some(true)
    }

    /// These refs are stored in the checkout's private Git directory, not the
    /// shared namespace. Removing the worktree could orphan their commits.
    pub(crate) fn worktree_private_refs_absent(&self, checkout: &str) -> bool {
        self.containment_at(checkout)
            .args([
                "for-each-ref",
                "--format=%(refname)",
                "refs/worktree",
                "refs/rewritten",
                "refs/bisect",
            ])
            .output()
            .is_ok_and(|out| out.status.success() && out.stderr.is_empty() && out.stdout.is_empty())
    }

    /// Git refuses non-force removal for worktree-private `modules/` storage
    /// (even after deinit), or populated gitlinks. Mirror both checks without
    /// parsing `.gitmodules` or localized stderr; unreadable state fails closed.
    pub fn worktree_has_populated_submodules(&self, dir: &str) -> Option<bool> {
        use std::os::unix::ffi::OsStrExt;
        let out = self
            .at(dir)
            .args([
                "rev-parse",
                "--path-format=absolute",
                "--git-path",
                "modules",
            ])
            .stderr(Stdio::null())
            .output()
            .ok()?;
        if !out.status.success() {
            return None;
        }
        let modules = out.stdout.strip_suffix(b"\n")?;
        if modules.is_empty() {
            return None;
        }
        match std::fs::metadata(std::ffi::OsStr::from_bytes(modules)) {
            Ok(meta) if meta.is_dir() => return Some(true),
            Ok(_) => {}
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(_) => return None,
        }
        let out = self
            .at(dir)
            .args(["ls-files", "--stage", "-z"])
            .stderr(Stdio::null())
            .output()
            .ok()?;
        if !out.status.success() {
            return None;
        }
        for entry in out.stdout.split(|b| *b == 0).filter(|e| !e.is_empty()) {
            let (header, path) = entry.split_at(entry.iter().position(|b| *b == b'\t')?);
            if !header.starts_with(b"160000 ") {
                continue;
            }
            let path = std::path::Path::new(dir).join(std::ffi::OsStr::from_bytes(&path[1..]));
            match std::fs::read_dir(path) {
                Ok(mut entries) => match entries.next() {
                    Some(Ok(_)) => return Some(true),
                    Some(Err(_)) => return None,
                    None => {}
                },
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
                Err(_) => return None,
            }
        }
        Some(false)
    }

    /// Whether a worktree with submodules holds nothing a forced
    /// `git worktree remove` would lose: Git refuses every non-force removal of
    /// such a worktree, clean or not, so a source-relative teardown needs this
    /// proof before it may force. `Some(true)` only when all of these hold:
    ///
    /// - the superproject and every populated submodule, recursively, report an
    ///   empty `status --untracked-files=all --ignore-submodules=none` (run in
    ///   each submodule itself, because the superproject's view honours the
    ///   submodule's own `status.showUntrackedFiles` and `ignore` settings);
    /// - every submodule repository, populated or deinitialized (the Git
    ///   directories under the worktree-private `modules/` storage, which the
    ///   forced removal deletes with the worktree admin directory), has no
    ///   commit reachable from `HEAD`, a local branch, the stash, or any other
    ///   non-tag ref that is not also reachable from a remote-tracking ref.
    ///   Tags are left out: a fetched tag lives on its remote, and an agent
    ///   tagging inside a worktree's submodule is not a case worth preserving
    ///   every clean worktree of a repository whose remote has orphan tags.
    ///
    /// `None` for anything that cannot be read or does not look as expected (a
    /// symlink in the module storage, a populated gitlink that is not its own
    /// repository, nesting deeper than any real project): the caller preserves.
    /// Ignored files do not count, as for Git's own non-force check.
    pub fn worktree_submodules_disposable(&self, dir: &str) -> Option<bool> {
        if !self.status_deep_clean(dir)? {
            return Some(false);
        }
        if !self.populated_submodules_disposable(Path::new(dir), 0)? {
            return Some(false);
        }
        let modules = self.git_path_modules(dir)?;
        let mut gitdirs = Vec::new();
        collect_module_gitdirs(&modules, &mut gitdirs, 0)?;
        for gitdir in gitdirs {
            let mut cmd = Command::new(&self.bin);
            cmd.arg("--git-dir").arg(&gitdir);
            if self.local_only {
                local_graph(&mut cmd);
            }
            if !local_refs_published(cmd)? {
                return Some(false);
            }
        }
        Some(true)
    }

    fn status_deep_clean(&self, dir: &str) -> Option<bool> {
        let out = self
            .at(dir)
            .args([
                "status",
                "--porcelain",
                "--untracked-files=all",
                "--ignore-submodules=none",
            ])
            .stderr(Stdio::null())
            .output()
            .ok()?;
        out.status
            .success()
            .then(|| out.stdout.iter().all(u8::is_ascii_whitespace))
    }

    fn populated_submodules_disposable(&self, dir: &Path, depth: usize) -> Option<bool> {
        use std::os::unix::ffi::OsStrExt;
        if depth > MAX_SUBMODULE_DEPTH {
            return None;
        }
        let dir_s = dir.to_str()?;
        let out = self
            .at(dir_s)
            .args(["ls-files", "--stage", "-z"])
            .stderr(Stdio::null())
            .output()
            .ok()?;
        if !out.status.success() {
            return None;
        }
        for entry in out.stdout.split(|b| *b == 0).filter(|e| !e.is_empty()) {
            let (header, path) = entry.split_at(entry.iter().position(|b| *b == b'\t')?);
            if !header.starts_with(b"160000 ") {
                continue;
            }
            let sub = dir.join(std::ffi::OsStr::from_bytes(&path[1..]));
            match std::fs::read_dir(&sub) {
                Ok(mut entries) => match entries.next() {
                    Some(Ok(_)) => {}
                    Some(Err(_)) => return None,
                    None => continue, // unpopulated; its Git dir is checked via modules/
                },
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => continue,
                Err(_) => return None,
            }
            // A populated gitlink that is not its own repository would make the
            // commands below run against the enclosing repository instead.
            let sub_s = sub.to_str()?;
            let top = self
                .at(sub_s)
                .args(["rev-parse", "--show-toplevel"])
                .stderr(Stdio::null())
                .output()
                .ok()?;
            if !top.status.success() {
                return None;
            }
            let top = std::str::from_utf8(top.stdout.strip_suffix(b"\n")?).ok()?;
            if std::fs::canonicalize(top).ok()? != std::fs::canonicalize(&sub).ok()? {
                return None;
            }
            if !self.status_deep_clean(sub_s)? || !local_refs_published(self.at(sub_s))? {
                return Some(false);
            }
            if !self.populated_submodules_disposable(&sub, depth + 1)? {
                return Some(false);
            }
        }
        Some(true)
    }

    fn git_path_modules(&self, dir: &str) -> Option<std::path::PathBuf> {
        use std::os::unix::ffi::OsStrExt;
        let out = self
            .at(dir)
            .args([
                "rev-parse",
                "--path-format=absolute",
                "--git-path",
                "modules",
            ])
            .stderr(Stdio::null())
            .output()
            .ok()?;
        if !out.status.success() {
            return None;
        }
        let modules = out.stdout.strip_suffix(b"\n")?;
        (!modules.is_empty()).then(|| std::ffi::OsStr::from_bytes(modules).into())
    }

    /// Every registered worktree, including its checked-out local branch.
    /// `None` means Git could not provide a trustworthy registration list.
    pub fn worktree_registrations(&self, repo: &str) -> Option<Vec<WorktreeRegistration>> {
        let out = self
            .at(repo)
            .args(["worktree", "list", "--porcelain", "-z"])
            .stderr(Stdio::null())
            .output()
            .ok()?;
        if !out.status.success() {
            return None;
        }
        parse_worktree_registrations(&out.stdout)
    }

    /// The checkout's private Git directory, not the shared common dir.
    pub(crate) fn git_dir(&self, checkout: &str) -> Option<std::path::PathBuf> {
        let out = self
            .at(checkout)
            .args(["rev-parse", "--absolute-git-dir"])
            .output()
            .ok()?;
        if !out.status.success() {
            return None;
        }
        let path = std::str::from_utf8(&out.stdout).ok()?.strip_suffix('\n')?;
        let path = Path::new(path);
        path.is_absolute().then(|| path.to_path_buf())
    }

    /// Absolute common Git directory, used to authenticate an orphaned linked
    /// checkout after Git has already unregistered it.
    pub fn common_dir(&self, repo: &str) -> Option<std::path::PathBuf> {
        let out = self
            .at(repo)
            .args(["rev-parse", "--path-format=absolute", "--git-common-dir"])
            .stderr(Stdio::null())
            .output()
            .ok()?;
        if !out.status.success() {
            return None;
        }
        let path = std::str::from_utf8(&out.stdout).ok()?.trim();
        if path.is_empty() {
            return None;
        }
        std::fs::canonicalize(path).ok()
    }

    /// Whether an exact local branch ref exists. `None` on any Git error.
    pub fn branch_exists(&self, repo: &str, branch: &str) -> Option<bool> {
        if branch.is_empty() {
            return None;
        }
        let status = self
            .at(repo)
            .args([
                "show-ref",
                "--verify",
                "--quiet",
                &format!("refs/heads/{branch}"),
            ])
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .ok()?;
        match status.code() {
            Some(0) => Some(true),
            Some(1) => Some(false),
            _ => None,
        }
    }

    /// Exact branch tip for an audited discard; never resolves tag aliases.
    pub fn ref_oid(&self, repo: &str, branch: &str) -> Option<String> {
        let out = self
            .at(repo)
            .args([
                "rev-parse",
                "--verify",
                "--end-of-options",
                &format!("refs/heads/{branch}^{{commit}}"),
            ])
            .stderr(Stdio::null())
            .output()
            .ok()?;
        if !out.status.success() {
            return None;
        }
        let oid = std::str::from_utf8(&out.stdout).ok()?.trim();
        (matches!(oid.len(), 40 | 64) && oid.bytes().all(|b| b.is_ascii_hexdigit()))
            .then(|| oid.to_owned())
    }

    /// The main worktree path for a linked worktree. Kept as the small legacy
    /// convenience over the exact registration observer above.
    pub fn main_worktree(&self, dir: &str) -> Option<String> {
        self.worktree_registrations(dir)
            .and_then(|rows| rows.into_iter().next().map(|row| row.path))
    }

    /// `git -C <repo> worktree remove [--force] <worktree_path>` — lenient. The
    /// `force` flag is a data-loss boundary (issue
    /// `non-merge-teardown-dirty-worktree`):
    ///
    /// - `force == true` — used only after an explicit durable authorization:
    ///   either a confirmed `run merge` (`Teardown::Full`) or `run discard
    ///   --force` after exact ownership and dirty-state verification. It
    ///   bulldozes untracked/modified scratch, so callers own that boundary.
    /// - `force == false` — every non-explicit-merge (`SourceRelative`) teardown.
    ///   `cleanup_node` has already preserved a dirty tree upstream, so the tree
    ///   reaching here is expected clean and non-force removal succeeds. But
    ///   non-force is ALSO the atomic safety net: git re-checks cleanliness as part
    ///   of the removal, so a tree that went dirty in the TOCTOU window between the
    ///   upstream `worktree_status_clean` check and here makes git REFUSE (returns
    ///   `false`) instead of silently discarding the new work. The caller treats a
    ///   refusal-with-an-existing-dir as a preservation, not a removal.
    ///
    /// Returns `true` on success so the caller can distinguish an already-gone
    /// worktree (removal fails, dir absent) from a genuine refusal (removal fails,
    /// dir present).
    pub fn worktree_remove(&self, repo: &str, worktree_path: &str, force: bool) -> bool {
        self.worktree_remove_detail(repo, worktree_path, force)
            .is_none()
    }

    /// Removal failure detail for operator-facing partial-discard errors.
    pub fn worktree_remove_detail(
        &self,
        repo: &str,
        worktree_path: &str,
        force: bool,
    ) -> Option<String> {
        let mut cmd = self.at(repo);
        cmd.args(["worktree", "remove"]);
        if force {
            cmd.arg("--force");
        }
        cmd.arg(worktree_path);
        run_lenient_detail(cmd, &format!("git worktree remove {worktree_path}"))
    }

    /// Delete an exact local ref only if its tip still equals the audited OID.
    /// Unlike `branch -D`, update-ref does not protect checked-out branches:
    /// caller MUST independently inspect all registered worktrees first.
    /// Returns failure detail on CAS refusal or Git error.
    pub fn branch_delete_oid(
        &self,
        repo: &str,
        branch_ref: &str,
        expected_oid: &str,
    ) -> Option<String> {
        if !branch_ref.starts_with("refs/heads/")
            || branch_ref == "refs/heads/"
            || !matches!(expected_oid.len(), 40 | 64)
            || !expected_oid.bytes().all(|b| b.is_ascii_hexdigit())
        {
            return Some("invalid branch ref or expected OID".into());
        }
        let mut cmd = self.at(repo);
        cmd.args(["update-ref", "--no-deref", "-d", branch_ref, expected_oid]);
        run_lenient_detail(
            cmd,
            &format!("git update-ref -d {branch_ref} <audited OID>"),
        )
    }

    /// `git -C <repo> branch -{d|D} -- <branch>` — lenient. `force` selects the
    /// flag and is the defense-in-depth safety net against the silent data loss
    /// of issue `blocked-report-deletes-branch`:
    ///
    /// - `force == true` (a confirmed `run merge`, report carries
    ///   `via: "explicit-merge"`) → `-D`, force-delete. The merge is confirmed
    ///   and the branch may already be gone from the main worktree's vantage
    ///   point, so the force is safe and necessary.
    /// - `force == false` → `-d`, the LAST-resort backstop. The caller has
    ///   already preserved a branch with source-unmerged commits via its stronger
    ///   source-relative check, so a branch reaching here is expected clean; `-d`
    ///   still refuses a branch not merged into `HEAD`/upstream, catching the
    ///   residual case where the source check could not run. `-d`'s check is
    ///   ambient-`HEAD`-relative and weaker, which is why it is only the fallback.
    ///
    /// The branch name is passed after `--` so a name beginning with `-` can
    /// never be misparsed as a flag. Returns the captured failure detail (`Some`)
    /// when the delete did not succeed, `None` on success, so the caller can both
    /// record an audit event and surface the incompletion as a warning.
    pub fn branch_delete(&self, repo: &str, branch: &str, force: bool) -> Option<String> {
        let flag = if force { "-D" } else { "-d" };
        let mut cmd = self.at(repo);
        cmd.args(["branch", flag, "--", branch]);
        run_lenient_detail(cmd, &format!("git branch {flag} -- {branch}"))
    }

    /// The registered worktree that has `branch` checked out, if Git lists
    /// exactly one. Used by rollback paths that must find their own checkout
    /// without asking a tool that would act on the whole repository.
    pub fn worktree_for_branch(&self, repo: &str, branch: &str) -> Option<String> {
        if branch.is_empty() {
            return None;
        }
        let rows = self.worktree_registrations(repo)?;
        let mut matches = rows
            .into_iter()
            .filter(|row| row.branch.as_deref() == Some(branch));
        let first = matches.next()?;
        matches.next().is_none().then_some(first.path)
    }

    /// Remove workmux's `workmux.worktree.<handle>` config section for a
    /// worktree that has just been removed, where `<handle>` is the checkout
    /// directory's name (workmux's own handle rule).
    ///
    /// Workmux's own removal deletes this section only after a
    /// repository-wide `git worktree prune`, which unregisters every worktree
    /// whose checkout the pruning process cannot see, including foreign ones.
    /// Taskfleet removes its own worktree by exact path instead and calls this
    /// for the section, so nothing outside the run is touched. Fails closed:
    /// the section stays when Git cannot list registrations or when any
    /// still-registered worktree shares the handle (ours was not actually
    /// removed, or a foreign checkout uses the same directory name).
    ///
    /// Returns `true` only when a section was found and removed.
    pub fn workmux_meta_remove(&self, repo: &str, worktree_path: &str) -> bool {
        let Some(handle) = std::path::Path::new(worktree_path)
            .file_name()
            .and_then(|name| name.to_str())
            .filter(|name| !name.is_empty())
        else {
            return false;
        };
        let Some(rows) = self.worktree_registrations(repo) else {
            return false;
        };
        if rows.iter().any(|row| {
            std::path::Path::new(&row.path)
                .file_name()
                .and_then(|name| name.to_str())
                == Some(handle)
        }) {
            return false;
        }
        let Ok(out) = self
            .at(repo)
            .args(["config", "--local", "--name-only", "--list"])
            .stderr(Stdio::null())
            .output()
        else {
            return false;
        };
        if !out.status.success() {
            return false;
        }
        // Keys read `workmux.worktree.<handle>.<key>`; the subsection keeps its
        // case and a key never contains a dot, so this is an exact match
        // without building a regular expression from the handle.
        let prefix = format!("workmux.worktree.{handle}.");
        let present = String::from_utf8_lossy(&out.stdout).lines().any(|line| {
            line.strip_prefix(&prefix)
                .is_some_and(|key| !key.is_empty() && !key.contains('.'))
        });
        if !present {
            return false;
        }
        let section = format!("workmux.worktree.{handle}");
        let mut cmd = self.at(repo);
        cmd.args(["config", "--local", "--remove-section", &section]);
        run_lenient_detail(cmd, &format!("git config --remove-section {section}")).is_none()
    }

    /// Undo a worktree and branch that a failed `run create` materialized:
    /// force-remove the checkout by its exact path (from `path_hint`, else
    /// the registration holding `branch`), drop its own workmux section, then
    /// force-delete the branch. The rollback never runs `git worktree prune`
    /// or `workmux remove`: both act on every registration in the repository
    /// and would unregister a foreign worktree whose checkout this process
    /// cannot see.
    pub fn rollback_own_worktree(&self, repo: &str, branch: &str, path_hint: Option<&str>) {
        let path = path_hint
            .filter(|path| !path.is_empty())
            .map(str::to_owned)
            .or_else(|| self.worktree_for_branch(repo, branch));
        if let Some(path) = path.as_deref() {
            let _ = self.worktree_remove(repo, path, true);
            let _ = self.workmux_meta_remove(repo, path);
        }
        if !branch.is_empty() {
            let _ = self.branch_delete(repo, branch, true);
        }
    }
}

/// Run a best-effort Git command, capturing failure detail without printing to
/// stderr (which would corrupt the CLI's single JSON error envelope).
/// Deeper submodule nesting than this is not a real project; fail closed.
const MAX_SUBMODULE_DEPTH: usize = 16;

/// `Some(true)` when no commit reachable from `HEAD` or a non-tag, non-remote
/// ref of the repository `cmd` addresses is missing from its remote-tracking
/// refs. A repository without remotes has every commit local-only.
fn local_refs_published(mut cmd: Command) -> Option<bool> {
    let out = cmd
        .args([
            "rev-list",
            "-n1",
            "--exclude=refs/remotes/*",
            "--exclude=refs/tags/*",
            "--all",
            "--not",
            "--remotes",
        ])
        .stderr(Stdio::null())
        .output()
        .ok()?;
    out.status
        .success()
        .then(|| out.stdout.iter().all(u8::is_ascii_whitespace))
}

/// Collect the submodule Git directories below a worktree's `modules/`
/// storage. Submodule names may contain `/`, so a directory that is not itself
/// a Git directory is descended; a Git directory's own nested `modules/` holds
/// its submodules. A missing storage directory has none. Symlinks and
/// unreadable entries fail closed.
fn collect_module_gitdirs(
    dir: &Path,
    out: &mut Vec<std::path::PathBuf>,
    depth: usize,
) -> Option<()> {
    if depth > MAX_SUBMODULE_DEPTH * 4 {
        return None;
    }
    let entries = match std::fs::read_dir(dir) {
        Ok(entries) => entries,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound && depth == 0 => return Some(()),
        Err(_) => return None,
    };
    for entry in entries {
        let path = entry.ok()?.path();
        let meta = std::fs::symlink_metadata(&path).ok()?;
        if meta.file_type().is_symlink() {
            return None;
        }
        if !meta.is_dir() {
            continue;
        }
        let is_gitdir = std::fs::symlink_metadata(path.join("HEAD")).is_ok_and(|m| m.is_file())
            && std::fs::symlink_metadata(path.join("objects")).is_ok_and(|m| m.is_dir());
        if is_gitdir {
            let nested = path.join("modules");
            out.push(path);
            match std::fs::symlink_metadata(&nested) {
                Ok(m) if m.is_dir() => collect_module_gitdirs(&nested, out, depth + 1)?,
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
                Ok(_) | Err(_) => return None,
            }
        } else {
            collect_module_gitdirs(&path, out, depth + 1)?;
        }
    }
    Some(())
}

fn run_lenient_detail(mut cmd: Command, label: &str) -> Option<String> {
    cmd.stdout(Stdio::null()).stderr(Stdio::piped());
    match cmd.output() {
        Ok(out) if out.status.success() => {
            info!(target: "taskfleet::supervise", step = label, "cleanup step ok");
            None
        }
        Ok(out) => {
            let detail = String::from_utf8_lossy(&out.stderr).trim().to_string();
            warn!(
                target: "taskfleet::supervise",
                step = label,
                code = out.status.code(),
                detail = %detail,
                "cleanup step non-zero (treated as already-done/refused; continuing)"
            );
            Some(detail)
        }
        Err(e) => {
            warn!(
                target: "taskfleet::supervise",
                step = label,
                error = %e,
                "cleanup step could not spawn (continuing)"
            );
            Some(format!("spawn failed: {e}"))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt as _;

    #[test]
    fn nul_worktree_parser_preserves_path_whitespace_exactly() {
        let bytes = b"worktree /tmp/trailing \0HEAD abc\0branch refs/heads/wt/test\0\0";
        assert_eq!(
            parse_worktree_registrations(bytes),
            Some(vec![WorktreeRegistration {
                path: "/tmp/trailing ".to_string(),
                branch: Some("wt/test".to_string()),
            }])
        );
    }
    use tempfile::TempDir;

    /// Run real `git <args>` in `cwd`, asserting success. Sets up fixture repos
    /// for the tests below against a real git binary.
    fn git(cwd: &std::path::Path, args: &[&str]) {
        let ok = Command::new("git")
            .current_dir(cwd)
            .args(args)
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .unwrap()
            .success();
        assert!(ok, "git {args:?} failed in {cwd:?}");
    }

    /// A real repo with one commit on `main` and a linked worktree on `wt/foo`,
    /// returning `(repo, worktree)`.
    fn init_repo_with_worktree(tmp: &TempDir) -> (std::path::PathBuf, std::path::PathBuf) {
        let repo = tmp.path().join("repo");
        std::fs::create_dir_all(&repo).unwrap();
        git(&repo, &["init", "-q", "-b", "main"]);
        git(&repo, &["config", "user.email", "t@example.com"]);
        git(&repo, &["config", "user.name", "t"]);
        std::fs::write(repo.join("README"), "x").unwrap();
        git(&repo, &["add", "-A"]);
        git(&repo, &["commit", "-qm", "init"]);
        let wt = tmp.path().join("wt");
        git(
            &repo,
            &[
                "worktree",
                "add",
                "-q",
                "-b",
                "wt/foo",
                wt.to_str().unwrap(),
            ],
        );
        (repo, wt)
    }

    fn branch_exists(repo: &std::path::Path, branch: &str) -> bool {
        Command::new("git")
            .current_dir(repo)
            .args(["rev-parse", "--verify", "--quiet", branch])
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .unwrap()
            .success()
    }

    /// Write an executable fake `git` that always exits non-zero, to exercise the
    /// conservative-on-error branches without a real repo.
    fn failing_git(dir: &std::path::Path) -> String {
        let p = dir.join("fake-git.sh");
        std::fs::write(&p, "#!/bin/sh\nexit 3\n").unwrap();
        std::fs::set_permissions(&p, std::fs::Permissions::from_mode(0o755)).unwrap();
        p.to_str().unwrap().to_string()
    }

    #[test]
    fn rev_list_count_counts_commits_ahead() {
        let tmp = TempDir::new().unwrap();
        let (repo, wt) = init_repo_with_worktree(&tmp);
        let g = Git::with_bin("git");
        let repo_s = repo.to_str().unwrap();
        // wt/foo == main → 0 ahead of main.
        assert_eq!(g.rev_list_count(repo_s, "main", "wt/foo"), Some(0));
        // Add a commit on wt/foo → 1 ahead of main.
        std::fs::write(wt.join("f"), "y").unwrap();
        git(&wt, &["add", "-A"]);
        git(&wt, &["commit", "-qm", "work"]);
        assert_eq!(g.rev_list_count(repo_s, "main", "wt/foo"), Some(1));
    }

    #[test]
    fn rev_list_count_none_on_git_error() {
        let tmp = TempDir::new().unwrap();
        let g = Git::with_bin(failing_git(tmp.path()));
        assert_eq!(g.rev_list_count("/nonexistent", "main", "wt/foo"), None);
    }

    /// An empty endpoint must NOT be spawned as `git rev-list --count ..<oid>`
    /// (which git resolves against ambient `HEAD`). It fails closed → `None`
    /// WITHOUT running git (issue `detached-head-teardown-commit-loss`, review
    /// finding A). Proven against a real repo: even with valid refs available, an
    /// empty side returns `None`, never a 0 count from an ambient-HEAD fallback.
    #[test]
    fn rev_list_count_rejects_empty_endpoint() {
        let tmp = TempDir::new().unwrap();
        let (repo, _wt) = init_repo_with_worktree(&tmp);
        let g = Git::with_bin("git");
        let repo_s = repo.to_str().unwrap();
        assert_eq!(g.rev_list_count(repo_s, "", "wt/foo"), None);
        assert_eq!(g.rev_list_count(repo_s, "main", ""), None);
        assert_eq!(g.rev_list_count(repo_s, "", ""), None);
    }

    #[test]
    fn head_oid_and_branch_track_the_worktree() {
        let tmp = TempDir::new().unwrap();
        let (_repo, wt) = init_repo_with_worktree(&tmp);
        let g = Git::with_bin("git");
        let wt_s = wt.to_str().unwrap();
        // On a branch: head_branch names it; head_oid resolves the tip.
        assert_eq!(g.head_branch(wt_s).as_deref(), Some("wt/foo"));
        let on_branch = g.head_oid(wt_s).expect("HEAD resolves on a branch");
        // A full object id is 40 hex chars (SHA-1) or 64 (SHA-256) — accept both
        // so the test is portable to a SHA-256-configured git.
        assert!(
            (on_branch.len() == 40 || on_branch.len() == 64)
                && on_branch.bytes().all(|b| b.is_ascii_hexdigit()),
            "a full object id is 40 or 64 hex chars, got {on_branch:?}"
        );
        // Detach HEAD: head_branch is now None (detached), head_oid still resolves.
        git(&wt, &["checkout", "--detach", "-q"]);
        assert_eq!(
            g.head_branch(wt_s),
            None,
            "a detached HEAD has no symbolic branch"
        );
        assert_eq!(
            g.head_oid(wt_s).as_deref(),
            Some(on_branch.as_str()),
            "detach does not move the commit"
        );
    }

    #[test]
    fn head_oid_and_branch_none_on_git_error() {
        let tmp = TempDir::new().unwrap();
        // A real dir that is not a git repo → both probes fail (non-zero exit).
        let g = Git::with_bin("git");
        let bare = tmp.path().join("bare");
        std::fs::create_dir_all(&bare).unwrap();
        let bare_s = bare.to_str().unwrap();
        assert_eq!(g.head_oid(bare_s), None);
        assert_eq!(g.head_branch(bare_s), None);
        // A failing git binary declines the same way.
        let fg = Git::with_bin(failing_git(tmp.path()));
        assert_eq!(fg.head_oid("/nonexistent"), None);
        assert_eq!(fg.head_branch("/nonexistent"), None);
    }

    #[test]
    fn is_ancestor_reflects_topology() {
        let tmp = TempDir::new().unwrap();
        let (repo, wt) = init_repo_with_worktree(&tmp);
        let g = Git::with_bin("git");
        let repo_s = repo.to_str().unwrap();
        // Fresh branch == main: each is an ancestor of the other.
        assert!(g.is_ancestor(repo_s, "main", "wt/foo"));
        assert!(g.is_ancestor(repo_s, "wt/foo", "main"));
        // Advance wt/foo: main is still an ancestor of wt/foo, but not vice versa.
        std::fs::write(wt.join("f"), "y").unwrap();
        git(&wt, &["add", "-A"]);
        git(&wt, &["commit", "-qm", "work"]);
        assert!(g.is_ancestor(repo_s, "main", "wt/foo"));
        assert!(!g.is_ancestor(repo_s, "wt/foo", "main"));
    }

    #[test]
    fn is_ancestor_false_on_unknown_ref() {
        let tmp = TempDir::new().unwrap();
        let (repo, _wt) = init_repo_with_worktree(&tmp);
        let g = Git::with_bin("git");
        assert!(!g.is_ancestor(repo.to_str().unwrap(), "main", "does/not/exist"));
    }

    #[test]
    fn main_worktree_resolves_from_linked() {
        let tmp = TempDir::new().unwrap();
        let (repo, wt) = init_repo_with_worktree(&tmp);
        let g = Git::with_bin("git");
        let main = g.main_worktree(wt.to_str().unwrap()).unwrap();
        assert_eq!(
            std::fs::canonicalize(&main).unwrap(),
            std::fs::canonicalize(&repo).unwrap()
        );
    }

    #[test]
    fn worktree_remove_removes_and_is_lenient() {
        let tmp = TempDir::new().unwrap();
        let (repo, wt) = init_repo_with_worktree(&tmp);
        let g = Git::with_bin("git");
        let repo_s = repo.to_str().unwrap();
        assert!(g.worktree_remove(repo_s, wt.to_str().unwrap(), true));
        assert!(!wt.exists());
        // Second remove of an already-gone worktree is a lenient no-op (false).
        assert!(!g.worktree_remove(repo_s, wt.to_str().unwrap(), true));
    }

    /// Non-force removal is the atomic dirty-check: it removes a genuinely CLEAN
    /// worktree but REFUSES a dirty one (an untracked file), leaving it in place —
    /// so a TOCTOU race that dirties the tree between the pre-check and removal
    /// cannot silently discard the work (issue `non-merge-teardown-dirty-worktree`).
    #[test]
    fn worktree_remove_nonforce_refuses_dirty_but_removes_clean() {
        let tmp = TempDir::new().unwrap();
        let (repo, wt) = init_repo_with_worktree(&tmp);
        let g = Git::with_bin("git");
        let repo_s = repo.to_str().unwrap();
        // An untracked file makes non-force removal refuse; the worktree survives.
        std::fs::write(wt.join("scratch"), "dirt").unwrap();
        assert!(!g.worktree_remove(repo_s, wt.to_str().unwrap(), false));
        assert!(wt.exists(), "non-force must not delete a dirty worktree");
        // Clean it up; now non-force removal succeeds.
        std::fs::remove_file(wt.join("scratch")).unwrap();
        assert!(g.worktree_remove(repo_s, wt.to_str().unwrap(), false));
        assert!(!wt.exists());
    }

    /// `worktree_status_clean` is a three-state answer, and `--untracked-files=all`
    /// makes an untracked file register as dirty even under
    /// `status.showUntrackedFiles=no` — the config that would otherwise hide it and
    /// let a non-force removal delete it (issue `non-merge-teardown-dirty-worktree`).
    #[test]
    fn worktree_status_clean_tristate_and_uall_defeats_showuntrackedfiles_no() {
        let tmp = TempDir::new().unwrap();
        let (_repo, wt) = init_repo_with_worktree(&tmp);
        let g = Git::with_bin("git");
        let wt_s = wt.to_str().unwrap();
        assert_eq!(g.worktree_status_clean(wt_s), Some(true), "clean tree");
        // Hide untracked files via config — the -uall override must still see them.
        git(&wt, &["config", "status.showUntrackedFiles", "no"]);
        std::fs::write(wt.join("agent-new.rs"), "work").unwrap();
        assert_eq!(
            g.worktree_status_clean(wt_s),
            Some(false),
            "untracked file must count as dirty despite showUntrackedFiles=no"
        );
        // A non-repo dir → status errors → Unverifiable (None).
        assert_eq!(g.worktree_status_clean(tmp.path().to_str().unwrap()), None);
    }

    /// The crux invariant: `-d` (force == false) REFUSES an unmerged branch,
    /// `-D` (force == true) force-deletes it.
    #[test]
    fn branch_delete_d_refuses_unmerged_but_big_d_forces() {
        let tmp = TempDir::new().unwrap();
        let (repo, wt) = init_repo_with_worktree(&tmp);
        let g = Git::with_bin("git");
        let repo_s = repo.to_str().unwrap();
        // Give wt/foo an unmerged commit, then detach the worktree so the branch
        // is deletable-in-principle from the main repo.
        std::fs::write(wt.join("f"), "y").unwrap();
        git(&wt, &["add", "-A"]);
        git(&wt, &["commit", "-qm", "unmerged work"]);
        assert!(g.worktree_remove(repo_s, wt.to_str().unwrap(), true));
        assert!(branch_exists(&repo, "wt/foo"));

        // `-d` refuses: the branch has commits not merged into HEAD (main).
        let detail = g.branch_delete(repo_s, "wt/foo", false);
        assert!(detail.is_some(), "-d must refuse an unmerged branch");
        assert!(
            branch_exists(&repo, "wt/foo"),
            "branch preserved by -d refusal"
        );

        // `-D` force-deletes it.
        assert_eq!(g.branch_delete(repo_s, "wt/foo", true), None);
        assert!(!branch_exists(&repo, "wt/foo"));
    }

    #[test]
    fn branch_delete_d_succeeds_on_merged_branch() {
        let tmp = TempDir::new().unwrap();
        let (repo, wt) = init_repo_with_worktree(&tmp);
        let g = Git::with_bin("git");
        let repo_s = repo.to_str().unwrap();
        // wt/foo is at main (fully merged); detach worktree then `-d` succeeds.
        assert!(g.worktree_remove(repo_s, wt.to_str().unwrap(), true));
        assert_eq!(g.branch_delete(repo_s, "wt/foo", false), None);
        assert!(!branch_exists(&repo, "wt/foo"));
    }

    fn local_config(repo: &std::path::Path) -> String {
        let out = Command::new("git")
            .current_dir(repo)
            .args(["config", "--local", "--list"])
            .output()
            .unwrap();
        String::from_utf8(out.stdout).unwrap()
    }

    #[test]
    fn workmux_meta_remove_is_exact_and_fails_closed_while_handle_is_registered() {
        let tmp = TempDir::new().unwrap();
        let (repo, wt) = init_repo_with_worktree(&tmp);
        let g = Git::with_bin("git");
        let repo_s = repo.to_str().unwrap();
        let wt_s = wt.to_str().unwrap();
        git(&repo, &["config", "workmux.worktree.wt.mode", "window"]);
        git(&repo, &["config", "workmux.worktree.wt.x.mode", "window"]);
        git(&repo, &["config", "workmux.worktree.wt2.mode", "window"]);
        assert!(!g.workmux_meta_remove(repo_s, wt_s), "still registered");
        assert!(local_config(&repo).contains("workmux.worktree.wt.mode"));
        git(&repo, &["worktree", "remove", "--force", wt_s]);
        assert!(g.workmux_meta_remove(repo_s, wt_s));
        let config = local_config(&repo);
        assert!(!config.contains("workmux.worktree.wt.mode"), "{config}");
        assert!(config.contains("workmux.worktree.wt.x.mode"), "{config}");
        assert!(config.contains("workmux.worktree.wt2.mode"), "{config}");
        assert!(!g.workmux_meta_remove(repo_s, wt_s), "already gone");
    }

    #[test]
    fn rollback_own_worktree_spares_foreign_registration_with_invisible_checkout() {
        let tmp = TempDir::new().unwrap();
        let (repo, wt) = init_repo_with_worktree(&tmp);
        let foreign = tmp.path().join("foreign-gate");
        git(
            &repo,
            &[
                "worktree",
                "add",
                "-q",
                "--detach",
                foreign.to_str().unwrap(),
            ],
        );
        git(&repo, &["config", "workmux.worktree.wt.mode", "window"]);
        git(
            &repo,
            &["config", "workmux.worktree.foreign-gate.mode", "window"],
        );
        std::fs::rename(&foreign, tmp.path().join("hidden")).unwrap();
        // No path hint: the rollback finds its own checkout by branch.
        Git::with_bin("git").rollback_own_worktree(repo.to_str().unwrap(), "wt/foo", None);
        assert!(!wt.exists());
        assert!(!branch_exists(&repo, "wt/foo"));
        assert!(repo.join(".git/worktrees/foreign-gate").is_dir());
        let config = local_config(&repo);
        assert!(!config.contains("workmux.worktree.wt.mode"), "{config}");
        assert!(
            config.contains("workmux.worktree.foreign-gate.mode"),
            "{config}"
        );
    }

    fn sub_git(cwd: &std::path::Path, args: &[&str]) {
        let mut all = vec![
            "-c",
            "protocol.file.allow=always",
            "-c",
            "user.email=t@example.com",
            "-c",
            "user.name=t",
        ];
        all.extend_from_slice(args);
        git(cwd, &all);
    }

    /// Linked worktree `wt` of a repository with submodule `sub`, initialized.
    fn submodule_worktree(tmp: &TempDir) -> std::path::PathBuf {
        let upstream = tmp.path().join("up");
        std::fs::create_dir_all(&upstream).unwrap();
        sub_git(&upstream, &["init", "-q", "-b", "main"]);
        std::fs::write(upstream.join("lib"), "lib").unwrap();
        sub_git(&upstream, &["add", "-A"]);
        sub_git(&upstream, &["commit", "-qm", "lib"]);
        let repo = tmp.path().join("repo");
        std::fs::create_dir_all(&repo).unwrap();
        sub_git(&repo, &["init", "-q", "-b", "main"]);
        sub_git(
            &repo,
            &["submodule", "add", "-q", upstream.to_str().unwrap(), "sub"],
        );
        sub_git(&repo, &["commit", "-qm", "add sub"]);
        let wt = tmp.path().join("wt");
        sub_git(
            &repo,
            &["worktree", "add", "-q", "-b", "wt/s", wt.to_str().unwrap()],
        );
        sub_git(&wt, &["submodule", "update", "-q", "--init"]);
        wt
    }

    #[test]
    fn submodules_disposable_when_clean_and_published() {
        let tmp = TempDir::new().unwrap();
        let wt = submodule_worktree(&tmp);
        let g = Git::with_bin("git");
        assert_eq!(
            g.worktree_submodules_disposable(wt.to_str().unwrap()),
            Some(true)
        );
        assert_eq!(
            Git::with_bin(failing_git(tmp.path()))
                .worktree_submodules_disposable(wt.to_str().unwrap()),
            None,
            "a git error is unverifiable"
        );
    }

    /// A deinitialized submodule leaves its Git directory in the worktree's
    /// private module storage; a local-only commit there would be deleted by
    /// a forced removal although nothing is checked out.
    #[test]
    fn deinitialized_submodule_with_local_commit_is_not_disposable() {
        let tmp = TempDir::new().unwrap();
        let wt = submodule_worktree(&tmp);
        let sub = wt.join("sub");
        sub_git(&sub, &["checkout", "-q", "-b", "local"]);
        std::fs::write(sub.join("lib"), "changed").unwrap();
        sub_git(&sub, &["commit", "-qam", "local"]);
        sub_git(&sub, &["checkout", "-q", "--detach", "HEAD~1"]);
        sub_git(&wt, &["submodule", "deinit", "-q", "-f", "sub"]);
        let g = Git::with_bin("git");
        assert_eq!(
            g.worktree_has_populated_submodules(wt.to_str().unwrap()),
            Some(true)
        );
        assert_eq!(
            g.worktree_submodules_disposable(wt.to_str().unwrap()),
            Some(false)
        );
    }

    #[test]
    fn stash_inside_submodule_is_not_disposable() {
        let tmp = TempDir::new().unwrap();
        let wt = submodule_worktree(&tmp);
        let sub = wt.join("sub");
        std::fs::write(sub.join("lib"), "stashed").unwrap();
        sub_git(&sub, &["stash", "-q"]);
        let g = Git::with_bin("git");
        assert_eq!(
            g.worktree_submodules_disposable(wt.to_str().unwrap()),
            Some(false)
        );
    }
}
