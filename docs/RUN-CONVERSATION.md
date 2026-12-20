# Private conversation reads and Pi controls (version 1)

`run conversation <run-id> --json` returns an owner-checked, bounded window from
native Pi history. `--follow --output jsonl` sends a `snapshot` record and
then `replace` records. Both carry a complete window, not raw RPC frames; no
history or dialog detail appears in `event tail`. The generic file sink is
refused for these private reads. Keep stdout out of logs. Open Habitat checks
the authenticated person's conversation ownership or worker-parent visibility
on **every** open and reconnect before starting the CLI. The CLI trusts the
same Unix user; knowing a run ID is not a product visibility check.

Use the record's `schema_version`, `role`, `history`, `session_id`, `entries`,
`cursor` and optional `live` fields. Replace the whole window on reconnect or
when `previous_cursor` doesn't match your last cursor. `seq` is the metadata
watermark, `native_bytes` is the last complete newline cut, and `live_seq` is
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
No automatic origin, live steering, follow-up, attachments, model switching,
or other conversation harness is enabled by this profile.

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
Already claimed native I/O isn't rolled back. End is `run cancel --target`;
it is not a worker report or a Git operation. On `conversation_target_stale`,
refresh the view; never reuse an old Stop decision against a different turn.
Policy withdrawal blocks new
prompts, resume and grants while leaving Stop, End, and typed confirmation
refusal available. `run resume-conversation --target` reopens a parked run on
the exact native history after containment, without sending any prompt.
