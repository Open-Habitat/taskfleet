---
created: 2026-12-17
updated: 2026-12-17
type: task
status: testing
priority: normal
provenance: chat
source_ref: taskfleet:01ma1x31zk1hc3vg5d1z7ntv66/decision:structured-delivery
originating_run: 01ma1x31zk1hc3vg5d1z7ntv66
originating_run_kind: technical-decision
preparation: ready
---

# Make structured commands recoverable without blind replay

## Description

A client timeout can follow a successful write. Give initial input, messages and control replies durable identities and explicit outcomes.

ADR 0005 (`docs/decisions/0005-structured-workers.md`), step 3 of 9. Implement after @structured-attempt-owner.

## Acceptance criteria

- [ ] Implement the ADR outbox, private payload lifecycle, metadata receipts and duplicate-key lookup across restarts. Fault each fsync, write and acknowledgement; one write at most per request, no silent loss or automatic replay of uncertainty.
- [ ] Exercise bounded duplex framing, slow readers, malformed input, stderr flood and a dialog before prompt acknowledgement. Keep control capacity available and never drop a decision silently.
- [ ] Validate reply type, generation and deadline; simultaneous replies have one winner. Redaction tests scan logs, events, process arguments and telemetry for canaries; reject unsafe paths and peers.

## Agent Runs

### 2026-12-17T14:58:49Z · @taskfleet-agent

Verification: structured delivery is fixture-only. The offline suite covers private body publication cuts, pipe/ack crash cuts, receipt identity, typed replies, and bounded duplex I/O; the opt-in structured-owner smoke checks real user-manager containment and reconnect. No profile activation or state-schema change.
