---
created: 2026-12-01
updated: 2026-12-03
type: bug
reporter: jari
status: fixed
priority: normal
lane: worker-health
lane_seq: 2
closed: 2026-12-03
closed_by: taskfleet-run-01m8ybt6xnqz12j7gmwgxpzf5z
commits:
- hash: 65139b26
  summary: surface Pi workers stopped on an errored turn or rate limit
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

## Resolution

### 2026-12-03T16:44:45Z · @taskfleet-run-01m8ybt6xnqz12j7gmwgxpzf5z

Fixed, reusing the turn_error signal from pi-turn-error-not-surfaced. Evidence: in every recorded rate-limited Pi session the limit leaves an assistant message with stopReason "error" and an errorMessage such as 'Claude quota exceeded — rate limit (seven_day) — resets 7:00:00 AM: You've hit your weekly limit · resets Dec 1, 7am (Europe/Helsinki)', followed by nothing until the parent's run message about 34 hours later. The terminal warning ('... rate limit reached ... — resets at <time>') reaches only agent.log/the pane log, a terminal byte stream with escape sequences, so it is not read. The error text is classified: 'rate limit', 'quota', 'usage limit' or 'too many requests' gives turn_error_detail.kind = rate_limit with its own reason in run wait's error, and the text after the message's last 'resets' is kept verbatim as resets_hint (e.g. 'Dec 1, 7am (Europe/Helsinki)'). The resume hint and the taskfleet-run-overview, worktree-spinoff and fan-out skills say to resume with run message after the limit resets, or cancel and respawn on a profile with quota. run list marks such a run '(rate-limited)'. Decisions for later review: (1) resets_hint is display text and not parsed into a timestamp, because the provider text has no reliable date, year or time-zone format; (2) the classification is a keyword match on provider prose, and an unrecognised wording falls back to kind model_error, which still surfaces the worker; (3) Claude Code workers are not covered, because Taskfleet does not record their transcript path.
