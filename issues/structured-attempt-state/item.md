---
created: 2026-12-17
updated: 2026-12-17
type: task
status: untriaged
priority: normal
provenance: chat
source_ref: taskfleet:01ma1x31zk1hc3vg5d1z7ntv66/decision:structured-attempt-state
originating_run: 01ma1x31zk1hc3vg5d1z7ntv66
originating_run_kind: technical-decision
preparation: ready
---

# Fence structured worker attempts in durable run state

## Description

A restarted supervisor needs to distinguish an existing autonomous writer from a launch it can still start. Add the dormant structured transport discriminator and replayable launch transitions before starting processes.

ADR 0005 (`docs/decisions/0005-structured-workers.md`), step 1 of 9. Implement after @direct-worker-launch.

## Acceptance criteria

- [ ] Bump the safety schema. Persist the resolved candidate, full identity, generation, unit invocation, owner/child births and session binding through LockedRun; replay after each interrupted projection write produces the same state.
- [ ] Reject stale generations, conflicting claims and exhausted counters, including stale reports and merge entry points before any git mutation. Exercise shared reads, admission and abandoned staging with old and new fixtures.
- [ ] Absent transport retains legacy semantics, unknown transport fails closed. No new user-selectable launcher yet.
