---
created: 2027-01-01
updated: 2027-01-01
type: bug
status: untriaged
priority: normal
provenance: chat
source_ref: chat:teardown-undeletable-file
---

# Teardown stops halfway on an undeletable file, and discard then refuses

## Description

When a worktree contains a file the supervisor cannot delete, teardown stops halfway, and `run discard` then refuses to finish it.

Seen case: a worker ran a test as root in its worktree, which left a root-owned `__pycache__` directory there. The run merged normally. Afterwards the worktree directory still existed with part of its files, but its `.git` file and its registration in `git worktree list` were gone, and the branch was still there. `run wait` reported the node as retained work with `reason: done-with-unverifiable-retained-work`, `cleanliness: unverifiable`.

`taskfleet run discard <run-id> --reason ...` then answered `preserved_work_unverifiable`: "repository, worktree registration, branch binding, cleanliness, or commit state could not be verified; refusing discard". Neither message names the file that could not be deleted. The way out was to remove the blocking directory and the rest of the worktree by hand, after which `run discard` succeeded and removed the branch.

To reproduce: in a disposable repository, let a run's worktree hold a directory the user cannot delete from (owned by another user, or a non-empty directory with mode `0555`), then merge the run.

Expected: teardown either leaves the worktree intact and registered, or leaves a state that `run discard` can finish once the obstacle is gone. The attention reason and the refusal name the path that could not be removed.
