---
created: 2026-12-17
updated: 2026-12-17
type: bug
reporter: jari
status: open
priority: normal
lane: first-create-handshake-timeout
---

# run create sometimes fails with worker_handshake_timeout on the first try

_Source: chat_

## Description

Anonymized report from a production deployment.

`taskfleet run create --kind spinoff --headless --profile <claude profile> ...` returned `worker_handshake_timeout: worker did not publish a PID handshake within 90s`. No run was listed afterwards, and an identical retry succeeded immediately.

## Expected

The first launch succeeds, or the error says whether anything was left behind and whether a retry is safe.

## Acceptance Criteria

- [ ] Root cause of the slow first handshake found (cold start of the harness, user unit startup, or similar) and the timeout or startup path fixed.
- [ ] On timeout, the error reports what state remains (none, a `.creating` record, a worktree) and whether retry is safe; leftovers are cleaned or adoptable.
