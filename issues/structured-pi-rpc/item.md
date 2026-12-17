---
created: 2026-12-17
updated: 2026-12-17
type: task
status: testing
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

## Agent Runs

### 2026-12-17T15:46:39Z · @taskfleet-agent

Verification: the scripted Pi 1.10 RPC peer covers the private session and startup gate, one-use delivery, reply-before-ack, settled/retry/error/usage, and clear-queue-before-abort. The adapter is fixture-only. Pi does not offer a native expected-turn compare-and-swap; the adapter fences a stranded native queue instead of carrying it into a later prompt. Real executable/configuration qualification and resident activation remain in the release step. State schema stays at 5.
