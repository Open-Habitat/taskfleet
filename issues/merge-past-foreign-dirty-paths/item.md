---
created: 2026-12-17
updated: 2026-12-17
type: feature
reporter: jari
status: testing
priority: normal
lane: merge-past-foreign-dirty-paths
---

# run merge cannot land while the target checkout has unrelated uncommitted changes

_Source: chat_

## Description

Anonymized report from a production deployment.

A worker finished, passed its gate and called `taskfleet run merge`. The target repository's main checkout had another session's uncommitted edit in an unrelated file. The merge was refused, the worker retried for two hours, and the run ended failed with its commit preserved. The operator then landed the same patch by cherry-picking it onto `origin/main` in a detached worktree.

## Expected

`run merge` can land a branch whose changes do not touch the dirty paths (for example by building the merge in a temporary worktree and fast-forwarding the target branch ref, updating the checkout only where it is clean), or the refusal names the blocking path and offers that route. A worker should not spend hours retrying a refusal it cannot resolve.

## Acceptance Criteria

- [x] A branch whose changes are disjoint from the dirty paths lands without touching the other session's uncommitted edit.
- [x] A real overlap is refused promptly, naming the paths.
- [x] The worker-facing guidance stops retrying a refusal that names a foreign dirty path for longer than a bounded time.

## Implementation

The merge driver refused every tracked or staged edit in the target checkout before asking Git to fast-forward. It now checks the actual delta from the source tip to the rebased worker tip. Disjoint edits stay in the target index and checkout; overlapping tracked paths are reported as `merge_target_dirty`, including case aliases when the target uses `core.ignorecase`. Git performs the final fast-forward without autostash, squash, or permission to overwrite ignored files. Git names untracked files or directories in the way without Taskfleet scanning unrelated ignored build output. Worker guidance requires a confirmed change before any retry.

## Tests

- Reproduced the preserved staged and unstaged edits using a Git fast-forward in a disposable repository. Both new tracked-edit regressions failed against the original Taskfleet backend.
- Release-mode `run_merge`, `run_salvage`, `e2e_spinoff`, `resident`, and `skill` integration tests passed. Coverage includes changes on a diverged source, an identical staged edit, a case-folded staged collision, untracked and ignored collisions, and read-only previews. The case-folded test exercises Git’s case policy on Linux, not a case-insensitive filesystem.
