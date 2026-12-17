# ADR 0005 — One pipe owner per autonomous worker attempt

- **Status:** Proposed for implementation; no change to defaults
- **Date:** 2026-12-17
- **Builds on:** ADRs 0001, 0003 and 0004 and `direct-worker-launch`
- **Issues:** ordered below, starting with `structured-attempt-state`

## Maintainer decisions (17.12.2026)

- **Default.** No profile switches by default. The structured path is an
  explicit opt-in that a person turns on for their own workers; in Open
  Habitat it is an experimental-features switch, and from then on that
  person's new workers use the structured path. Graduation to a default is a
  later decision after that use.
- **Claude (proposed, awaiting the maintainer's confirmation).** Follow the approach most comparable products take: drive Claude
  through a pinned Agent SDK helper whose permission callback decides each
  tool request, rather than trusting a mode reported after start. Until that
  helper passes the gate, the Claude combination stays unavailable on the
  structured path.

## Context

Direct tmux launch removes a fragile shell handoff. It does not tell a parent
whether the agent accepted a message, is waiting for permission, or recovered
from an API error. A terminal also makes a poor conversation archive. But
replacing the terminal with a pipe in `run create` would make the creator's
exit fatal. Putting that pipe in `supervise` would make `run reattach` unable
to recover the worker it is supposed to observe.

Three cases determine the boundary. Pi can emit multiple `turn_end` events
while answering one instruction. Claude can return a successful `result` before
a background task finishes, even after a tool was denied. Codex can accept
`turn/start` and then fail the turn. **A protocol result is never a Taskfleet
report.** In particular, waiting longer after a result cannot prove completion.

## Decision

### Ownership and handoff

Keep the run supervisor as the sole owner of outcome policy, retries,
notification and teardown. Add an attempt supervisor as a mode of the same
Taskfleet executable, replacing the terminal `run-worker` wrapper on this path,
not wrapping it again. It contains one adapter, owns one direct child, keeps
both pipes open, drains stderr separately, reaps the child and records the same
attempt-scoped `worker.exited` fact. It never merges or removes a worktree.

```text
systemd --user
  run service      → taskfleet supervise      → rollup, recovery, cleanup
  attempt service  → taskfleet attempt owner  ⇄ harness stdio → tools
                              ↑
                  private local control socket
                              ↑
              Taskfleet commands / reattached supervisor
```

These are sibling transient units, not bound to each other's lifetime or to
the caller. Use the existing Linux user-manager requirements, stable state cwd,
exact Taskfleet executable and explicit environment. No restart of an attempt
by systemd. Use control-group kill semantics and bounded stop time. Only the
agent runs in the prepared worktree. No shell, PTY, task text in argv, unit
environment or journal output. A browser is never a transport peer. A user
manager shutdown or machine reboot is loss of the process, not reattachment.

1. Under shared worker admission, reserve the full run and idempotency key.
   Reuse phase one's source OID, branch, path and registration checks,
   comparison base, trusted setup and hook suppression. Journal preparation
   intent before side effects. An interrupted hook may have run: preserve its
   output for inspection rather than rerunning it. No worker in staging.
2. Publish the prepared run with a pending attempt, private initial request and
   recorded candidate. Start the run supervisor and confirm its normal claim.
   It alone requests the attempt unit, after committing launch intent. A dead
   creator before publication leaves recoverable staging; after publication
   lookup returns the same run and `run reattach` can drive it. Do not start a
   second create because the caller missed its response.
3. Key the unit by state-home digest, full run ID, node, absolute attempt
   (initially zero) and random launch generation. Persist the service invocation
   ID, boot ID, uid, owner and child PID/start identities. A service claims the
   recorded generation exclusively and holds a non-inherited node writer lock
   across its lifetime; also lock the canonical session across nodes. Child
   waits behind a pre-exec barrier until recorded; EOF before release aborts.
   After a crash between start request and registration, reconcile the exact
   invocation and claim, never launch a competing generation. Unprovable
   ownership blocks progress, even if a PID or unit name looks right.
4. Separate service readiness, protocol/policy readiness, durable authorization
   to send, native acceptance and first activity. Only release the initial
   request after checking publication, current claim, session, policy and no
   cancel under the run lock. Return the run ID and truthful phase on timeout.
   A replacement supervisor can finish a missing authorization, not resend it.
5. The owner continues draining and journaling without the supervisor. Reconnect
   via a short private runtime socket, check peer credentials and exchange
   generation, invocation and last committed sequence. Replay gaps from durable
   state, not by regenerating commands. A bounded handshake failure raises
   attention; it does not kill a working agent. Never hold the run lock across
   socket, manager or agent I/O. Parent commands can still answer a dialog.

Use admission → idempotency (if needed) → resident operation (if needed) → run
lock order. Take admission anew for launch, retry, reattach and resume; never
wait on an owner lock under the run lock. Include pending starts, live units,
uncertain ownership and unfinished teardown in the upgrade survey. A writer
lock released by a crash alone cannot prove the old child and tools are gone.

### Durable requests and observations

Use `events.jsonl` for authoritative metadata, not another database. Apply
through `LockedRun` and the existing projection watermark; read multi-file
snapshots under the shared lock. Index by run, node, attempt and generation.
A monotonically increasing owner sequence deduplicates replay; retain native
request, turn, tool and parent/subagent IDs where present. Reject old epochs
at ingestion, including callbacks, telemetry, exit, report and merge authority
before git effects. Bind worker-origin commands to their launch epoch; require
an explicit separate operator path for recovery. Never wrap an attempt counter.

The outbox covers the brief, next round, live input and dialog/control replies.
Use a stable caller key (derive one from the launch for initial input), a
Taskfleet request ID and a mapping to the native ID. Scope client retries to
the logical operation across reconnects and round changes; check existing keys
before routing to a new attempt. A keyed digest binds kind, destination and
content. Same key and input returns the existing receipt; changed input is a
conflict. Two deliberately distinct keys are two messages.

| Durable state | Meaning and recovery |
| --- | --- |
| Unsent | Atomically write and fsync private payload and directory, then commit intent. Only now acknowledge queueing. Orphan blobs have no send authority. Missing bytes block dispatch. |
| Sending | Sole owner commits a one-use claim **before** the first byte. Serialize this transition with cancellation. Never hand a claimed payload to another writer. |
| Accepted / rejected | Commit only a correlated positive receipt or definitive refusal. Acceptance is not evidence of reading, execution or success. Preserve request identity after deleting payload. |
| Uncertain | Partial write, EOF, lost acknowledgement, timeout or crash after claim (even before write). Fence dependents. Resolve only by matching authoritative evidence or explicit operator disposition; never retry automatically. |
| Withdrawn | Cancel unsent input explicitly. Record removal from a native queue only when confirmed; retain any earlier acceptance fact. |

A successful pipe write is not a receipt. A protocol without acknowledgements
can expose a sent-but-unconfirmed reply, not invented acceptance. Return the
request ID even on timeout and permit receipt lookup without posting again.
Show unresolved input to the parent for inspection; an explicit replacement
uses a new key linked to the old request and warns about duplication. This is
**at most one dispatch and no silent loss**, not exactly-once execution. A
non-idempotent peer can consume input and die before acknowledging it. Neither
retrying blindly nor matching transcript text can close that gap.

Keep payloads, native dialog detail and any fallback transcript outside git in
owner-only directories (0700, files/socket 0600; verify ancestors, owner,
regular file and no symlink traversal). Erase payloads after definitive closure;
expire unresolved bodies after seven days with an explicit unavailable marker,
never erase evidence or turn expiry into a retry. Bound queued bytes and request
count; refuse excess before acceptance. Keep raw stderr in a bounded private
ring, never mirror it to journald. No prompt, tool input, credentials, dialog
answers or raw frames in telemetry, public receipts or transport events. This
does not change existing explicit report or `node ask` content. Same-uid
processes are trusted; this is not sandboxing.

### Adapter contract and parent controls

Negotiate capabilities at startup. Reject unsupported commands before dispatch;
never translate a permission into text or a steer into an unrelated new turn.
Use bounded newline frames, concurrent reader and serialized writer, reserved
control capacity and independent deadlines. A dialog can precede the very
acknowledgement a writer is waiting for. Coalesce display deltas only; on a
critical overflow stop intake and surface protocol loss rather than skip facts.

| Command or fact | Taskfleet meaning |
| --- | --- |
| Start / resume, ready, session bound | Verify executable, model, policy and session before input; store a native resume handle separately from a transcript locator. |
| Message / follow-up / steer | `run message` keeps its 32 KiB limit, message ID, attempted/result metadata and `read_or_acted: unconfirmed`. Default to steering a busy Pi and prompting an idle one. Offer explicit after-turn queueing. Bind steer to the observed active turn; reject a stale target. Use a fixed prose envelope for literal text so leading slash commands are data. |
| Interrupt / interrupted | Stop current work, not the run. Fence queued input first. A control acknowledgement is not proof tools stopped. Record intent separately from the eventual turn outcome. |
| Permission / question / reply | Store a typed pending dialog with origin, expected answer schema, deadline and opaque ID. Expose a private parent read and typed reply via stdin/file. First valid close wins under lock; correlate the exact native request and generation. Deny/cancel on expiry, unknown request or lost context; never reuse approval. |
| Turn started / tool started or finished / turn ended | Track nested work by ID, not text. A turn ends one model exchange or harness turn; it need not end the submitted instruction. |
| Settled / exited | Settled means the adapter has positive completion evidence and no open tools, background tasks, retries, dialogs or queued work. Unknown stays unknown. Exit is a process fact, never a successful task result. |
| Retrying / final turn error / transport lost | Track retry and reset hints separately. Suppress recovered errors. Surface exhausted `model_error` or `rate_limit` immediately via `turn_error` and sanitized `turn_error_detail`; clear on a new accepted turn. Use the old Pi file hint only as deduplicated fallback. Interrupt is not a provider failure. |
| Usage / limits | Deduplicate final per-message deltas by ID or replace cumulative snapshots by scope. Never add partial and final totals or charge account-level capacity to one worker. Unknown is not zero. |

For declared Pi `worker-v1` candidates the owner replaces the extension as the
only producer. Use the same validator and [v1 fixtures](../../contracts/worker-telemetry-v1/README.md):
`agent_active`, `tool_running` with valid counts, `settled`, latched `shutdown`;
normal 2 s floor, 30 s refresh, 90 s expiry. Keep the strict 4 KiB request;
check generation internally, not by adding wire fields. Extend eligibility
explicitly before other harnesses emit it. Telemetry never drives lifecycle.

`node ask` still uses `open_ask`, `asked`, `run answer`, escalation and its
recorded default. A native dialog instead adds `pending_dialog` metadata and
wakes default `run wait` immediately without error; neither sets the human
`awaiting_input` signal. Expose unresolved delivery separately. Keep `--terminal`
insensitive to these advisory wakeups. Do not infer startup or no-progress
from an absent pane. Preserve `stalled` for a stranded supervisor and
`attention_required` for clean exit without report. Give a reattach or receipt
hint instead of terminal attachment. Keep existing failure grading for final
turn errors; a wait returning is not a status transition.

Only `node report` or the report in `run merge` can declare successful task
completion. Keep the existing failure/cancel table, exit grace and OID-based
merge recovery. `merged`, `report_only`, `landed` and `landed_method` retain
their distinct meanings. `node round-report` outranks subsequent exit; close
input and drain the attempt. Preserve `round_reported`, `round_interrupted`
and resident state. `run interrupt` records the resident round first, then
signals. Under the resident operation lock, after verified exit, `run message`
rebases as today and opens a new attempt in the same tree and session with
only the next round's input. `run land` remains explicit and non-terminal.
No automatic resident retry or change to idle-expiry preservation.

### Adapter order and qualification

Pin exact tested versions and executable digests per platform in a reviewed
compatibility matrix. Record the resolved artifact, adapter revision, settings
sources, trust policy and capabilities with the candidate; reverify on every
launch, including resume. No PATH wrapper substitution, extra transport flags
or implicit upgrade. Starting test targets, **not** an approved support list:
Pi 1.10.0, Claude Code 2.1.330 and Codex CLI 0.156.1. Require fixture replay
and a bounded real smoke before admitting a new tuple.

1. **Pi RPC.** Start `--mode rpc --session <private-file>` with recorded trust,
   model and extensions; never add blanket approval. Verify `get_state` and
   session identity. Correlate `prompt` responses, including queued or locally
   handled commands without a model run. Use `steer` or `streamingBehavior`
   (`steer` / `followUp`), clear queues separately from `abort`. Map
   `extension_ui_request` to typed confirmation, selection, input or notice;
   reply by matching `extension_ui_response` ID. This is not a universal tool
   permission gate. Combine assistant `message_end` stop reason and usage,
   `auto_retry_*` and `agent_settled`; neither `turn_end` nor `agent_end` alone
   suffices. Disable competing extension delivery and telemetry endpoints.
2. **Claude Code.** Choose direct `-p --verbose` with both formats `stream-json`,
   open stdin, correlated user replay and stdio permission control. This keeps
   the Rust distribution independent of a second runtime. The Agent SDK offers
   typed callbacks but adds a locked runtime/SDK/CLI combination and still
   needs proof of the underlying executable and mode. A Pi provider bridge is
   not Claude's project, hooks or tools.

   Reject wrappers before execution, even if `--version` matches. Use an
   immutable verified real binary, allowlisted argv/environment and fixed
   trusted settings. Before exposing the worktree or user input, require a
   qualified **same-process** control handshake attesting effective mode;
   compare with the recorded policy. If the pin exposes mode only in
   `system.init` after a user message, it fails this gate. A disposable canary
   can detect forced bypass but cannot authorize a different invocation.
   No restricted launch on missing proof, no bypass fallback. Test explicit
   bypass only in isolation. Recheck later mode evidence and stop on drift.

   Route `can_use_tool` by `request_id` to `control_response`, including
   `AskUserQuestion` answers in the expected tool input. Use interrupt control,
   queued follow-ups rather than promised live steering, and `--resume` with
   the recorded session ID. Check top-level `result` subtype, `is_error`,
   interrupt intent and errors; drain `task_started` through matching
   notifications. Separate `usage`/`modelUsage` from `rate_limit_event`.
3. **Codex app-server.** One stdio server per attempt to isolate failures and
   approval scopes. `initialize` → `initialized` → `thread/start` or
   `thread/resume`; check effective sandbox and approval policy. Use `turn/start`,
   `turn/steer` with expected turn ID and `turn/interrupt` on the confirmed
   active thread/turn. Answer command/file approvals and `item/tool/requestUserInput`
   with method-specific decisions or answer maps on the original RPC ID.
   Follow `error.willRetry`, `turn/completed` status/error and late tool ends.
   Separate `thread/tokenUsage/updated` from `account/rateLimits/updated`.
   An unauthenticated handshake is not qualification.

### Conversation read boundary

Keep [node_transcripts](../RUN-TRANSCRIPTS.md) discovery keyed by run, node,
attempt and session. Open Habitat checks parent visibility and file identity
again on open, reads live or archived Pi history (never the rewritten resume
copy), and retains its Claude-specific reader. Do not label Claude as Pi.
For Codex, provide a separately versioned, owner-checked read source of bounded
normalized entries (role, text or tool summary, timestamp, stable entry ID,
parent ID), not an arbitrary path or a fabricated Pi session. Cap fallback
history at 16 MiB per attempt, mark truncation and gaps, retain with run evidence.
Keep native history under its existing retention rules.

The consumer feeds those entries to its existing conversation timeline, with
status, pending dialog and receipts from Taskfleet above it. Reload on
reconnect; deduplicate by native session and entry ID across resumed attempts.
Show missing or unsafe history explicitly. Live deltas can wait; if added,
key them by attempt and sequence and replace them with final entries. No
second agent connection, no browser parsing of raw protocol logs.

### Failure and migration boundaries

- On malformed/oversize input, partial final line or owner death, discard the
  incomplete frame, mark outstanding claims uncertain and stop the verified
  unit. Lost pipes cannot be reopened. Require proof the old invocation and
  descendants are gone before another writer. Automatic candidate fallback
  only before possible submission and under existing retry policy; after that
  preserve for explicit recovery, including any interrupted merge.
- On cancellation, commit the fence first, refuse new sends and permissions,
  interrupt, drain for a bounded grace, then stop only the proven invocation.
  Serialize start/stop per generation; never kill by mutable name or bare PID.
  Tools may already have changed files. Recheck ownership, registration, HEAD,
  source integration, dirty/untracked and submodule state after drain. Preserve
  on ambiguity or new edits even after a report. No global pruning or foreign
  pane lookup. Late events cannot reopen a closed attempt.
- Add `transport = "structured"` to an autonomous profile; omitted means
  terminal. Require all candidates to qualify and use direct preparation.
  Accept `--headless` as no display; reject explicit tmux placement, interactive
  use of that profile, unsupported hosts and incompatible isolation. No fake
  attach descriptor. Keep interactive runs on tmux via terminal profiles.
  Caller-owned runs are unchanged. Where migration completes, only interactive
  work needs tmux; legacy and non-Linux paths coexist meanwhile.
- Bump `STATE_SCHEMA_VERSION` before writing ownership fields. Read old runs
  without conversion, including Workmux and direct tmux evidence, attachment,
  retry and exact cleanup. Missing legacy evidence never authorizes structured
  teardown. Refuse mixed safety writers via [upgrade admission](../UPGRADE-ADMISSION.md).
  Roll back by selecting terminal for **new** runs; drain existing attempts on
  compatible binaries. Do not downgrade against unreadable state or discard
  evidence to clear the gate.

## Alternatives and consequences

A terminal extension is useful for legacy Pi but cannot expose a common,
correlated control stream. A shared daemon or external workspace manager would
introduce a second lifecycle authority and widen the impact of a crash. A
process per turn would lose live controls and session continuity. The chosen
cost is one small owner per active attempt, durable writes on control paths,
Linux-first delivery and ongoing compatibility testing. Some failures require
human reconciliation rather than an apparently seamless but unsafe retry.

## Implementation and evidence

Proposed serial queue `structured-workers` after `direct-worker-launch`.
Each step can land with activation disabled until its release boundary.

| Order | Issue | Deliverable |
| --- | --- | --- |
| 1 | `structured-attempt-state` | Schema, epoch fencing and recovery fixtures |
| 2 | `structured-attempt-owner` | Linux unit, barriers, reconnect and containment |
| 3 | `structured-delivery` | Private outbox and bounded duplex controls |
| 4 | `structured-pi-rpc` | Pi adapter and telemetry conformance |
| 5 | `structured-controls` | Parent commands, waits and consumer fixtures |
| 6 | `structured-pi-release` | First release: opt-in Pi including residents |
| 7 | `structured-claude` | Direct stream and permission qualification |
| 8 | `structured-codex` | Isolated server and conversation source |
| 9 | `structured-default` | Measured default decision, not automatic promotion |

Run scripted fake executables for all three protocols with a fake manager,
clock and crash barriers in the ordinary offline gate. Split and combine frames,
reorder acks, duplicate replies, delay old events, inject retry then success,
fill queues and kill each actor at the boundaries above. Assert dispatch counts,
replayed state, canary privacy, no orphan and intact foreign and dirty trees.

Separately run opt-in real tests in disposable trusted projects under time and
spend caps. For Pi, start without tmux, disconnect the client, restart the run
supervisor mid-tool, answer a dialog, resume a second resident round and verify
one history and a recorded git landing. Cancel another during a write. For
Claude exercise forced bypass rejection, denial, hooks, skill, MCP call,
background completion and fresh-process resume. For authenticated Codex require
a successful tool, approval, question, steer, interrupt, usage and resume on a
new server. Compare matched terminal jobs for time to accepted input and error
visibility; require zero unexplained deliveries, duplicate rows, orphan writers
or lost edits. Test rollback and old records before changing any default.
