---
created: 2026-12-17
updated: 2026-12-17
type: task
status: untriaged
priority: normal
provenance: chat
source_ref: taskfleet:01ma1x31zk1hc3vg5d1z7ntv66/decision:structured-pi-rpc
originating_run: 01ma1x31zk1hc3vg5d1z7ntv66
originating_run_kind: technical-decision
preparation: ready
---

# Drive Pi RPC with one activity and error source

## Description

Pi can finish several turns in one task. Map a pinned Pi RPC stream to the shared adapter contract without pretending a model response is a report.

ADR 0005 (`docs/decisions/0005-structured-workers.md`), step 4 of 9. Implement after @structured-delivery.

## Acceptance criteria

- [ ] A scripted Pi executable checks private session identity, trust, correlated prompt/steer/follow-up, literal slash input, dialog before ack, abort with queued input, extension-only completion and resume. Reject incompatible versions before user work.
- [ ] Run worker-telemetry-v1 fixtures with a single producer. Retry then success clears the error; exhausted quota, interrupted response and broken transport remain distinct. Test tool nesting, late frames and usage deduplication.
- [ ] No stream sequence can land a branch, forge a round report or cause a second model submission. Exercise with no terminal binaries available.
