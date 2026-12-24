# Result: steer a working Claude worker

Taskfleet now delivers `run message` to a live Taskfleet-launched Claude worker
through the cross-session inbox socket Claude Code exports to hooks. The
launcher's invocation-local `--settings` sets `crossSessionInbound: "accept"`
and denies `SendMessage` and `ListAgents`; the generated run context and bundled
skills name the `[taskfleet-parent-message <uuid>]` header that identifies a
parent message. Details and the frame are in
[CLAUDE-PROMPT-SIGNALS](../../docs/CLAUDE-PROMPT-SIGNALS.md).

A hook records the exact `CLAUDE_CODE_MESSAGING_SOCKET` path into the node's
optional `claude_inbox` field (additive within state schema 5). `run message`
writes one user frame there and reports only socket acceptance
(`delivery: accepted`, `read_or_acted: unconfirmed`). A matching, keyed-tag
`UserPromptSubmit` hook records `worker.message.receipt` with
`received_by_model: true` and does not clear a pending permission
`awaiting_input`; a forged or unrecorded marker remains an ordinary prompt.
`--idempotency-key` consumes the key before delivery, so repeating the same
Claude message, including after an unknown or failed result, never sends a
second copy. A worker with no recorded usable inbox, an old launcher, or bare
mode is refused with `message_undeliverable` and a reason.

## Proof

One real Taskfleet Claude worker (`--model haiku`) ran in an isolated
`TASKFLEET_HOME`, scratch repository, private tmux service and scratch Claude
config below `/var/tmp/agent-scratch`. Its initial tool call ran a 55-second
program; a steering message sent during that call was delivered only after the
tool finished and recorded its receipt. An idle steering message sent through
`--body-file` with a trailing newline started a new turn and recorded its
receipt. Repeating the same request with the same `--idempotency-key` returned
the same message id without another attempted or result event, and the worker's
action log contained one line after six seconds. With another live Claude
session present, a steering request to message it was refused (the denied
`SendMessage` tool was unavailable and the target received nothing). Teardown
removed the run, worktree, tmux service, target session and processes; the
host Taskfleet home and other runs were untouched.

Focused tests cover the frame and receipt, forged and altered markers, pending
permission preservation, keyed replay and conflict, unknown-result and receipt
replay, resident round-boundary replay, missing inbox refusal, old-launcher
hook arguments, updated boundaries and snapshots, and the real materializer
settings.

An independent Claude review of the diff found one must-fix and five should-fix
issues. All were fixed: keyed live messages are not resumed as a new round
across the round boundary (with the between-rounds check repeated under the run
lock and in `resume`); hooks only record an inbox when the new launcher passes
`--inbox-accept`; the launcher unsets inherited messaging variables; receipt
tags normalize trailing whitespace; keyed replay reads the receipt and rejects
a changed attempt; and the worker context confines the header rule to session
input. A Claude verifier then found two remaining replay details, also fixed:
replays report the intent's recorded delivery and receipt state
(`received_by_model`) when an attempt changed, and a between-rounds repeat whose
worker ended before the model receipt is refused as `message_not_received`
instead of claiming success. The repository gate command in `AGENTS.md` was
run before landing.

## Decisions for later review

- **The socket path is recorded from the hook environment, not derived from a
  pid or the default `/run/user/<uid>` directory.** Claude can fall back to
  `/tmp/cc-socks-<uid>`, and no auth line is sent or printed.
- **Receipts need the recorded keyed text tag.** A marker alone is only a
  candidate; the hook compares the full prompt against the `worker.message.attempted`
  body tag before recording a model receipt or treating the prompt as steering.
- **Duplicate protection is keyed, not content-based.** Reusing the same
  `--idempotency-key` with the same text replays or refuses an uncertain result;
  different text under the same key is `idempotency_key_conflict`. New keys are
  deliberately distinct messages.
- **Denying `SendMessage` also removes subagent and agent-team messaging.** The
  client uses one tool for both destinations and has no sender filter for
  `crossSessionInbound: "accept"`, so any same-user process can still steer a
  Taskfleet worker. Project/local Claude settings can also force `refuse` over
  the invocation-local accept value; Taskfleet does not edit them.
- **The live proof used an interactive Taskfleet Claude worker for the idle
  case.** An autonomous `--print` session exits when its turn ends, so its
  idle window does not persist; it uses the same launcher settings, hooks,
  inbox record and `run message` path.
