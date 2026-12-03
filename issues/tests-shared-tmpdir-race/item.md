---
created: 2026-12-03
updated: 2026-12-03
type: bug
reporter: jari
status: fixed
priority: normal
lane: gate-flakes
closed: 2026-12-03
closed_by: taskfleet-worker
---

# Tests with a fixed run id race on a shared $TMPDIR/.creating/pi-sessions directory

## Description

The v0.24.0 cut's local gate failed once on
`supervise::tests::profile_retry_uses_recorded_candidate_and_absolute_attempt`:

    mkdir $TMPDIR/.creating/pi-sessions/01jxwd0000000000000000000w: File exists (os error 17)

The same tree passed the gate before and after. The test (and others) use the
fixed run id `01jxwd0000000000000000000w`, and the Pi-session staging path is
derived from the run root's grandparent (the state root). When a test's run
root sits directly under its tempdir, the state root becomes the shared
`$TMPDIR`, so concurrently running tests with the same run id race on one
`.creating/pi-sessions/<id>` directory outside their own temp dirs.

## Acceptance Criteria

- [x] Every test that reaches the `.creating/pi-sessions` path has a private state root inside its own tempdir; nothing is written directly under `$TMPDIR`.
- [x] A regression check (e.g. running the affected tests with a shared, pre-populated `TMPDIR`) shows the collision cannot recur.

## Resolution

### 2026-12-03T17:41:57Z · @taskfleet-worker

Supervisor unit-test fixtures (helpers in supervise/{mod,cleanup,notify,capture}.rs) now publish run roots at <tempdir>/runs/<id>, so the derived state root is the test's own tempdir. Production path logic was correct (runs always live at <state root>/runs/<id>) and is unchanged. Regression check: validate-local-release.sh runs nextest under a private TMPDIR whose .creating is a read-only file; before the fix this made empty_handed_death_retries_and_then_succeeds and profile_retry_uses_recorded_candidate_and_absolute_attempt fail deterministically, after it the whole suite passes. test-local-release-validation.sh pins the tripwire in the gate.
