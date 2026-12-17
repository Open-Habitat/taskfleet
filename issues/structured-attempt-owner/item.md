---
created: 2026-12-17
updated: 2026-12-17
type: task
status: untriaged
priority: normal
provenance: chat
source_ref: taskfleet:01ma1x31zk1hc3vg5d1z7ntv66/decision:structured-attempt-owner
originating_run: 01ma1x31zk1hc3vg5d1z7ntv66
originating_run_kind: technical-decision
preparation: ready
---

# Keep worker pipes alive across run supervisor restarts

## Description

A pipe dies with its owner; reattaching a run must not spawn a second worker. Build the Linux attempt service behind an internal test entry point, reusing direct worktree preparation.

ADR 0005 (`docs/decisions/0005-structured-workers.md`), step 2 of 9. Implement after @structured-attempt-state.

## Acceptance criteria

- [ ] A fake manager and child exercise held exec, registration, private reconnect, ready and release barriers. Kill the creator after every durable step and before/after each external effect: recover one owner or preserve an unambiguous recovery record.
- [ ] Restart the run supervisor mid-tool and replay missing sequences without resending input. Kill the owner mid-frame: contain descendants, record transport loss, never adopt pipes or infer success.
- [ ] Cancel races with release, tool execution and exit leave no verified owned processes. Simulate recycled identifiers, foreign units and dirty trees: preserve on doubt. No tmux, Workmux, login shell or prompt in service metadata.
