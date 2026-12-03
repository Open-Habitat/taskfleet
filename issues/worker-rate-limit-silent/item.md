---
created: 2026-12-01
updated: 2026-12-03
type: bug
reporter: jari
status: open
priority: normal
lane: worker-health
lane_seq: 2
---

# A worker blocked on a provider rate limit looks like a healthy pending run

## Description

When the model provider's subscription rate limit is reached mid-turn, a Pi
worker prints a warning such as "Claude subscription rate limit reached
(seven_day) — resets at <time>" and stays in its "Working" state. The run stays
`pending` with no attention, stall or no-progress signal: `run wait`
check-ins kept returning `check-in` with `progress_evidence: null` (no
telemetry) for about 34 hours, until the limit reset and the parent noticed by
hand. Two workers on one host were stuck this way at the same time.

Recovery worked: `run cancel` kept the committed branch, and for another
worker a `run message` saying the limit had reset made it continue and land.

Expected: the parent can tell from `run wait` that a worker is blocked on a
provider rate limit, ideally with the reset time, instead of seeing an
indefinitely healthy-looking pending run; and the skills say how to resume
such a worker (`run message` for Pi workers).

Observed with Taskfleet 0.23.1 on Linux.
