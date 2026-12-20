//! Terminal-only disposal by local Git containment, not merge authority.
//! Worktree removal stays non-force; a ref deletion is pinned to the checked
//! OID. The run lock serializes Taskfleet operations on this run, not arbitrary
//! Git processes: as with source-relative teardown, concurrent checkout/HEAD
//! changes cannot be fenced by `git worktree remove` itself.

use std::os::unix::fs::MetadataExt as _;
use std::path::Path;
use std::time::{Duration, Instant};

use serde_json::json;
use taskfleet_core::{
    append_and_apply_unlocked, read_manifest_opt, read_node_opt, Node, RunLock, RunPaths,
};

use crate::git::repo::Git;
use crate::run::retained::{discardable_status, paths_equivalent};
use crate::run::worker::{classify_worker, WorkerState};

const REASON: &str = "all retained commits contained by identity or equivalent patch in local source/upstream/remote-tracking refs (no fetch)";

#[derive(Debug, PartialEq, Eq)]
struct Target {
    head: String,
    branch_oid: Option<String>,
    checked_out_branch: Option<String>,
    checkout_id: (u64, u64),
    common_id: (u64, u64),
    common_dir: std::path::PathBuf,
    private_git_id: (u64, u64),
}

fn dir_id(path: &Path) -> Option<(u64, u64)> {
    let meta = path.symlink_metadata().ok()?;
    meta.is_dir().then(|| (meta.dev(), meta.ino()))
}

fn prove(git: &Git, repo: &str, path: &str, source: &str, branch: &str) -> Option<Target> {
    let rows = git.worktree_registrations(repo)?;
    // Never remove the primary worktree, the source checkout, or a stale
    // registration pointing at a different repo. Never delete a branch in
    // use by another registered worktree.
    let checkout = Path::new(path);
    if paths_equivalent(Path::new(repo), checkout)
        || paths_equivalent(Path::new(&rows.first()?.path), checkout)
    {
        return None;
    }
    let owns_path = |row: &crate::git::repo::WorktreeRegistration| {
        paths_equivalent(Path::new(&row.path), checkout)
    };
    let mut matching = rows.iter().filter(|row| owns_path(row));
    let row = matching.next()?;
    if matching.next().is_some()
        || rows
            .iter()
            .any(|row| !owns_path(row) && row.branch.as_deref() == Some(branch))
    {
        return None;
    }
    let checkout_id = dir_id(checkout)?;
    let common = git.common_dir(repo)?;
    if git.common_dir(path)? != common {
        return None;
    }
    let common_id = dir_id(&common)?;
    let private = git.git_dir(path)?.canonicalize().ok()?;
    if private.parent()? != common.join("worktrees") {
        return None;
    }
    let private_git_id = dir_id(&private)?;
    let backlink = std::fs::read_to_string(private.join("gitdir")).ok()?;
    let backlink = Path::new(backlink.strip_suffix('\n')?);
    if private.join(backlink).canonicalize().ok()? != checkout.join(".git").canonicalize().ok()? {
        return None;
    }
    // A clean index can still belong to an unfinished Git operation whose
    // state lives in the worktree's private Git directory, not in status.
    for marker in [
        "rebase-apply",
        "rebase-merge",
        "sequencer",
        "MERGE_HEAD",
        "CHERRY_PICK_HEAD",
        "REVERT_HEAD",
        "BISECT_START",
    ] {
        if !matches!(private.join(marker).symlink_metadata(), Err(err) if err.kind() == std::io::ErrorKind::NotFound)
        {
            return None;
        }
    }
    let head = git.head_oid(path)?;
    let branch_oid = if git.branch_exists(repo, branch)? {
        Some(git.ref_oid(repo, branch)?)
    } else {
        None
    };
    let mut tips = vec![head.clone()];
    tips.extend(branch_oid.iter().cloned());
    if git.uncontained_commits(repo, source, Some(branch), &tips) != Some(0)
        || !git.worktree_containment_clean(path)
        || !git.worktree_private_refs_absent(path)
        || !git.stash_absent(repo)
        || git.head_oid(path).as_deref() != Some(head.as_str())
    {
        return None;
    }
    Some(Target {
        head,
        branch_oid,
        checked_out_branch: row.branch.clone(),
        checkout_id,
        common_id,
        common_dir: common,
        private_git_id,
    })
}

fn force_remove_source_relative_submodules(
    git: &Git,
    repo: &str,
    path: &str,
    source: &str,
    target: &Target,
) -> bool {
    let (Some(source), Some(branch)) = (git.ref_oid(repo, source), target.branch_oid.as_deref())
    else {
        return false;
    };
    git.is_ancestor(repo, branch, &source)
        && git.is_ancestor(repo, &target.head, &source)
        && git.worktree_submodules_disposable(path) == Some(true)
        && git.stash_absent(repo)
        && git.head_oid(path).as_deref() == Some(target.head.as_str())
        && git.worktree_remove(repo, path, true)
}

fn worker_settled(node: &Node) -> bool {
    matches!(
        classify_worker(node),
        WorkerState::Exited | WorkerState::Gone | WorkerState::NoPid
    )
}

/// The ordinary teardown just closed the pane. Give a dying worker a short
/// grace outside the run lock so its shim can record the exit in this tick.
fn wait_for_worker(node: &Node) {
    let deadline = Instant::now() + Duration::from_secs(2);
    while !worker_settled(node) && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(40));
    }
}

/// A linked child may need this checkout or branch as its merge target even
/// after it failed. Use the recorded topology, not a scan of unrelated runs.
fn children_allow_discard(
    git: &Git,
    paths: &RunPaths,
    node: &Node,
    path: &str,
    branch: &str,
    target: &Target,
) -> Option<bool> {
    let runs = paths.root.parent()?;
    for child in &node.children {
        let child_paths =
            RunPaths::from_validated(runs.join(child.run_id.as_str()), child.run_id.clone())
                .ok()?;
        let _read = RunLock::try_acquire_shared_existing(&child_paths.lock()).ok()??;
        let m = read_manifest_opt(&child_paths).ok()??;
        let source = m.source_repo.as_deref()?;
        let uses_target = paths_equivalent(Path::new(source), Path::new(path))
            || (m.source_branch.as_deref() == Some(branch)
                && git.common_dir(source)? == target.common_dir);
        if !uses_target {
            continue;
        }
        let n = read_node_opt(&child_paths, &child.node_id).ok()??;
        if !m.status.is_terminal()
            || !n.status.is_terminal()
            || n.worktree_path
                .as_deref()
                .is_some_and(|p| !matches!(Path::new(p).try_exists(), Ok(false)))
            || n.branch
                .as_deref()
                .is_some_and(|b| git.branch_exists(source, b) != Some(false))
        {
            return Some(false);
        }
    }
    Some(true)
}

pub(super) fn discard(paths: &RunPaths, snapshot: &Node, git: &str) -> Result<(), &'static str> {
    wait_for_worker(snapshot);
    let lock = RunLock::acquire_existing(&paths.lock())
        .map_err(|_| "containment discard could not lock run")?;
    let witness = lock.witness();
    taskfleet_core::replay_unapplied_unlocked(&witness, paths)
        .map_err(|_| "containment discard could not replay run")?;
    let m = read_manifest_opt(paths)
        .ok()
        .flatten()
        .ok_or("source identity unavailable")?;
    let n = read_node_opt(paths, &snapshot.node_id)
        .ok()
        .flatten()
        .ok_or("node identity unavailable")?;
    if m.agent_owner != taskfleet_core::AgentOwner::Taskfleet
        || m.resident.is_some()
        || !discardable_status(m.status)
        || !discardable_status(n.status)
        || n.worktree_path != snapshot.worktree_path
        || n.branch != snapshot.branch
        || n.status != snapshot.status
        || n.last_report != snapshot.last_report
        || !worker_settled(&n)
    {
        return Err("terminal worker or checkout identity not settled for containment discard");
    }
    let repo = m
        .source_repo
        .as_deref()
        .ok_or("no recorded source repository")?;
    let source = m
        .source_branch
        .as_deref()
        .ok_or("no recorded source branch")?;
    let path = n.worktree_path.as_deref().ok_or("no recorded worktree")?;
    let branch = n
        .branch
        .as_deref()
        .filter(|b| !b.is_empty())
        .ok_or("no recorded worker branch")?;
    let g = Git::with_bin(git).local_only();
    let target = prove(&g, repo, path, source, branch)
        .ok_or("checkout or retained commits not proven clean, stash-free and contained")?;
    if children_allow_discard(&g, paths, &n, path, branch, &target) != Some(true) {
        return Err("a linked child's use of the checkout or branch is unresolved");
    }
    // Native merge can recover a terminal run and drops the run flock while
    // it edits Git. Take its repository lock without waiting under our flock.
    let _merge = crate::run::merge::MergeLock::try_acquire(&target.common_dir)
        .map_err(|_| "repository merge lock unavailable; preserving contained checkout")?;
    let receipt = json!({"reason":REASON,"worktree_path":path,"branch":branch,
        "source_branch":source,"head_oid":target.head,"branch_oid":target.branch_oid,
        "checked_out_branch":target.checked_out_branch});
    let seq = append_and_apply_unlocked(
        &witness,
        paths,
        "cleanup.contained_discard_planned",
        Some(&n.node_id),
        None,
        receipt,
    )
    .map_err(|_| "containment discard receipt could not be recorded")?;
    if prove(&g, repo, path, source, branch).as_ref() != Some(&target) {
        return Err("containment discard proof changed before removal");
    }
    if !g.worktree_remove(repo, path, false) {
        // Preserve the existing force exception only for the old source-relative
        // policy. Its independent submodule guard requires source ancestry,
        // cleanliness and no submodule-local commits, not patch equivalence.
        if crate::supervise::outcome::TerminalOutcome::classify(&n)
            .is_some_and(|o| o.teardown() == crate::supervise::outcome::Teardown::PreserveWork)
            || g.worktree_has_populated_submodules(path) != Some(true)
            || prove(&g, repo, path, source, branch).as_ref() != Some(&target)
            || !force_remove_source_relative_submodules(&g, repo, path, source, &target)
        {
            return Err("contained worktree not cleanly removable");
        }
    }
    if !matches!(Path::new(path).symlink_metadata(), Err(e) if e.kind() == std::io::ErrorKind::NotFound)
        || g.common_dir(repo).and_then(|dir| dir_id(&dir)) != Some(target.common_id)
        || g.worktree_registrations(repo).is_none_or(|rows| {
            rows.iter().any(|row| {
                paths_equivalent(Path::new(&row.path), Path::new(path))
                    || row.branch.as_deref() == Some(branch)
            })
        })
    {
        return Err("worktree removal or branch ownership could not be confirmed");
    }
    if let Some(oid) = target.branch_oid.as_ref() {
        if !g.stash_absent(repo)
            || g.uncontained_commits(repo, source, Some(branch), std::slice::from_ref(oid))
                != Some(0)
            || g.branch_delete_oid(repo, &format!("refs/heads/{branch}"), oid)
                .is_some()
        {
            return Err("worktree removed but contained branch deletion refused");
        }
    }
    if m.direct_launch.is_none() {
        let _ = g.workmux_meta_remove(repo, path);
    }
    append_and_apply_unlocked(&witness, paths, "cleanup.contained_discarded", Some(&n.node_id), None,
        json!({"reason":REASON,"proof_seq":seq,"worktree_path":path,"branch":branch,"branch_removed":target.branch_oid.is_some()}))
        .map_err(|_| "contained resources removed but completion receipt could not be recorded")?;
    Ok(())
}
