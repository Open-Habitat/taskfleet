---
created: 2026-12-17
updated: 2026-12-17
type: task
status: untriaged
priority: normal
provenance: chat
source_ref: taskfleet:01ma1x31zk1hc3vg5d1z7ntv66/decision:structured-pi-release
originating_run: 01ma1x31zk1hc3vg5d1z7ntv66
originating_run_kind: technical-decision
preparation: ready
---

# Enable opt-in terminal-free Pi runs and resident rounds

## Description

Make the complete Pi path usable independently of other adapters. Connect recorded profile selection, lifecycle, merge and recovery to the tested internals.

ADR 0005 (`docs/decisions/0005-structured-workers.md`), step 6 of 9. Implement after @structured-controls.

## Acceptance criteria

- [ ] Strict Linux opt-in validates all candidates, trust, placement and pins. Test direct preparation failure, retry before submission only, explicit merge recovery, report-only preservation, round-report then exit, land, interrupt, expiry and next message on the same session after rebase.
- [ ] Deterministic suite covers old terminal runs, mixed profiles, interactive tmux, missing manager, old schema upgrade refusal and reverting new creates to terminal. Update doctor, operator guides, skills, snapshots and changelog.
- [ ] Supply a bounded opt-in real Pi smoke and record sanitized results before enabling: no tmux, creator/browser disconnect, supervisor reattach, dialog, second resident round, merge and dirty cancellation. Meet ADR release checks without Claude or Codex.
