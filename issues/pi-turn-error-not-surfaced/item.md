---
created: 2026-12-02
updated: 2026-12-03
type: bug
reporter: jari
status: open
priority: normal
provenance: chat
lane: worker-health
lane_seq: 1
---

# A Pi worker whose turn ended in a model error stays pending and 'progressing'

## Description

A Pi worker whose model turn ends with an error is reported as healthy and working indefinitely.

Observed: a Pi worker (OpenAI Codex model) received a provider refusal: the assistant message ended with `stopReason: "error"` and `errorMessage: "Codex error: This content was flagged for possible cybersecurity risk ..."`. Pi printed the error and sat at its prompt, waiting for input. For the next 90 minutes `taskfleet run show` reported `status: pending`, `no_progress: false`, `stalled: false`, telemetry `current: 1`, and `run wait --check-in` kept returning check-ins. Nothing raised attention; the conductor found it only by reading `agent.log` after cancelling. The session's last record (`evidence/n-0001/pi-session.original.jsonl`) carried the error.

Expected: a turn that ends in a provider or model error with no further turn is surfaced (an attention reason such as `turn_error` with the error text, and `run wait` settling on it like `no_progress`), so the parent can retry on another profile at once instead of after a long timeout.

## Acceptance Criteria

- [ ] When the worker's last assistant turn ends with `stopReason: error` and no new turn starts within a short grace period, the run raises attention with the error message, and `run wait` returns.
- [ ] Ordinary tool errors inside a continuing turn do not trigger it.
