---
created: 2026-11-29
updated: 2026-12-01
type: bug
reporter: jari
status: fixed
priority: normal
closed: 2026-12-01
closed_by: agent:open-habitat-dev-conductor
---

# A clean worktree with initialized submodules is preserved instead of torn down, and nothing removes it

## Description

A spinoff with a read-only task made no commits and closed with a successful
`node report` (a plain success, not `run merge`). The supervisor's
source-relative teardown found no unmerged commits, but `git worktree remove`
without `--force` refused, so it recorded `cleanup.branch_preserved` with
reason "worktree not cleanly removable (dirty/locked; preserved for retry)" and
kept the worktree and branch. The run is `done`, and `run show` / `run wait`
report `error: done run still owns worktree or branch`.

The refusal came from submodules, not dirt: the source repository has
submodules that were initialized in the worktree, and Git refuses any
non-force removal of such a worktree ("fatal: working trees containing
submodules cannot be moved or removed") even when it and its submodules are
clean. Reproduced with a fresh repository: one submodule, `submodule update
--init` in a linked worktree, `git status --porcelain --ignore-submodules=none`
empty, and `git worktree remove` exits 128.

Nothing in Taskfleet can then remove it. `run discard` already knows about
populated submodules (it requires `--force` for them), but it accepts only
failed or cancelled runs, so the parent removes the worktree and branch by
hand with `git worktree remove --force`.

Expected: when the non-force removal of a non-merge teardown is refused and the
worktree has populated submodules but is verifiably clean, including inside
the submodules, the supervisor removes it with force, like any clean worktree.
A worktree that cannot be verified clean stays preserved. Separately, `run
discard` should accept a `done` run that still owns resources, so a residue
from any future case has a supported way out.

Observed with Taskfleet 0.22.0 on Linux.

## Decisions

### 2026-11-29T19:17:40Z · @jari

Accepted for implementation (Jari 29.11.2026).

## Resolution

### 2026-12-01T05:35:29Z · @agent:open-habitat-dev-conductor

Fixed in the commit below; the worker hung after a quota outage and the conductor finished it from its branch after a green local gate.
