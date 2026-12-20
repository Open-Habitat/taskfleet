---
created: 2026-12-17
updated: 2026-12-20
type: task
status: obsolete
priority: normal
provenance: chat
source_ref: taskfleet:01ma1x31zk1hc3vg5d1z7ntv66/decision:structured-claude
originating_run: 01ma1x31zk1hc3vg5d1z7ntv66
originating_run_kind: technical-decision
preparation: ready
closed: 2026-12-20
---

# Qualify Claude stream-json with a pre-work permission gate

## Description

A launcher can force permission bypass even when given a restrictive flag. Add a pinned direct Claude adapter; do not enable a profile whose mode cannot be proved before work.

ADR 0005 (`docs/decisions/0005-structured-workers.md`), step 7 of 9. Implement after @structured-pi-release.

## Acceptance criteria

- [ ] A fake Claude tests a bypass wrapper, no early evidence, changed settings, correlated echo, denied tool followed by successful result, AskUserQuestion, background tasks after result, retries, rate warnings, interrupt and resume. No task bytes or project effects before authorization.
- [ ] Qualify the exact executable and permission proof on a disposable project; verify hooks, skill, real MCP invocation, subagent drain, denial and fresh-process resume. Record sanitized evidence or keep activation blocked.
- [ ] Extend telemetry eligibility and transcript fixtures deliberately; preserve Pi contracts. Update profile validation and release documentation. No SDK dependency or fallback without a new decision.

## Resolution

### 2026-12-20T10:03:01Z · @issuectl

Superseded by @conversation-claude (ADR 0007): the shared helper uses the Agent SDK and does not fall back to direct stream-json.
