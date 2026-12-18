---
created: 2026-12-18
updated: 2026-12-18
type: bug
reporter: conductor
status: open
priority: normal
---

# direct_launch first_launch_matrix test: checkout_unverified under host load

## Description


Observed once in `scripts/validate-local-release.sh` on a shared host with load average about 11 (ADR 0006 docs-only commit `c527ebf4`): `taskfleet::direct_launch first_launch_matrix_and_exact_cleanup` panicked at `crates/taskfleet/tests/direct_launch.rs:179` with `direct_checkout_unverified` ("checkout did not match the recorded Git registration, branch and base"; delivery unsent, retry_safe false). The same test passed alone right after, and the run's worker had passed the full gate on the same tree.

Find whether the checkout verification can race worktree creation (a real defect in direct launch under load) or whether the test's timing is wrong. If it is the product, a slow host would refuse a legitimate first launch.
