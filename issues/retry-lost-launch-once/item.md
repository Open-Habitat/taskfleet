---
created: 2026-12-25
updated: 2026-12-25
type: bug
status: fixed
priority: normal
related: ['@first-create-handshake-timeout']
preparation: ready
lane: first-create-handshake-timeout
lane_seq: 20
closed: 2026-12-25
---

# A lost launch command costs 90 seconds and a manual retry

`run create` still fails now and then with `worker_handshake_timeout` although nothing is wrong: the pane's shell drops the typed launch command while it starts (`first-create-handshake-timeout` has the cause, which is upstream). Seen twice in one day on 0.35.0, once in five creations in a row and once in the release gate. Both times `launcher_entry_unobserved`, `launcher_fenced: true`, everything absent, `retry_safe: true`, and an identical request worked at once. The caller has waited 90 seconds, and an unattended script may not retry at all.

- [x] When the launcher has not been entered within a much shorter time (measure what a loaded host needs; the PID handshake after entry keeps its 90 seconds), Taskfleet fences it, cleans up as today, and tries once more by itself when the cleanup is verified.
- [x] The second try is a new launch under the same request, run id and idempotency key as far as readers can tell; nothing can start twice.
- [x] When cleanup cannot be verified, or the second try fails too, the error is today's, and says that two tries were made.
- [x] A successful second try is visible in the run's record, so that we see how often it happens.

## Resolution

### 2026-12-25T01:44:40Z · @issuectl

Launcher entry is now observed with the exclusive receipt: a lost dispatch is fenced, verified and retried once under the same request, run id and idempotency key, with a worker.launch_retried event; failures report launch_attempts. See result.md.
