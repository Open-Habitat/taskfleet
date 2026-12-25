# Claude prompt visibility

New Taskfleet Claude workers receive invocation-local `--settings` command hooks
and a fresh `--session-id`. Taskfleet writes no Claude user/project configuration.
Those settings/session flags (including resume/continue) are reserved in candidate
argv: conflicts fail explicitly instead of overriding a user's policy. Other
profile argv, including permission policy, remain user-owned.

## Signals and recovery

Claude `Notification` hooks with `notification_type: permission_prompt` open the
existing durable `node.awaiting_input` request. Bare `idle_prompt` notifications
are ignored, including from older launchers: Claude can be waiting on background
shells or their completion notices without needing a human decision. Idle alone
cannot settle ordinary waits or page a conductor, and is not proof of health.
Workers can still explicitly request a human decision with `node.awaiting_input`.
The hook is a subprocess of the harness: the agent need not be able to issue a tool call
while its modal is open. It emits no permission decision, never answers the
prompt and never changes status or authorizes teardown. No CPU, worktree mtime,
pane text, or git-idleness inference is performed.

`awaiting_input_detail.discussion_items[]` identifies the source as
`claude-notification-v1`, the notification type, session UUID and attempt. Raw
shell commands, messages and pane text are not copied into notification reports.
Duplicate notifications do not reset the grace clock or multiply questions.
The existing 180-second propagation grace applies from receipt: after it,
ordinary `run wait` settles and an enabled supervisor `--notify` hook pages once
per generation. `--terminal` still waits strictly for terminal status.

`PreToolUse`, `PostToolUse`, `PostToolUseFailure`, `UserPromptSubmit` and `Stop`
clear a solely hook-owned legacy idle request, using its exact event sequence
under the run lock. Permission requests clear only on `UserPromptSubmit` or `Stop`:
a different parallel tool finishing cannot prove its sibling's modal closed.
After approval, attention may remain until that turn ends. A manual or mixed
request is never automatically cleared. Stale attempts,
foreign sessions, subagent hooks, terminal runs and exited workers are ignored.
Progress does not itself prove completion. If resolution evidence is missed,
attention can remain stale; inspect the worker and explicitly resolve the recorded
generation rather than answering a dangerous prompt blindly. To keep observing a
known open generation without repeatedly returning attention, use
`run wait --terminal --check-in 30m`; this does not answer or resolve it.

The bounded hook reader accepts up to 16 MiB (progress events contain tool
inputs/results); oversize input is ignored without a blocking decision. Input
contents are never used as executable commands or copied into attention details.
A hook payload's `transcript_path` is recorded (attempt, assigned session,
absolute `.jsonl` path) as the optional `claude_transcript` node field, so the
supervisor's existing context-size observation can read a bounded tail of
Claude's own session record without guessing its storage layout. See
[Context-size notices](CONTEXT-SIZE-NOTICES.md).

## Coverage and unknowns

The supported route is Claude's command-hook protocol, not rendered modal text.
Permission notification may be delayed by Claude before Taskfleet's own grace.
An interactive safety check routed through the ordinary permission ask UI uses
that notification path even when ordinary worker telemetry is absent. Idle input
after denial uses `idle_prompt`, which is not an authoritative attention signal.
In print mode Claude may instead deny/exit;
the existing told worker-exit rules still apply.

Existing running launchers are not changed. Wrappers/managed settings that disable
hooks, authentication or trust prompts before session initialization, unsupported
harnesses and new modal classes without these native notifications may supply no
signal. Existing `elicitation_dialog`, `elicitation_url_dialog` and remote-worker
notification classes are outside this permission matcher. In particular,
`CLAUDE_CODE_DISABLE_PERMISSION_PROMPT_NOTIFY_HOOKS` suppresses the SDK permission
timer in the inspected version, not its separate interactive dialog cue.
Taskfleet does not override that user-owned switch.
Once-only notifications that arrive before run publication or retry-attempt
promotion are ignored by the identity fence; delivery is not buffered. The native
interactive cue's six-second delay makes the normal launch race unlikely, but
an unusually slow publication can still lose an early signal. A short hook retry
would only shift this window, so the fence is retained rather than weakened.
No notification means **unknown**, not “healthy” or “not blocked”. Hooks
cannot fix those cases retroactively. Check-in is the bounded inspection path;
it is not a substitute claim that every possible modal is detected.

## Live steering through `run message`

Taskfleet's invocation-local Claude `--settings` also sets
`crossSessionInbound: "accept"` and denies the `SendMessage` and `ListAgents`
tools. A print-mode (`claude -p`) worker then accepts steering from its parent
through the per-session inbox socket, while a Taskfleet worker cannot message
other sessions. Claude uses the same `SendMessage` tool for its own subagents
and agent-team teammates, so denying it removes that messaging too; the worker
can still use its ordinary subagent tools. An older launcher, bare mode, or a
session whose inbox is unavailable has no recorded socket and `run message`
refuses it with `message_undeliverable` and a reason. Project or local Claude
settings can still force `refuse` over Taskfleet's `--settings` value; Taskfleet
does not edit them.

A hook that receives `CLAUDE_CODE_MESSAGING_SOCKET` records that exact path into
the node's optional `claude_inbox` field (`worker.claude_inbox`) with the attempt
and launcher-assigned session, only when the hook command carries the new
launcher's `--inbox-accept` flag. A pre-change launcher's hooks therefore do not
record an inbox after an upgrade, because that session's settings lack the
accept value. The path is used instead of assuming the
default `/run/user/<uid>/cc-socks` directory, because Claude Code can fall back
to `/tmp/cc-socks-<uid>`. The launcher also unsets inherited
`CLAUDE_CODE_MESSAGING_SOCKET` and `CLAUDE_CODE_MESSAGING_TOKEN` before exec so a
worker without its own inbox cannot report its creator's. Taskfleet sends one
JSON line to that unix socket:

```json
{"type":"user","message":{"role":"user","content":"..."},"from":"uds:taskfleet-parent","msg_id":"<uuid>"}
```

The delivered content starts with `[taskfleet-parent-message <uuid>]` and is
handed over between tool calls, or starts a new turn when the worker is idle.
Taskfleet sends no socket auth line and never prints auth data. Write success
only means the socket accepted the line: `run message` reports `delivery:
accepted` and `read_or_acted: unconfirmed`, never that the model received it.

The `UserPromptSubmit` hook carries the delivered prompt. When the prompt's
header id matches a recorded `worker.message.attempted` event for this node and
attempt and its full text matches the recorded keyed tag (comparing the text
with trailing whitespace trimmed, so a body-file newline is harmless), the hook
appends `worker.message.receipt` with `received_by_model: true` and leaves any
pending permission `awaiting_input` untouched. An unrecorded or mismatched
marker is not authorized steering and stays an ordinary prompt turn boundary
(which clears a solely hook-owned permission notice). Claude's own duplicate
suppression is not relied on: `run message --idempotency-key` consumes the key
before delivery, so repeating the same request, including after an unknown or
failed delivery result, never sends a second copy, and a receipt resolves the
same key as delivered. A key that belongs to an earlier attempt is refused as
`message_attempt_changed`, not delivered to the new attempt, and a Claude
resident with an accepted keyed live message stays on that receipt across a
round boundary instead of resuming another round. A different key is a new
message.

## Parent check-ins

```sh
taskfleet run wait "$run_id" --check-in 30m --output json
```

This is a one-shot interval return while the requested condition remains unmet:
`data.outcome: check-in`, exit **4**, never completion success or timeout. Inspect
and reinvoke to continue waiting. `--any`/`--all`, progress, terminal-only and
fail-on-error retain their meanings. A met condition wins over deadlines; timeout
wins an equal/earlier deadline. Existing exits are 0 condition met, 1 usage/unknown
run, 2 timeout, 3 settled failure under `--fail-on-error`.

With `--check-in`, each final `data.runs[]` includes `progress_evidence`: run age,
node projection timestamp/attempt, advisory telemetry availability and reported
input/unknown signal status. These are observations at summary time, not an atomic
snapshot with earlier settlement. Projection updates are not worktree changes.
File change, last commit and pane observations explicitly say unavailable rather
than traversing the worktree on every poll. This works in browser/headless parents
without tmux or a particular host background-process extension.

## Validation boundary

The disposable Claude-compatible harness fixture captures the real generated
settings, invokes the hook subprocess with native JSON and tests detection with
absent telemetry, ignored idle notifications after grace, wrong sessions, stale
attempts, duplicate notifications, legacy recovery, manual/mixed ownership and
terminal fencing with an empty PATH. Parser and wait tests
cover malformed/bounded input, interval timing and precedence. Existing awaiting-input
tests cover durable grace/notify deduplication.

Read-only source inspection of installed Claude **2.1.280** found its
SDK `permission_prompt` timer and the distinct interactive Bash dialog path:
bypass-immune dangerous-removal ask → `permission_bash` (`ZLe`) → shared
permission notification metadata → six-second inactivity cue → Notification
hook dispatch before OS delivery. `idle_prompt` comes from the interactive input
controller. This is source evidence plus fixture proof, **not a live authenticated
Claude safety-modal test**. Neither the original incident run nor household
sessions were used. Protocol reference: <https://code.claude.com/docs/en/hooks>.
