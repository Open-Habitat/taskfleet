# Private conversation reads and controls (version 1)

`run conversation <run-id> --json` returns an owner-checked, bounded window from
native Pi history or the bound Codex adapter's normalized fallback.
`--follow --output jsonl` sends a `snapshot` record and
then `replace` records. Both carry a complete window, not raw RPC frames; no
history or dialog detail appears in `event tail`. The generic file sink is
refused for these private reads. Keep stdout out of logs. Open Habitat checks
the authenticated person's conversation ownership or worker-parent visibility
on **every** open and reconnect before starting the CLI. The CLI trusts the
same Unix user; knowing a run ID is not a product visibility check.

Use the record's `schema_version`, `role`, `history`, `session_id`, `entries`,
`cursor` and optional `live` fields. Replace the whole window on reconnect or
when `previous_cursor` doesn't match your last cursor. `seq` is the metadata
watermark, `native_bytes` is the complete newline cut (summed across the
retained Codex epochs), and `live_seq` is
an optional coalesced display counter; they are not interchangeable. The native
session and entry ID identify final rows across attempts. Live text and tools
are provisional, keyed by attempt, generation and their local sequence or tool
ID; discard them when they disappear and prefer final rows. Parent IDs may
point outside the bounded window or refer to undisplayed entries. `gap` means
some records were unusable; `truncated` means the window omitted older or
oversize content. Neither implies the missing portion can be replayed via
Taskfleet. `missing`, `unsafe` and `unavailable` do not authorize a new session.
`legacy` means use the existing `node_transcripts` discovery and the verified
legacy reader; don't fall back on a visibility or safety refusal.

Conversations are opt-in on Linux and require the isolated format-5 writer,
user manager, pinned Pi executable and explicit user-owned policy. Example:

```toml
[profiles.chat]
description = "Manual Pi conversation"
capability = "fast"
residency = "local"
transport = "structured"

[[profiles.chat.agents]]
harness = "pi"
command = ["/opt/pi/pi", "--agent-dir", "/home/alice/.pi/agent", "--model", "provider/model"]

[conversation.chat]
manual_model = "provider/model"
idle_seconds = 300
```

Authorize only a deployment-reviewed native route. Availability of a model
isn't provider approval. `run capabilities --profile chat --json` previews
qualified roles; `run show` returns a `capabilities` object with the effective
role, current target and state, and latest settled instruction outcome. Pi
reports native model availability as sign-in `present`, `required` or
`unknown`. Product Settings owns native sign-in; Taskfleet never runs a login
flow or forwards a token or code. A pinned extension may present typed
questions or confirmations; this is **not** a universal tool permission gate.
No automatic origin, live steering, follow-up, attachments or model switching
is enabled by this profile.

### Codex qualification (input disabled)

Codex uses the same commands and the existing stdio app-server adapter. It
is not admitted for conversation or worker input in this build. A local
structured profile with one Codex candidate (only the absolute pinned
executable in `command`) and `[conversation.<profile>]` specifying
`codex_home` (the existing private absolute native profile directory) and
`manual_model` can preview `native_sign_in` independently of input admission.
Unrecognized status or executable is `unknown`. A `required` status directs
the person to Habitat Settings; Taskfleet does not run login or return login
data. This profile never permits worker creation or automated sends.

The Codex path verifies the bound thread, model, workspace, read-only sandbox
and user-reviewed approval policy before enabling input. An early dialog
can be displayed, but cannot be sent a reply until the correlated start
response confirms its turn. A command may be
eligible for allow-once only when the server offers it and identifies the
local command and working directory; the private dialog warns that it may
run outside the sandbox. File requests are decline-only because the server
request does not identify an immutable patch. Questions take an object of
question IDs to answer strings. The bounded Codex display fallback reads
normalized entries from validated epochs of the same thread, without loading
or copying the rollout or replaying prompts on resume. It is not a native
history locator, and does not authorize control.

### Sending and stopping

From the existing workspace, `run create --kind conversation --interactive
--profile chat --title <title> --idempotency-key <key>` starts no user turn and
creates no worker branch. Pass the full run ID and the whole object from
`capabilities.target` as JSON to `--target`. `run message` also requires
`--origin person`, a private 0600 `--body-file` in a 0700 directory, and a stable
`--idempotency-key`. A stale tab can't post a new prompt; the same key, target,
and bytes return the original receipt even after the turn moves on. Use `run
receipt` to reconcile an ambiguous response; a native acknowledgement is not
a settled instruction. A lost acknowledgement blocks new work.

Read an open decision with `run dialog`, then `run reply` with its exact
`target`, a stable key, `--origin person`, and one typed JSON answer on stdin
(or a private `--body-file`). A winning reply closes that decision; it does
not grant future consent. Stop is `run interrupt --target` against a busy turn;
it fences subsequent grant claims before asking the current child to abort.
A reply claimed before Stop won the run lock may still reach the child;
Stop does not roll back that I/O. End is `run cancel --target`;
it is not a worker report or a Git operation. On `conversation_target_stale`,
refresh the view; never reuse an old Stop decision against a different turn.
Policy withdrawal blocks new
prompts, resume and grants while leaving Stop, End, and typed confirmation
refusal available. `run resume-conversation --target` reopens a parked run on
the exact native history after containment, without sending any prompt.
