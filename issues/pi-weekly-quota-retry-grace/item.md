---
created: 2026-12-14
updated: 2026-12-14
type: bug
status: fixed
priority: normal
provenance: agent
source_ref: taskfleet:01m9skrnt5apqvr0xvaj41vsv1/pi-weekly-quota-retry-grace
originating_run: 01m9skrnt5apqvr0xvaj41vsv1
originating_run_kind: spinoff
lane: worker-health
closed: 2026-12-14
commits:
- hash: 4501fa0bfdf3103365bceccfda8a9f34e77a0b0d
  summary: short grace for explicit weekly subscription exhaustion
---

# Weekly Pi subscription exhaustion is hidden by the retry grace

## Description

When the first and only Pi assistant turn reports that a weekly subscription allowance is exhausted, a Taskfleet v0.28.0 parent can still see an ordinary `pending` worker and get no default `run wait` wake before cancelling at 270 seconds. The parent cannot tell from that silence whether to let Pi retry or redirect the work to another profile.

## Triage analysis

**Confirmed latency gap, normal severity.** The two fixed reports `worker-rate-limit-silent` and `pi-turn-error-not-surfaced` added eventual diagnosis. This is the narrower gap before that diagnosis for a known non-retryable quota signature, not a recurrence of the original absence of a diagnostic. No matching open issue was found.

In v0.28.0, `run/turn_error.rs` classifies the last assistant `stopReason: "error"` record as `rate_limit`, but gates all errors on strictly more than 300 seconds of transcript mtime age by default (`TASKFLEET_TURN_ERROR_GRACE_SECS`). The default `run wait` also requires the same quiet period since the later of the last transcript write and that invocation's start, so starting a fresh wait after a diagnosis is already visible still re-arms the full delay. Any subsequent transcript write resets the age, even bookkeeping that does not change the last conversational message. This explains the reported timing if the worker had eligible, readable evidence and the default grace; no live incident state was inspected.

**Controlled reproduction against the installed v0.28.0 binary, with the read paths checked at the release tag.** In an isolated state root, use the `tests/run_wait.rs` fixture pattern: create a pending single-worker spinoff without materializing it, seed the PID handshake and current-attempt Pi evidence, and use a `sleep` stand-in for liveness. Write only a session header, user prompt and one assistant message with `stopReason: "error"` and synthetic `errorMessage: "Claude quota exceeded — rate limit (seven_day) — resets 08:00 UTC: weekly limit reached"`. Unset the grace override. Backdate the transcript mtime for reads and fresh waits; for an already-running wait, advance only that process's realtime clock while leaving its monotonic timeout clock alone.

| Observation | Result |
| --- | --- |
| Transcript aged 270s | `show`: `pending`, `turn_error: false`; a 600ms default wait times out (exit 2) with the same fields. |
| Transcript aged 301s | `show` and `list`: `pending`, `turn_error: true`, `kind: rate_limit`, `grace_secs: 300`. A fresh 600ms default or `--terminal` wait times out (exit 2) but still includes the hint, with no settled `error` reason. |
| Wait begun before grace, advance its realtime clock by 270s and then 301s | No early return at the first step; after the second, `condition-met`, `pending`, `turn_error: true`, nonempty `error`, `landed: false`, `merged: false`. Exit 0 by default; exit 3 with `--fail-on-error`. |

A default wait's exit 0 means its wait condition was met, not that the worker finished successfully, exited, or merged. Inspect the row's status, settled reason and `landed` as appropriate. Neither timeout nor a missing hint proves that work is progressing. `--terminal` ignores this attention hint when deciding whether to settle. Existing tests already cover eventual rate-limit detail/reset text, generic error grace and wait re-entry, tool-error exclusion, and clearing on a later user message; the weekly fixture starts with earlier assistant/tool records and its wake assertion uses a zero-grace override, so it does not pin the default first-turn latency.

**Telemetry is not the gate.** The same 270s/301s `show` results held with no sample, a fresh `agent_active` sample, and a fresh `settled` sample. Worker telemetry is advisory, never consulted for this detection or wait settlement. A last-told activity label can be misleading until refreshed or marked stale (90s), and `settled` is not success or a provider verdict. Do not fix this by treating telemetry as authority. Evidence still has to be the readable current-attempt native Pi transcript; higher-priority conditions (such as an open input request or an orphaned supervisor) can preempt this hint. Terminal-pane warnings alone do not qualify.

**Distinguish quota exhaustion from throttling.** An exhausted weekly subscription allowance cannot be recovered by ordinary retry backoff on the same allowance. HTTP 429, `rate limit`, and reset text alone can describe retryable throttling. In a separate offline check, Pi v1.10.0's `isRetryableAssistantError` returned false for the synthetic full string (its non-retryable `quota exceeded` check precedes the generic throttle match), but true for both `HTTP 429: too many requests` and `Claude rate limit (seven_day) — resets 08:00 UTC` without the explicit exhaustion wording. That checks the classifier, not the live provider or every Pi version/adapter.

## Recommended change

Give only the observed explicit weekly subscription-exhaustion signature (provider-specific quota-exceeded wording with the weekly window and reset hint) a short positive default grace, e.g. 15 seconds. Use the same effective grace for detection, `turn_error_detail.grace_secs`, and wait re-arming; keep the explicit override and the 300s default for ambiguous/retryable errors. Keep the existing `rate_limit` wire kind, opaque reset text, eligibility, and non-terminal behavior. No supervisor change, automatic cancellation, or telemetry protocol change is needed. A positive grace preserves a delay on re-wait instead of allowing an already-visible hint to spin the parent.

Add a deterministic timestamp test for the short-grace and 270s boundaries, plus a CLI fixture whose first assistant record has the weekly exhaustion signature. Assert that default wait wakes early with a pending, unlanded row and `rate_limit` detail; `--terminal` still ignores it; a fresh wait cannot immediately re-wake; and a later successful retry or user turn clears it. Add near-misses (generic 429 with reset text, and weekly/reset wording without explicit exhaustion) that remain quiet at 270s and surface under the ordinary grace if the error persists. No wall-clock five-minute sleep is needed.

This is an advisory fast path for a known transcript shape, not proof that Pi has finished retrying. Wording and retry policies can change, or a later write can delay/clear it. An immediate, retry-aware guarantee across providers needs explicit current-attempt evidence that Pi settled on that error with no retry pending, tied to the error/turn; neither the JSONL error alone nor the existing telemetry state provides that guarantee. Keep that broader contract out of this fix.

## Resolution

### 2026-12-14T09:44:39Z · @issuectl

All 12 targeted release-mode tests passed using synthetic transcripts. The first-turn fixture woke a default wait at 15s without landing, re-wait did not wake immediately, terminal-only wait ignored the hint, and a later user turn cleared it. Two throttling near-misses stayed quiet at 270s and became visible after 300s.
