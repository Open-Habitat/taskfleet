---
created: 2026-12-21
updated: 2026-12-21
type: bug
status: testing
priority: normal
preparation: ready
---

# Released Pi conversation smoke never reaches idle: invalid conversation manifest

## Description

With the released 0.30.0 Linux x86-64 binary, standalone Pi 1.10.0 at the documented digest and the tagged `scripts/conversation-pi-smoke.py`, a disposable format-5 home with the Linux user manager and a loopback model: the conversation is created but never reaches `idle`. After the attempt exits, the supervisor reports `corrupt_state` / `invalid conversation manifest`, and the smoke's End cleanup does not reach `cancelled`. Reproduced twice by an Open Habitat integration worker on 21.12.2026.

Expected: the released smoke passes end to end (start, idle, send, typed reply, Stop, End) in that environment, and an attempt that fails before readiness leaves a readable manifest and a clean cancel.
