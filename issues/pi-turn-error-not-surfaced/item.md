---
created: 2026-12-02
updated: 2026-12-03
type: bug
reporter: jari
status: fixed
priority: normal
provenance: chat
lane: worker-health
lane_seq: 1
closed: 2026-12-03
closed_by: taskfleet-run-01m8ybt6xnqz12j7gmwgxpzf5z
commits:
- hash: 65139b26
  summary: surface Pi workers stopped on an errored turn or rate limit
---

# A Pi worker whose turn ended in a model error stays pending and 'progressing'

## Description

A Pi worker whose model turn ends with an error is reported as healthy and working indefinitely.

Observed: a Pi worker (OpenAI Codex model) received a provider refusal: the assistant message ended with `stopReason: "error"` and `errorMessage: "Codex error: This content was flagged for possible cybersecurity risk ..."`. Pi printed the error and sat at its prompt, waiting for input. For the next 90 minutes `taskfleet run show` reported `status: pending`, `no_progress: false`, `stalled: false`, telemetry `current: 1`, and `run wait --check-in` kept returning check-ins. Nothing raised attention; the conductor found it only by reading `agent.log` after cancelling. The session's last record (`evidence/n-0001/pi-session.original.jsonl`) carried the error.

Expected: a turn that ends in a provider or model error with no further turn is surfaced (an attention reason such as `turn_error` with the error text, and `run wait` settling on it like `no_progress`), so the parent can retry on another profile at once instead of after a long timeout.

## Acceptance Criteria

- [x] When the worker's last assistant turn ends with `stopReason: error` and no new turn starts within a short grace period, the run raises attention with the error message, and `run wait` returns.
- [x] Ordinary tool errors inside a continuing turn do not trigger it.

## Resolution

### 2026-12-03T16:44:35Z · @taskfleet-run-01m8ybt6xnqz12j7gmwgxpzf5z

Fixed. When the current attempt's Pi transcript ends in an assistant message with stopReason "error" (the last user/assistant message; tool results and context_edit entries are skipped) and has not been written for 5 minutes (TASKFLEET_TURN_ERROR_GRACE_SECS), run show, run list and run wait report the computed hint turn_error: true with turn_error_detail (kind, error_message, errored_at, resume_hint naming run message / run cancel). A default run wait wakes on it once per wait like no_progress, with the reason in error; it grades as an error under --fail-on-error, --terminal ignores it, and it outranks no_progress. A later user message (a run message) clears it. A toolResult with isError inside a continuing turn and stopReason "aborted" do not trigger it. Fixtures are scrubbed copies of the real session records from the observed run (crates/taskfleet/src/run/turn_error.rs tests, tests/run_wait.rs). Decisions for later review: (1) grace 5 min, chosen to clear Pi's own retries (overload and WebSocket errors were retried within seconds in recorded sessions); (2) a re-wait is woken again only after another full grace, so a parent that keeps waiting is woken every 5 minutes while the worker stays stopped; (3) only the transcript's last 1 MiB is read, and a tail without a complete conversational message gives no signal; (4) Claude workers, caller-owned and interactive runs have no signal, as with no_progress.
