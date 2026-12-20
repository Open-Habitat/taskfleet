# Pi conversation qualification

Opt-in native Pi conversations now borrow the current workspace without
creating or owning a checkout. `run create` has no initial prompt. The Pi
attempt owner retains the session claim and the private outbox across client
and supervisor disconnects; an idle, settled run can park and reopen on the
same native session. Stop and End are separate from task completion and Git.

## Evidence

- `scripts/conversation-pi-smoke.py --opt-in <built-taskfleet> <pinned-pi>`
  used standalone Pi 1.10.0, real Linux user units, a disposable workspace
  and a bounded loopback model. Two CLI clients raced send, typed reply and
  Stop. Same-key message retry returned the original receipt. The first turn
  completed two model exchanges and parked; reattach kept the original
  invocation during a dialog, and parked resume used a fresh invocation with
  the same native history. Removing policy blocked new prompts and consent
  but did not block Stop or End. End verified containment and left the
  workspace edit, refs and worktree registrations intact, with no report or
  merge event. A symlink in place of the history file returned no content.
- Durable fixtures cover lost acknowledgement and stale revision fences.
  The private timeline fixtures in
  `crates/taskfleet/tests/fixtures/conversation-v1.json` cover reconnect,
  native gaps, final entry replacement, legacy routing and visibility refusal.
  The protocol and product obligations are in `docs/RUN-CONVERSATION.md`.
- The focused release-mode suite passed 54 tests. The existing structured Pi
  worker smoke also passed resident reattach, dialog, land, resume, cancel,
  interrupt, expiry and report-only preservation with the same pinned runtime.
- Independent defensive review checked the exact workspace and session writer,
  the lack of report and Git authority, and reply claim ordering. It confirmed
  that a withdrawn unsent grant must release only the pending reply link and
  that Stop/End must not depend on session-store evidence that is unnecessary
  for containment. Both are fixed; stale targets still require a fresh read.
  Review assessment receipt: `2026-12-20-llm-review-conversation-pi`.

## Limits

The smoke disconnects a CLI follow reader, not a Habitat browser. It validates
real Pi and systemd process boundaries without credentials or provider spend;
it does not qualify any external provider account or exercise Habitat
Settings. The product still owns sign-in and the visibility check on each
open and reconnect. The native availability probe does not establish provider
permission. Deployment must explicitly approve the exact manual route.

Extension dialogs do not provide a universal tool permission gate. No
steering, follow-up, attachments, model switching, external history import,
or other conversation harness is enabled. A lost delivery or unverified
invocation is not retried as a fresh conversation. The history window is
bounded; a gap or unsafe native source stays visible rather than being silently
replaced. Existing workers, readers and defaults remain in place.
