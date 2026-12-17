# Parent controls for structured workers

These controls require an admitted structured attempt on Linux. They do not
select the transport, enable a profile, or change terminal `run message`.
Until Pi qualification and profile activation, the structured path is only
exercised by disposable fixtures.

## Submit and look up a request

```sh
taskfleet run message "$run" --idempotency-key "$key" --body-file instruction.txt --json
taskfleet run receipt "$run" "$request_id" --json
```

A structured message is nonblank UTF-8 of at most 32 KiB without NUL. The
owner prompts idle Pi and steers active work when it dispatches the request;
`--follow-up` instead queues behind active work. A structured call returns a
receipt for **durable intent**, not necessarily a native acknowledgement.
Keep the key and request ID on reconnect. Reuse the key with identical bytes
and destination to obtain the same request; changed input under the same key
is rejected. Use different keys only for deliberately distinct operations.
Use `--body-file` rather than putting private instructions on argv.

`data.request_id` identifies a request in a run (`message_id` is the same ID
for message consumers). `delivery` is one of `unsent`, `sending`, `accepted`,
`rejected`, `sent_unconfirmed`, `uncertain`, or `withdrawn`. A native
acceptance is not evidence that the worker read, acted on, or completed the
instruction: `read_or_acted` remains `unconfirmed`. `sent_unconfirmed` is used
for a full write on a control channel with no native reply acknowledgement.
`uncertain` means input may already have reached the worker. Inspect it using
its ID, not a new message. Loss of the owner's pipe cannot be repaired by
retrying a claimed request. `body_available` is a retention marker, not a
body retrieval API. No request or reply body is in the receipt.

## Native dialog, not `node ask`

`run show`, each `run list` row and each `run wait` outcome expose the optional
`pending_dialog` object for the earliest open decision, and
`other_pending_dialogs` when there are more. The fields are `id`, `node_id`,
`attempt`, `generation`, `answer`, and `deadline`. A parent that has verified
its authority to see the run can inspect a specific open dialog:

```sh
taskfleet run dialog "$run" "$dialog_id" --json
# Select option index 1 (the second option) from a selection dialog:
printf '%s\n' 1 | taskfleet run reply "$run" "$dialog_id" --idempotency-key "$key" --json
```

`run dialog` is a **private** stdout read; it refuses a file destination via
`--output`. Do not copy `detail` into event logs or share it with users who
cannot see the run. `run reply` accepts one JSON
value (boolean for `confirm`, string for `text`, zero-based in-range integer
for `select`) of up to 32752 bytes from stdin or a 0600 file in a 0700
directory via `--body-file`. The private body is padded before queueing so a
journaled length cannot reveal a short answer.
Never pass the answer on argv. A reply is scoped to the opaque dialog ID and
current attempt; expiry, a different generation, or another valid reply
closes it. Replaying a winning key is receipt lookup, not a new approval.
A reply does not authorize any future native request.

## Wait and reconnect

A native dialog wakes default `run wait` without failure or a status change.
`asked` / `open_ask` still refer to `node ask`, which is answered with
`run answer`. Neither is `awaiting_input` (the separate human-attention
signal). A final Pi turn error, `transport_lost` or `reconnect_unverified`
can also wake a default wait and grade as exit 3 with `--fail-on-error`.
A reconnect failure is not proof of process death: try `run reattach` if
supervision is stranded. `unresolved_delivery`, when present, lists request
IDs needing inspection even if other attention takes precedence. A closed
attempt can still have receipts. `--terminal` ignores advisory wakeups.
Clean unreported exit still requires attention; no receipt, turn or dialog
settles a worktree or proves a landing. Structured runs have no terminal
attachment.

## Consumer fixtures

See [`controls-v1.json`](../contracts/structured-controls-v1/controls.json)
for sanitized parent-control shapes and
[`conversation-v1.json`](../contracts/structured-controls-v1/conversation.json)
for transcript read scenarios. The scenario wrappers and expected actions are
test input, not CLI envelope fields. A host must check its own run and parent
visibility before opening private detail or a transcript, including after
reconnect. The browser receives the host's read model, not an owner socket or
raw protocol frame. A missing, denied, truncated or unsafe transcript is not
an empty successful conversation. See [transcript discovery](RUN-TRANSCRIPTS.md)
for file identity checks and deduplication.
