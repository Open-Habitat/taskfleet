# ADR 0007 — One harness adapter for conversations and workers

- **Status:** Accepted 2026-12-20 with two owner changes (see Owner decision).
- **Date:** 2026-12-20
- **Extends:** [ADR 0005](0005-structured-workers.md) and [ADR 0006](0006-state-format-transition.md)

## Context and options

Open Habitat needs the same native agent at the top of a conversation and
inside a worker. Two runtimes would have to agree about who may answer a
permission request and who owns a resumed session. Treating a conversation
as a resident worker instead would impose a branch, rebase and round report
on every exchange. **Share the protocol owner, not the completion rule.**
Habitat authenticates the person, resolves the workspace and renders the UI.
Its per-user daemon invokes the routed Taskfleet CLI; only the ADR 0005
attempt owner talks to the harness. No browser socket to the agent, shared
agent daemon or new orchestration engine.

## Decision

### One conversation, many turns

Propose `run create --kind conversation --interactive --profile <structured>`:
a single node, Linux first, no parent, initial task or worker instructions.
Require an idempotency key and bind the owner's existing workspace (canonical
cwd and filesystem identity). Taskfleet owns the process, **never** the
checkout. Refuse worker reports, merge, land, resident flags, tmux placement
and workspace cleanup. Ordinary interactive spinoffs still use tmux. Autonomous
workers still need their told report; their parent, not the person by default,
controls them. An explicit handoff must not create a second decision channel.

1. Habitat sends the person's literal input via `run message` with full run ID,
   private body file, stable operation key and expected target from `run show`.
   Compare the generation and idle revision even for a new prompt; reject a
   stale tab or busy session unless an explicit targeted steer or follow-up
   is supported. Use `run receipt` after timeout. Reusing the key returns the
   same receipt or a conflict, never another send. Acceptance is not completion.
2. A native turn end closes only that turn. Show the instruction as finished
   only on correlated final evidence and drain (including tools, retries,
   background work and dialogs); distinguish failure, interruption and unknown.
   The run stays running between prompts, even on browser disconnect. Keep the
   owner warm while busy; after a configured idle interval measured from proven
   settlement, serialize parking against sends, drain and release the child.
   Park only if native resume is qualified. Retain the run and session claim;
   reopening starts a fresh generation on that exact session after proving the
   old invocation gone and rechecking workspace and policy. Never replay a
   prompt or silently replace lost history. Uncertain delivery blocks progress.
3. Stop means `run interrupt` against the observed active turn: fence dependent
   input and permissions first, then interrupt and await evidence. It is not
   rollback. Explicit End uses `run cancel` to fence the entire run and stop
   only verified processes, retaining history. Neither settlement nor process
   exit records success. Unexpected exit requires recovery, not a fresh chat.

### Two reads and one decision path

`event tail` carries durable sequenced **metadata** (including pending dialog
and receipt changes), not chat. Add a private, versioned `run conversation`
snapshot and `--follow` JSONL stream for both roles. Return bounded entries
and a cursor from the same cut. Stream displayable text, optional published
thinking, tool starts/updates/results and parent IDs. Key deltas by attempt,
generation and sequence; replace them by final session/entry IDs. On gaps
reload the snapshot, replacing the window when native replay lacks stable IDs.
Mark missing, truncated and unsafe history. No raw frames or secrets in events.

Derive history from the bound native source, not a second canonical log;
use ADR 0005's bounded private fallback where necessary. Keep existing
`node_transcripts` and Habitat's verified live/original Pi and separate Claude
worker readers for legacy runs. New reads check owner and session identity;
Habitat rechecks conversation ownership or parent visibility on every open
and reconnect. A transcript locator never authorizes control.

On notification fetch `run dialog` privately. Display the exact action and
choices; `run reply` takes a typed answer on stdin and a stable key. Bind the
opaque target to full run/node, attempt/generation, session, instruction,
turn, native request and action revision. Recheck under lock at claim, including
expiry and cancellation. First valid close wins. Changed or incomplete details,
old generations and late replies cannot grant permission; deny or cancel on
context loss. Map allow-once or deny only to offered choices, never text or
persistent consent. Keep `node ask` separate. Preserve ADR 0005's one-use
outbox and uncertain result even if the permission precedes the prompt ack.

### Qualification order and policy

Publish a versioned profile capability preview and effective `run show` JSON.
Intersect tested adapter features, session negotiation and reviewed deployment
policy. Expose `interactive`, `worker`, `automated_input` independently, plus
`resume`, `history`, `thinking`, `tools`, `approve_once`, `questions`, `steer`,
`follow_up`, `interrupt`, `attachments` and native model/effort choices.
Absent means unavailable. Hide unsupported controls; enforce again in Taskfleet
at launch, resume and dispatch. Habitat distinguishes human actions from jobs;
Taskfleet checks the declared origin and role, not whether a same-UID process
is really a person. Unknown origin cannot claim manual-only access. Never weaken a
required permission policy. Keep stop and denial available on policy withdrawal.

The person signs in outside both products, under the same Unix user and native
profile. Only the native runtime accesses, stores or refreshes credentials.
Return a sign-in-required reason, never relay tokens, codes or login flows.
Neither a successful login nor a protocol handshake grants automation rights.
These are conservative admission policies, not interpretations baked into adapters:

| Order | Adapter for both roles | Initial policy boundary |
| --- | --- | --- |
| 1 | Reuse Pi RPC, session file, extension dialogs and settlement. Extension UI is not a universal tool gate. | Review the actual provider and auth route for each role; Pi support grants no subscription rights. |
| 2 | Codex app-server per attempt: thread resume, turn IDs, sandbox and approval checks. First independent test of the common contract. | Respect [workspace controls](https://developers.openai.com/codex/auth/); require an approved automation route for workers, not inferred personal chat access. |
| 3 | Claude Code via a pinned Agent SDK helper and permission callback, including questions and background drain. No direct stream-json fallback. | For either role require an [SDK-appropriate route](https://code.claude.com/docs/en/legal-and-compliance) such as native API or cloud configuration. Do not broker subscription login. |
| 4 | Unmodified `agy acp`: load, prompt, ordered updates, permission options and cancel. One prompt at a time initially. | [Supported wrapping and delegation](https://antigravity.google/docs/faq/) do not settle [remote automated chaining](https://github.com/google-antigravity/antigravity-cli/issues/2053). Personal sign-in: private, single-person manual turns only. No hosted sharing, scheduled sends, fan-out or workers until separately cleared. |

### Cutover and release

Keep Habitat's native ACP experiment until signed-in replay, permissions,
interruption and restart qualify. Then fence the old route, drain and prove
its writer gone. Under exclusive binding ownership, idempotently import the
existing Habitat conversation ID → UID/profile, workspace identity and native
session ID association into a Taskfleet run. Verify `session/load` before
switching the binding to the full run ID. Native history stays in place.
On missing session or uncertain cutover preserve the binding unavailable;
reconcile by key before retry or rollback. Never run both writers. Retire the
Habitat adapter after cutover, not the user's native sessions.

No 0.29.x backport. Proposed 0.30 sequence, each opt-in, no default change:

1. `conversation-state`: include safety-bearing distinctions **before the first
   released format-5 writer**, with `state-format-five`. If missed, defer
   incompatible writes to a new isolated format, not a 0.30 patch. Later
   steps fit 0.30 only if every format-5 writer preserves their safety facts.
2. Qualify `state-format-five`, then `structured-pi-release` independently.
   `conversation-pi` adds the shared reads, policy and interactive controls.
3. `conversation-codex` extends `structured-codex` to both roles. Then
   `conversation-claude` replaces the conflicting direct-launch `structured-claude`
   scope per the December 17 decision. On approval reconcile the old issue order
   before scheduling. Finally `conversation-acp`. Require offline replay and
   bounded authorized native proof per role; a blocked role stays off.

**Habitat backlog (not filed here):** (1) route owner actions and worker reads
through the pinned CLI with visibility checks; (2) consume capabilities, cursors
and typed decisions in the shared timeline, trial Pi before changing defaults;
(3) migrate ACP bindings with crash recovery and remove the experimental writer.

## Owner decision (2026-12-20)

Accepted with two changes, which override the text above where they conflict:

1. **Sign-in happens in the product's settings.** The person signs in to each harness from Open Habitat's Settings, which drives that harness's own official sign-in flow under the person's Unix user (relaying only the sign-in address and a one-time code, never storing or logging it). Credentials stay in the harness's native store. Taskfleet does not drive sign-in; it reports per profile whether the native sign-in is present or required, so the product can link the person to Settings.
2. **Claude uses the same subscription sign-in as the product does today**, not only an API key or cloud route. If the provider objects, the policy changes then. Keep this a per-profile policy flag, as the table intends.

Keep the implementation light, in the spirit of ADR 0006's owner decision.

