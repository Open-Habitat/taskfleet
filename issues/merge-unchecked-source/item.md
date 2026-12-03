---
created: 2026-12-03
updated: 2026-12-03
type: feature
reporter: jari
status: open
priority: normal
lane: merge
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

- [ ] `run merge` (and the worker's own merge path, and `--dry-run`) succeeds when the source branch exists but is checked out in no worktree, by an atomic CAS ref update to the rebased tip.
- [ ] A source branch that moved while the merge waited still fails with `merge_source_moved`; a source branch that does not exist still fails with an error naming it.
- [ ] Recovery after an interrupted merge (recorded OIDs) decides correctly whether the ref moved in the no-worktree path too.
- [ ] Behaviour when the source branch is checked out is unchanged.
- [ ] Tests cover the no-worktree merge, the CAS refusal and dry-run.
- [ ] Docs and the merge skill/error text no longer tell the caller the branch must be checked out.
