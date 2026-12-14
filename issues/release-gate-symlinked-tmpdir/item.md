---
created: 2026-12-13
updated: 2026-12-14
type: bug
status: open
priority: normal
provenance: agent
source_ref: taskfleet:01m9qb5eyvc56667csmamj9rv0/release-gate-symlinked-tmpdir
originating_run: 01m9qb5eyvc56667csmamj9rv0
originating_run_kind: spinoff
lane: release-validation
---

# Release validation fails when TMPDIR resolves through a symlink

## Description

The local release gate can block publication on an otherwise unchanged commit if `TMPDIR` is a short, private, disk-backed directory reached through a symlink. During the v0.28.0 cut, nextest reported “worker checkout is not a registered worktree for this repository” in two native merge-recovery tests, so the wrapper correctly withheld the tag. A targeted rerun of both tests at the same commit failed with the symlink and passed when `TMPDIR` pointed to the real directory.

To reproduce, run release-mode nextest for `native_prepared_evidence_alone_does_not_authorize_completion` and `native_producer_recovery_retains_rebased_oid_not_later_source_tip` with `TMPDIR` set first to a short private directory and then to a symlink to that directory. Keep both paths below the Unix-socket path-length limit.

Make fixture paths agree with Git’s worktree paths under either spelling, without weakening the production worktree ownership check. Add coverage with a symlinked temporary root so maintainers do not have to diagnose a false release blocker from an unrelated worktree error.
