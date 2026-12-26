---
created: 2026-12-26
updated: 2026-12-26
type: bug
status: open
priority: normal
---

# Bound the size of taskfleet.log.jsonl

## Problem

`<home>/logs/taskfleet.log.jsonl` is opened for append and never rotated or
capped. Every invocation writes at least one `command dispatched` line, so on a
host where a UI or script polls `run show`, `run list` or `version`, the file
grows with the polling rate rather than with the work done.

Observed on one shared agent host: 9.6 GB (9,576,056,038 bytes) after two
months, all in a single file. In a sample of its last 20,000 lines every parsed
line was `INFO`. On a host with per-user quotas this uses a visible share of
the person's quota, and no taskfleet command reclaims it.

## Wanted

- The log stays within a bounded total size without operator action.
- Long-lived supervisors hold the file open, so rotation has to work while
  other taskfleet processes, possibly of an older version, are appending.
- An existing oversized log comes under the bound after an upgrade.

Consider also whether read-only polling commands need an `INFO` line at all;
lowering them to `DEBUG` would remove most of the growth, but does not replace
the bound.

## Acceptance Criteria

- [ ] The log's total disk use has a documented upper bound
- [ ] Concurrent writers survive a rotation without failing a command
- [ ] A pre-existing oversized log is brought under the bound
