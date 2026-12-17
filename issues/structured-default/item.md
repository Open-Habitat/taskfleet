---
created: 2026-12-17
updated: 2026-12-17
type: task
status: untriaged
priority: normal
provenance: chat
source_ref: taskfleet:01ma1x31zk1hc3vg5d1z7ntv66/decision:structured-default
originating_run: 01ma1x31zk1hc3vg5d1z7ntv66
originating_run_kind: technical-decision
preparation: pending
---

# Decide whether to default autonomous Linux runs to structured transport

## Description

Opt-in success alone does not establish that existing terminal profiles can migrate safely. Await explicit maintainer approval for any default change.

ADR 0005 (`docs/decisions/0005-structured-workers.md`), step 9 of 9. Implement after @structured-codex.

## Acceptance criteria

- [ ] Compare paired terminal and structured jobs by qualified harness: confirmed start latency, error visibility, uncertain delivery, orphan processes and duplicate history. Report sample sizes and failures. Verify consumer compatibility and rollback on both supported Linux architectures.
- [ ] Demonstrate no reduction in trust or sandbox policy, no migration of recorded runs and no change to interactive or unsupported hosts. Document incompatible profiles and the explicit terminal override.
- [ ] Record the decision. Change defaults, doctor, snapshots and operator guidance only for approved combinations; otherwise retain opt-in.
