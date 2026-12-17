---
created: 2026-12-17
updated: 2026-12-17
type: task
status: untriaged
priority: normal
provenance: chat
source_ref: taskfleet:01ma1x31zk1hc3vg5d1z7ntv66/decision:structured-controls
originating_run: 01ma1x31zk1hc3vg5d1z7ntv66
originating_run_kind: technical-decision
preparation: ready
---

# Expose structured decisions, receipts and conversation references

## Description

A parent needs to answer a native dialog and inspect delivery even after reconnecting, without injecting text into a terminal.

ADR 0005 (`docs/decisions/0005-structured-workers.md`), step 5 of 9. Implement after @structured-pi-rpc.

## Acceptance criteria

- [ ] Exercise run message with stable request keys, 32 KiB validation, active steering, explicit follow-up, rejection and uncertain receipt lookup. Typed dialog inspection and reply work over private input, not argv; stale or mismatched approval fails closed.
- [ ] Snapshot show/list/wait and default versus terminal waits for concurrent node ask, native decision, final turn error, transport loss and clean unreported exit. Keep existing ask, landing and exit grading semantics.
- [ ] Publish additive transcript and control fixtures usable by Open Habitat: live to archived Pi, missing/truncated history, visibility denial and reconnect without duplicates. No fabricated attach command. Update help, contracts and bundled guidance.
