---
created: 2026-12-24
updated: 2026-12-25
type: feature
status: done
priority: normal
related: ['@context-size-notices']
preparation: ready
lane: worker-handoff
lane_seq: 10
closed: 2026-12-25
---

# Steer a working Claude worker with run message

## Description

A parent agent cannot steer a Claude worker: `run message` refuses it with `message_unsupported`. Decided in `context-size-notices`: Claude workers that Taskfleet starts accept steering messages while they work, so that a parent can, among other things, give a large worker its last task.

## Acceptance Criteria

- [x] `run message` reaches a working Claude worker between tool calls and an idle one at once. A tool call under way finishes first.
- [x] The run records a receipt when the text was handed to the model. Accepted by the socket is not reported as received by the model.
- [x] Repeating the same request, also after an uncertain result, does not deliver twice.
- [x] Taskfleet's workers cannot send messages to other sessions, and still can use their own subagents if the client allows telling the two apart; otherwise the loss is documented.
- [x] A worker with no usable inbox is refused with a reason, as today.
- [x] The generated run context and the bundled skills no longer say that live messages are for Pi only, and tell the worker how to recognise its parent's message.

## Resolution

### 2026-12-24T22:46:58Z · @issuectl

Proven with a real worker; see result.md.
