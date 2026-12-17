---
created: 2026-12-17
updated: 2026-12-17
type: feature
reporter: jari
status: open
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

- [ ] A branch whose changes are disjoint from the dirty paths lands without touching the other session's uncommitted edit.
- [ ] A real overlap is refused promptly, naming the paths.
- [ ] The worker-facing guidance stops retrying a refusal that names a foreign dirty path for longer than a bounded time.
