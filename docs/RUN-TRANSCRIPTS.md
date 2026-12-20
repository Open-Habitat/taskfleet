# Read-only worker transcript discovery

`taskfleet run show <run-id> --json` exposes `data.node_transcripts`.
`taskfleet run list --json` exposes the identical view at
`data.runs[].node_transcripts`, including terminal/history runs. It contains
all recorded nodes, sorted by full `node_id`, not just `n-0001`. A run with
no nodes has `[]`. List retains a run's canonical row and emits an envelope
warning if its node projections cannot be read; its transcript array is then
empty, **not proof of no workers**. Show fails on unreadable node projections.

This is an additive read projection of existing node evidence and structured
session bindings. The older single-worker `show` fields (`evidence`,
`caller_pi_session`, etc.) are unchanged.
There is no new registry, archive, event, or retention policy. See
[Terminal run history](TERMINAL-RUN-HISTORY.md) for retained reports and the
boundary between display expiration and durable history.

## Row contract

Each row has:

- `node_id`: durable node identity within the enclosing full `run_id`.
- `harness`: `pi` for recorded Pi worker evidence or a structured Pi RPC
  candidate, and `codex` for a structured Codex fixture; otherwise the recorded
  selected harness, falling back to the legacy manifest harness; `null` if
  unknown. No current config or executable discovery is consulted.
- `attempt`, `session_id`: exact evidence or structured attempt and native
  session ID, or `null` when not recorded. An attempt can be zero; a structured
  attempt can be recorded before its session is bound. No ID is guessed from a
  filename, branch, timestamp, caller session, or another node.
- `original_cwd`: native original header cwd recorded in evidence, or `null`.
  It survives teardown. `worktree_path` is the node's recorded checkout path,
  not a promise that the directory still exists.
- `support`: `supported` for Pi and structured Codex transcript discovery,
  `unsupported` for other known harnesses (including terminal Codex and
  Claude), `unknown` when the harness is unrecorded.
  Support does not imply that this particular node has a transcript.
- `capture_status`: existing evidence state `pending`, `failed`, or `complete`;
  `null` without worker evidence. A failed capture can still have a live file;
  a complete capture can have a missing archive (for example external deletion).
- `live`, `original`: objects with `anchor`, `path`, and `availability` below.

`live.anchor` is always `state-root`: resolve its relative path against the
selected Taskfleet home (`TASKFLEET_HOME`, normally `~/.taskfleet`).
`original.anchor` is always `run-root`: resolve against the record directory.
In a partitioned home, `data.run_root` on `run show` and `data.runs[].run_root`
on `run list` give that directory relative to the logical home. If `run_root`
is absent, use the standalone `<state-root>/runs/<full-run-id>/` layout.
Live locators already include any store prefix; don't prepend `run_root` to
them. Use these locators instead of raw projection paths, which can be
relative to a physical store. Never resolve either against cwd, the checkout,
or Pi's ordinary session store. Example paths:

```text
live:     formats/5/.stage/pi-sessions/<run-id>/pi-session-<uuid>.jsonl
original: evidence/n-0001/pi-session.original.jsonl
```

`availability` is:

| Value | Meaning | `path` |
| --- | --- | --- |
| `available` | Recorded target currently observes as a regular file | relative string |
| `missing` | Recorded target does not exist | `null` |
| `unavailable` | Target cannot be inspected, is not a file, or recorded path is not relative/contained lexically | `null` |
| `not-recorded` | No path recorded (legacy node, no session yet, or archive not yet committed) | `null` |
| `unsupported` | No transcript discovery for this known non-Pi harness | `null` |

For structured Pi the live locator is `<run_root>/pi-rpc-session.jsonl`
under `state-root` (or `runs/<run-id>/pi-rpc-session.jsonl` in a standalone
home). It appears only once the owner has recorded the native
session binding and the private file validates against it. The adapter's
resume handle is not used as a transcript locator. Archive evidence, if
present, must match the attempt and session. The original archive is
byte-identical to the captured live transcript. This
surface **never substitutes the resume copy**, whose header cwd is rewritten.
The complete state records durable capture, not successful availability now.

## Codex conversation v1

A structured Codex fixture publishes one normalized file per attempt in
`original`; it is readable during the attempt and retained after exit.
`original.format` is `codex-conversation-v1` and the row includes `generation`.
The locator is derived from the run, node and attempt, never from Codex's
rollout path or resume handle. Terminal Codex and other existing rows do not
acquire the new fields. This is a read contract, not production admission.

The file contains UTF-8 JSON Lines, bounded to 16 MiB including the footer:

- The first row is `kind: "header"`, `version: 1`, with `run_id`, `node_id`,
  `attempt`, `generation`, `session_id`, and `cwd`. Verify all these on the open
  descriptor against the discovery row and its enclosing run.
- An `entry` has `id` (native item ID), `parent_id` (native turn ID, for
  grouping; it need not be an entry), RFC 3339 `timestamp`, `role` (`user`,
  `assistant`, or `tool`), `text`, and `truncated`. Time comes from the item
  completion or the owner's observation clock when the native time is absent.
  Text is bounded to 16 KiB before JSON escaping. Tools have fixed summaries,
  not commands, raw arguments, paths or stdout. Reasoning, deltas and native
  dialog contents are not entries. Treat text as untrusted display data.
- An `end` footer closes the source, not the run. `truncated` marks the size
  or entry-count bound; `gap` means observation stopped without a complete
  drain. On reconnect discard any incomplete final line. No footer means
  the source is still being written or was lost before it could close;
  never assert that this prefix is complete.

See the [discovery row](../contracts/codex-conversation-v1/available.json) and
[conversation](../contracts/codex-conversation-v1/conversation.jsonl) consumer
fixtures. Dedupe committed entries across rereads and resumed attempts by
`(session_id, id)`. As with Pi, discovery shows the current attempt, not an
index of every prior attempt file. A historical file is evidence, not a way
for a new epoch to append to it.

## Identity, transitions, and trust

Use `(run_id, node_id, attempt, session_id)` to identify a worker transcript.
Node/session identity is stable from live capture to archive and after worktree
removal. Retries can replace the current node evidence with a new attempt and
session ID; this view is the current recorded attempt, not an attempt-history
index. It does not invent bindings for cold legacy runs without evidence.
Caller-owned Pi bindings remain on the separate caller surfaces, not here.

Manifest, nodes and evidence are read under the same per-run shared lock.
Archive capture writes files before committing its evidence event; the archive
path is not advertised until recorded. The live file is removed *after* that
commit, so both paths may briefly be available. File availability is a
point-in-time hint, not a lease: worker writes and live-source removal do not
hold the read lock, and either file can disappear before the consumer opens it.
Prefer an available original once recorded; on a vanished live read, refresh
the view and try the original. Never infer run completion from file availability.

These paths grant **no continuation, control, settlement, or writer authority**.
A read-only consumer must check run visibility before each open, anchor and
contain the open (including symlink handling), validate the native session
header/type and exact session ID, and check the live header cwd against the
recorded checkout. Check structured paths for same-user private directories
and a single-linked 0600 regular file. Across reconnect and live-to-original
changes, upsert entries by native session ID and native entry ID; do not
append the archive as a second conversation. A bounded reader must mark
partial history explicitly rather than claiming the available prefix is
complete. For the archive,
validate against `original_cwd`, even if the checkout no longer exists. The
same-user state and filesystem can be modified externally; an advertised path
alone is not an authenticated session. No browser/controller operations are
added by this contract.
