---
created: 2026-12-20
updated: 2026-12-20
type: feature
reporter: conductor
status: testing
preparation: ready
priority: normal
---

# Discard preserved work automatically once every commit is already landed or published

## Description


The product owner (20.12.2026): a finished run whose preserved work is already elsewhere should not need a person or agent to clean it up. Seen case: a run on a maintenance branch was reported `done-with-unmerged-work`, `verification: unverifiable`, because its worktree held another local branch (a later run continued in it); `run discard` refused, although every commit was on the remote branch by identity or patch (`git cherry`) and the tree was clean.

Expected: (1) verification recognises containment by commit identity or patch-equivalence in the run's source branch, its upstream, or any remote-tracking branch, also when the worktree has a different branch checked out than the run's; (2) when a terminal run's worktree is clean (no changes, no untracked files, no stash) and every preserved commit is so contained, the supervisor (or a later reconcile) discards it automatically and records why; (3) anything not provably contained stays preserved exactly as today. Never discard on doubt.
