---
created: 2026-12-02
updated: 2026-12-02
type: feature
reporter: jari
status: done
priority: normal
preparation: ready
provenance: chat
lane: cancel-reason
lane_seq: 1
closed: 2026-12-02
---

# run cancel takes no --reason, unlike run discard

## Description

Cancelling a hung worker with `taskfleet run cancel <id> --reason "worker hung 90 min in a 10 s bash call"` fails with `unknown_subcommand_or_flag` ("unexpected argument '--reason'"). `run discard` takes `--reason` and records it as the operator's authorization, but `run cancel` records nothing about why a run was ended, so a later reader of `run show` cannot tell a deliberate cancel for a hang from any other.

## Acceptance Criteria

- [ ] `taskfleet run cancel <id> --reason <text>` records the reason on the run (and its cancelled nodes) and `run show` / `run list --json` expose it; without `--reason` behaviour is unchanged.
- [ ] The bundled skills that show `run cancel` mention the option.

## Resolution

### 2026-12-02T19:35:09Z · @issuectl

run cancel takes --reason: recorded as reason on each cancelled node's report and as cancel_reason on the run, shown in run show (data.cancel_reason, text line) and run list --json rows; blank refused with invalid_reason; unchanged without the flag. --note keeps working and maps to the same record. With --node the reason is on that node's report only. run-overview, fan-out and worktree-spinoff skills mention it.
