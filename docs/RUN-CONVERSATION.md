# Private conversation reads and controls (manual Pi contract version 2)

Manual Pi v2 is additive: the outer CLI envelope and private window retain
`schema_version: 1`; `conversation_contract_version: 2` is the negotiated
feature version. Other adapters and Pi runs created without a reviewed checkout
keep their existing contracts. A browser must require `2` from the exact selected
profile before reserving anything and from the bound run before acting. Old
binaries may omit it; an unqualified profile returns `null`. Neither qualifies.
A pre-v2 writer cannot operate a checkout-bound v2 run.
See the [v2 consumer fixtures](../contracts/pi-conversation-v2/exchange.json)
for complete examples, including explicit nulls.

`run conversation <run-id> --json` returns an owner-checked, bounded window from
native Pi history or a bound adapter's normalized display fallback.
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
retained Codex epochs) or the ACP display cache size, and `live_seq` is an
optional coalesced display counter; they are not interchangeable. The native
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
qualified roles. `run show` returns a `capabilities` object with the effective
role, current target and state, and latest settled instruction outcome. Product
Settings owns native sign-in; Taskfleet never runs a login flow or forwards a
token or code. A pinned extension may present typed
questions or confirmations; this is **not** a universal tool permission gate.
No automatic origin, live steering, follow-up, attachments or model switching
is enabled by this profile.

### Match a sign-in probe to Settings

The profile preview reports `harness` (`pi`, `codex`, `claude`, `acp`, or
`null` for no single identified route) and `native_sign_in_probe` alongside
`native_sign_in`. Treat `present` and `required` as actionable only if the probe
is `qualified` and its `native_store` matches the Settings route's harness,
store kind and Unix UID. The store kinds identify the native directory passed
to the probe: `pi_agent_dir`, `codex_home`, or `agy_home`. `relative_path` is
relative to the invoking user's `HOME` (`.` means HOME itself, `null` means
no such relative path). For a filesystem match, compare `id` against the
configured directory's `fs-v1:<device>:<inode>` from `stat` (decimal numbers).
Do not treat the ID as an account identity, an authorization token, or a
persistent ID across directory replacement.

`unqualified` means there is no verified probe route, and `unknown` means a
verified route did not give conclusive status for the same store. Both yield
`native_sign_in: "unknown"` and `native_store: null`; don't offer a sign-in link
from either. Pi checks whether the exact configured model is available to its
native process, not whether a provider would accept a request. Codex and ACP
can qualify for native status without qualifying for model input. The Claude
Agent SDK route has no qualified native status probe in this build; no Claude
credential lookup or terminal CLI fallback is attempted. Use the profile
preview, not `run show`'s per-attempt status, to match Settings.

### Bind create to a deployment-reviewed Pi launch

`run capabilities --profile chat --json` returns `data.expected_launch_supported`
(`true` means this CLI implements the check; absent on older binaries) and
`data.expected_launch` (the qualified manual Pi tuple or JSON `null`). Do not
fall back to an unbound create when the tuple is absent or null. Compare the
whole preview object against the independently deployment-approved tuple for
this account. A fresh preview describes what is configured, not what is approved.
Worker and non-Pi routes do not supply a tuple.

From the intended workspace, pass the **whole approved JSON object** as one
argument. Use the same CLI and logical state home as for preview:

```sh
taskfleet run create --kind conversation --interactive --profile chat \
  --title 'Manual conversation' --idempotency-key "$create_key" \
  --expected-launch "$approved_launch_json" --json
```

The object includes the exact executable path and SHA-256, profile, harness,
provider and model (separate strings, unlike `data.model`), the ordered list of
extension path/SHA-256 objects (`[]` for none), `extension_launch_identity`
(`null` if unset, or `"open-habitat"`), and the native Pi **agent** directory
path (`native_store_path`, not a session file or the Settings probe's `id`).
Every key is required, including the nullable one. The complete [consumer
exchange fixture](../contracts/pi-conversation-v1/expected-launch.json) shows
both preview envelopes, create, replay and refusals. An example refusal (exit
1, JSON on stderr, no stdout):

```json
{"schema_version":1,"error":{"code":"expected_launch_mismatch","message":"conversation launch differs from the reviewed tuple: model","details":{"differing_fields":["model"]}}}
```

`invalid_expected_launch` means malformed input; `expected_launch_unsupported`
means the command or route does not accept a tuple. For an otherwise selectable
Pi route, `expected_launch_mismatch` lists different tuple members, or fields
whose file pins or paths cannot be verified. Treat `extensions` as one ordered
field. An unavailable or malformed route can instead report
`conversation_policy_denied` or `structured_candidate_unqualified`. A mismatch
before reservation does not consume the key. Never clear a refusal by silently
switching to the current tuple; reconcile it with deployment policy first.

On an ambiguous create, retry the same key, profile, title, workspace and tuple.
A published retry gives the original run ID (`idempotent_replay: true`,
`phase: "published"`), without re-reading the live profile to decide whether
to replay or starting another supervisor. `idempotency_key_conflict` means
that key identifies a different request; changing or omitting the tuple
counts as a different request. `conversation_reserved` means the original
operation is not published; do not generate a replacement key to get around
it. If the reservation persists after the creator exits, the consumer needs
operator reconciliation; normal create does not rebuild abandoned staging.
Neither publication nor supervisor confirmation means ready for input.

`run show` returns the recorded tuple in `capabilities.expected_launch`, or
`null` on an unbound conversation. A replacement supervisor can reconnect to
the existing owner; that does not launch a new Pi or resend input. Any actual
launch, including explicit parked resume on the same native history, must
still match the recorded tuple. A mismatch refused by `run resume-conversation`
leaves the conversation parked. Stop and End remain available after policy
withdrawal on a tuple-aware writer. Keep that writer until these conversations
have ended: pre-tuple binaries cannot supervise or control the recorded route.
With no tuple the previous create, replay and resume rules apply.

These are launch pins, not an immutable snapshot of the native agent store,
provider endpoint, extension dependencies or same-user files. The Settings
probe and Habitat's ownership checks remain separate.

### Bind the browser's checkout and reconcile startup

For v2, also pass `--expected-checkout "$approved_checkout_json"` to the
reviewed create above. The object has exactly `cwd` (UTF-8 canonical absolute
path), `dev` and `ino` (unsigned filesystem identity integers), and `created`
(the filesystem birth time, an RFC 3339 timestamp with full available precision).
Capture these independently from the approved, opened directory; don't
substitute mtime/ctime or infer the identity from a run's worktree field. On
filesystems without birth time the route is unavailable. The CLI compares the
capture to its actual launch directory and fails with `expected_checkout_mismatch`
before reserving a new key. The attempt checks the recorded identity again and
enters it by descriptor. The original workspace is not created, removed, or
otherwise managed by Taskfleet.

Keep the original workspace, title, profile, launch tuple and checkout identity
with the key. A same-key retry cannot change or drop the checkout object. Read
`data.checkout` in `run conversation` as the **recorded** binding, including
when the history is unsafe or the run has parked or ended; that field alone is
not a fresh authority check. The private window carries `data.conversation.target`
and `data.conversation.ready_for_input` on the same state cut as its cursor.
`run show` also exposes `capabilities.ready_for_input` for its exact target.
An Idle projection and a live supervisor are not proof: the native owner and
child births, boot, authorization, exact session/checkout, policy, and unsettled
delivery are checked under the run lock. Both prompt admission and the native
write claim check again. A process can die after either check; an accepted intent
is still not a promise of native delivery. Require a usable window with the same
target and exact checkout before displaying a ready browser composer.

A successful reviewed create retains the legacy publication `phase` and adds
`startup: {"phase": ..., "reason": ...}`. Once published, poll this object in
`run show` or the private window. `published` means no native start request is
recorded; `starting` means not yet verified; `ready` is positive dispatch
readiness. `active`, `parking`, `parked` and `retired` describe a run not admitting a new
prompt. `refused` has a reason such as `native_launch_pin_unverified`,
`conversation_policy_denied`, `native_sign_in_required`,
`expected_checkout_mismatch` or `native_binding_unavailable`.
The supervisor retains a typed reason for a startup check that actually refused
launch. `native_owner_start_or_transport_failed` means failure evidence exists,
but no more specific cause can safely be attributed to that invocation. Do not infer a
specific native refusal from a child exit, and do not parse supervisor logs.
`uncertain` (for example `native_invocation_unverified`) is not evidence that a
start was prevented or containment proven. A timed-out or unconfirmed supervisor
start is not another native launch permit. For a known published run that never
requested native startup, an operator can use the existing unscoped `run reattach`
to start supervision of **that run**, not create another one. The browser does not
use that unscoped verb.

The `conversation_reserved` refusal carries `error.details.phase: "reserved"`
and the reserved `run_id`. An operator can repeat exactly the same reviewed v2
create with `--recover-reservation` once its creator has stopped. That flag can
recover only an existing unpublished reservation with a verifiable unlocked
materializer lease. It rebuilds private staging and publishes the original run ID
with the same checkout and pins; it never creates another reservation, removes a
published record, or invents a fallback binding. A failed verification preserves
all evidence. The flag is not an automatic browser retry.

### Opt in to reviewed Pi extensions

Append up to eight `"--extension", "/absolute/path/hook.mjs", "--extension-sha256", "<sha256>"`
pairs to the Pi `command` array, in launch order. `.ts` and `.mjs` files are
supported; discovery and MCP remain disabled. Use canonical paths to same-user
0600 regular files in same-user 0700 directories, without symlinked or
untrusted ancestors. A missing, changed or invalid pin refuses create or
resume, and the attempt owner rechecks before launching Pi. `run show`
reports the recorded paths and hashes in `capabilities.pinned_extensions`;
this is the launch list, not a readiness signal. Use self-contained,
reviewed code (including its use of Pi and built-in runtime APIs). These pins
cover entry files only; they are not a sandbox or a way to pin arbitrary
imports and packages.

The Habitat process companion and Microsoft permission hook can be loaded
as individual pinned `.mjs` files. For the companion's session checks, append
`"--extension-launch-identity", "open-habitat"` after the pins. Taskfleet
then derives `OPEN_HABITAT_CONVERSATION_ID` from the exact native Pi session
and `OPEN_HABITAT_LAUNCH_GENERATION` from the current attempt, not inherited
environment values. It does not configure Habitat membership, a process
socket, a process-manager package or any integrations. See the `run dialog`
and `run reply` flow below: a Pi confirmation uses a JSON boolean. Extension
details stay on the private read and do not enter the event stream.

To qualify the consumer hooks with the pinned standalone Pi, use
`python3 scripts/conversation-pi-smoke.py --opt-in --habitat-daemon-dir <source-dir> <built-taskfleet> <pinned-pi>`.
Omit `--habitat-daemon-dir` for the self-contained fixture. Optionally add
`--pre-v2-taskfleet <format-5-binary>` to also check that the older writer
refuses supervisor replacement. The consumer variant uses a synthetic guarded
tool, not a real integration or account.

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

### Antigravity ACP qualification (input and import disabled)

The Linux x86-64 status pin is Antigravity CLI 1.5.28, ACP wire version 1.
A dedicated `transport = "structured"`, `residency = "local"` profile has one
`harness = "agy"` candidate with only the pinned absolute executable in
`command`. Its `[conversation.<profile>]` has `manual_model = "native-default"`,
`agy_home` (the same absolute private HOME as the product's native Settings
route), and `private_owner_only = true`. This is a deployment attestation, not
proof of a person's identity. Shared deployments must not configure the route.
The profile can report `native_sign_in` from native `login --status` without
admitting input or driving login. Workers and automated input are not supported.

ACP v1 has no prompt-start acknowledgement. Only the matching final result
can resolve the original delivery; chunks, tool updates and permission requests
are not acknowledgements. The generic acknowledgement deadline does not apply
to the final result of a running ACP turn; Stop is still bounded. A lost result leaves the run unavailable for new
input. The bounded window replaces replay on each generation; ACP's chunks
have no durable entry IDs, so discard earlier generations rather than
appending duplicates. Tool updates merge provided fields without treating an
omission as deletion. Denial uses the offered `reject_once` option. Only exact,
fully displayed supported actions can use `allow_once`; missing details are
decline-only, and action changes close the decision without consent. Neither
always choice is exposed. Stop sends `session/cancel` and cancels an outstanding
native decision. A timed-out Stop or unproven exit does not imply settlement.

#### Product cutover from a drained native binding

Check the profile's `native_sign_in` before starting a cutover; don't reserve
an import on a required or unknown sign-in. The product must durably fence the
old route against new work and verify that its old writer and dependent work
have drained and exited. It keeps that
fence across restarts, including while it reconciles ambiguous responses. As the
binding's Unix owner and from its verified workspace, run
`run adopt-conversation --profile <name> --binding-file <private-file> --origin person --json`.
The [v1 import fixture](../contracts/acp-conversation-v1/import.json) shows the whole
0600 request (in a private directory). `conversation_id` is the stable product
key; do not generate a new key on retry. `drained: true` is the product's evidence
assertion, not a way for Taskfleet to inspect an arbitrary legacy process.

Taskfleet reserves the native store/session for one run before launching the
attempt owner. A matching published retry yields the same full run ID; a
changed request for the same key conflicts. `conversation_reserved` means the
original record is not yet published: keep the old route unavailable and
reconcile the same key. A proven-dead materializer's private staging can be
rebuilt under its original lease, retaining its run ID and native claim.
Publication or supervisor confirmation is **not** permission to switch. Use `run show` and `run conversation` as illustrated in
the [cutover fixture](../contracts/acp-conversation-v1/cutover.json). Switch only
when the same run and generation have `ready_for_input: true` and positively
loaded history on the requested session. Crash before switch: keep the legacy fence,
recover the run ID with the same request, and recheck those conditions before
committing the product's binding update. If publication preceded a supervisor
start, `run reattach` can restart supervision of that same run; it does not
replace a native session or retry an uncertain native launch. Missing history, an unqualified role,
or an uncertain launch is unavailable, not a signal to use `session/new`,
create another run, or restart the legacy writer. The normal `session/load`
path also verifies the same profile and session when resuming after restart.
Native history stays in place. The [dialog fixture](../contracts/acp-conversation-v1/dialog.json)
shows the private detail and the two typed reply bodies.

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
not grant future consent. Stop is `run interrupt --target … --idempotency-key K`
against a busy turn. It fences subsequent grant claims before asking the
current child to abort. A reply claimed before Stop won the run lock may still
reach the child; Stop does not roll back that I/O. End is
`run cancel --target … --idempotency-key K`; it is not a worker report or a Git
operation, and it can close a conversation that failed before readiness.

Retry an ambiguous Stop or End with the **original command, key and target**.
The keyed response's `receipt_seq` identifies the recorded request; the
original `stopping` or `ending` phase is returned even after the turn drains
or the run is cancelled. This is acceptance, not completion: use `run show`
to track settlement. Keys are scoped to the run and cannot be reused for a
changed target or another action (including send and reply). A new End key
cannot claim a receipt for an End already in progress or completed. Legacy
unkeyed controls still work but cannot recover a receipt. On
`conversation_target_stale`, refresh the view; never replay an old Stop
decision against a different turn. Policy withdrawal blocks new
prompts, resume and grants while leaving Stop, End, and typed confirmation
refusal available. `run resume-conversation --target` reopens a parked run on
the exact native history after containment, without sending any prompt.

### Reconcile v2 operations without repeating a write

Use `run conversation-operation <full-run-id> <verb> --target "$original_target"
--idempotency-key "$original_key" --json`, with `--dialog-id <uuid>` for `reply`.
Verbs `send`, `reply`, `stop`, `end` and `replace-supervisor` take the original key;
`resume` is looked up by the original parked target alone. Do not send prompt or
answer bytes to this command. A known key with a different epoch, revision, verb
or dialog fails with `delivery_key_conflict`. Private reads are stdout-only.

`admission` is `not_admitted` (no matching durable intent **at this cut**),
`pending` (queued or writing), `accepted` (native acknowledgement for a prompt,
verified full write for a Pi reply, or a durable control intent), `refused`
(correlated native rejection), `uncertain`,
or `retired` (withdrawn before delivery). A synchronous refusal before intent
has no receipt and looks like `not_admitted`. An unapplied journal tail or a
missing part of the journal cannot prove absence and yields `uncertain`.
Wait for the current writer to project an unapplied tail. If supervision is
absent, recover supervision of the **original run** as an operator; a lookup
never replays the journal into state. Don't resend input to repair a read.
`request_id`, `receipt_seq`, `resume_generation`, `settlement`, and `reason`
are nullable. A success envelope never implies native execution.

Turn settlement is correlated to the original input or Stop's fenced turn by
metadata in the journal, including after parking or generation replacement.
`completed`, `failed`, `interrupted`, `rejected` and `settled` reflect observed
completion, not just prompt acknowledgement. Pi replies are write-only:
`accepted` with `sent_without_ack` means written once, not proven acted on.
Never retry that as new consent. A Stop displaced by
End without separate turn settlement remains unsettled; End's `ended` requires
verified containment. Read `run show` for the *current* revision, not to infer
historical settlement from `last_outcome`.

### Recover the original epoch, not its prompt

`capabilities.recovery.kind` (also carried in the window) distinguishes
`same_live_invocation`, `parking_reconcile`, `parked_resume`, `parked_refused`,
`invocation_dead`, `invocation_uncertain` and `retired`. The first identifies the live native
pair, independent of whether the supervisor is already running. A replacement
requires no live supervisor and a fresh exact target:

```sh
taskfleet run reattach "$run" --target "$target" --idempotency-key "$key" --json
```

This records a scoped boot request and verifies the same native invocation again
at supervisor startup. If that exact invocation is already parking, the same
scoped command can restore supervision solely to finish proving containment;
lookup reports `parking_supervisor_verified`, not a live input writer or a
completed park. `same_invocation_verified` is historical boot evidence, not
current input readiness. If boot cannot be confirmed, inspect the original
key and target. A matching retry is lookup-only; it does not spawn again. The
operator may re-observe and authorize a fresh replacement only if the exact live
invocation is still verifiable and there is no supervisor. There is no browser
recovery write for an otherwise dead or uncertain invocation. `parked_resume` attests
containment and the recorded session, workspace and policy; the resume action
checks the file hashes before admitting any new generation. Use
`resume-conversation` with the original parked target; its lookup returns the
newly reserved `resume_generation` and `bound_session_verified` only once that
same session was verified by the new owner. The resume response privately
returns the same `checkout` and reserved `resume_generation`. If the parked
run has no supervisor, the admitted resume can start one for that run.
Neither recovery replays prompts.

Retire private dialogs on Stop, End, an epoch change, expiry, or loss of authority.
`grant_allowed: false` is not a grant; a caller authorized to contain the same run
may still submit a boolean `false` to its exact dialog when policy is withdrawn.
Do not treat malformed or no-longer-authorized detail as a permission card.
On `unsafe`, `missing`, a malformed envelope, or a stale target, replace or discard
the private view, never fall back to raw history. A `replace` record may have
the same cursor if process liveness or policy changed without a journal event.
Safe settled history (including End) remains readable while the product's
visibility and checkout checks allow it.
