---
created: 2026-12-03
updated: 2026-12-03
type: feature
reporter: jari
status: done
priority: normal
lane: merge
closed: 2026-12-03
closed_by: taskfleet-worker
---

# run merge into a source branch that is not checked out

## Description

`run merge` fails with `merge_failed` ("target branch '<source>' is not checked
out in any worktree") when the run's `source_branch` is not checked out in any
worktree. A conductor that runs several feature-branch workers while keeping its
own checkout on `main` meets this every time; today the only way through is to
`git worktree add <path> <branch>` by hand and retry.

The worker is rebased in its own worktree and the target only ever takes a
fast-forward (`merge --ff-only`). When no worktree has the source branch checked
out, that fast-forward is a pure ref move, so it does not need a checkout at all:
move `refs/heads/<source>` from the recorded source OID to the rebased worker tip
with a compare-and-swap (`git update-ref refs/heads/<source> <new> <old>`), under
the same merge lock and with the same `merge_source_moved` CAS semantics. No
temporary worktree, no checkout of somebody else's files.

When the source branch *is* checked out somewhere, behaviour stays as it is
(ff-only in that worktree, so its files follow the ref and the tracked-dirty
guard still applies).

## Acceptance Criteria

- [x] `run merge` (and the worker's own merge path, and `--dry-run`) succeeds when the source branch exists but is checked out in no worktree, by an atomic CAS ref update to the rebased tip.
- [x] A source branch that moved while the merge waited still fails with `merge_source_moved`; a source branch that does not exist still fails with an error naming it.
- [x] Recovery after an interrupted merge (recorded OIDs) decides correctly whether the ref moved in the no-worktree path too.
- [x] Behaviour when the source branch is checked out is unchanged.
- [x] Tests cover the no-worktree merge, the CAS refusal and dry-run.
- [x] Docs and the merge skill/error text no longer tell the caller the branch must be checked out.

## Resolution

### 2026-12-03T16:43:00Z · @taskfleet-worker

Done. With no worktree holding the source branch, run merge rebases the worker in its own worktree and moves refs/heads/<source> by an atomic update-ref CAS from the recorded source OID under the merge lock (merge.rs resolve_merge_target / MergeTarget::RefOnly). Checked-out path unchanged. Covers worker's own merge, --source, --dry-run, salvage and land (shared driver), and recovery (ref-based, test kills the driver right after update-ref). Tests: run_merge.rs recorded_source_not_checked_out_merges_by_ref_update, unchecked_source_ahead_of_worker_is_rebased_then_moved, dry_run_accepts_unchecked_source, missing_source_branch_is_named, auto_detect_falls_back_to_unchecked_main_ref, unchecked_source_moved_while_waiting_refuses_merge, killed_driver_after_unchecked_ref_update_is_recovered.

Decisions for later review:
- Auto-detection (no recorded or given source) falls back from a main/master checkout to an existing local main, then master, branch ref. Consistent with run state, which records a source as a short local branch name; it only affects legacy runs without source_branch.
- The checkout state is re-resolved under the merge lock; if the source was checked out or un-checked-out while waiting, the merge fails with merge_failed and asks for a retry rather than switching modes.
- Caller-owned runs are unchanged: their authority check still requires the source branch checked out in the recorded source repository, since that check is part of the caller identity fence.
- A source branch that does not exist now fails with merge_failed naming it (message changed from 'cannot resolve source ref for transaction').
