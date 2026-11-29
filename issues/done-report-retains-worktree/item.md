---
created: 2026-11-29
updated: 2026-11-29
type: bug
reporter: jari
status: untriaged
priority: normal
---

# A done run closed by node report keeps its worktree and branch, and nothing removes them

## Description

A spinoff whose task was read-only was told by its brief to finish by
reporting done without commits. It made no commits and ended with a
successful `node report` instead of `run merge`. The supervisor marked the run
`done`, recorded `cleanup.branch_preserved`, and kept the worktree and branch.
`run show` and `run wait` now report `error: done run still owns worktree or
branch` with a clean worktree and no unmerged commits. `run discard` accepts
only failed or cancelled runs, so nothing in Taskfleet removes them; the parent
has to run `git worktree remove` and `git branch -D` by hand, and in a
repository with submodules `git worktree remove` needs `--force`.

The same shape is documented as correct in two places: `taskfleet-overview`
says a direct `node report` is for a blocked outcome with nothing to merge, and
`fan-out` says a driver that merged its children straight into the source
"closes with a direct report". Both leave a done run holding resources that no
command removes.

Expected: a done run whose worktree is clean and whose branch has no commits
beyond its source is torn down like a merged one, or `run discard` accepts such
a run (with the same verification it does for failed runs). Whichever is
chosen, the skills should say how a read-only spinoff closes, since briefs
currently improvise it.

Observed with Taskfleet 0.22.0 on Linux.
