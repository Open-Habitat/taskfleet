---
created: 2026-12-17
updated: 2026-12-17
type: task
status: untriaged
priority: normal
provenance: chat
source_ref: taskfleet:01ma1x31zk1hc3vg5d1z7ntv66/decision:structured-codex
originating_run: 01ma1x31zk1hc3vg5d1z7ntv66
originating_run_kind: technical-decision
preparation: ready
---

# Run one pinned Codex app-server per attempt

## Description

A successful turn/start can precede a failed turn. Bind each command to the intended thread and turn, and expose history independently of the server.

ADR 0005 (`docs/decisions/0005-structured-workers.md`), step 8 of 9. Implement after @structured-claude.

## Acceptance criteria

- [ ] Fake stdio server tests initialization, policy mismatch, stale steer, typed approvals and user input, retry recovery, failed completion, interruption with late tool events, account limits and thread usage. No shared process or implicit approval.
- [ ] Publish bounded private conversation entries and safe transcript references with consumer fixtures; reject foreign paths and stale writers. Test resume on a fresh process without replaying the brief.
- [ ] Before enabling, record a bounded authenticated smoke including successful tool use, approval, question, steer, interrupt, usage and resume. Document pinned compatibility, telemetry eligibility and rollback.
