# Codex adapter qualification

## Compatibility

The offline pin is the Linux stdio dialect of Codex CLI **0.156.1** (`codex-app-server-v1`). The fixture pins its canonical executable path and SHA-256 per run, checks `--version` with a deadline, and checks startup and thread policy before delivering input. The fixture launch uses an isolated private Codex home, an explicit read-only/no-network sandbox and user-reviewed on-request approvals. It does not import host authentication or settings. No real artifact digest/platform tuple is qualified; no profile or experimental feature enables it. The fixture's protocol reference is the TypeScript schema emitted by `codex app-server generate-ts --experimental` at the pin.

Command approvals use one-shot decisions only; they never grant a session-wide rule or policy amendment. The private command dialog explicitly warns that accepting can run the command outside the sandbox. At this pin file approvals are decline-only: the request does not bind a patch revision, and display updates can change between item start and approval. A question reply is a JSON object with one answer string for each offered question ID. Limits are account-level observations only; `CodexThreadUsage` is a replacement cumulative snapshot for the thread, not an attempt charge. Codex is not eligible for `worker-v1` telemetry. No turn result changes Taskfleet lifecycle.

## Authenticated smoke — not run

On December 20, 2026 the installed executable reported `codex-cli 0.156.1`, and `codex login status` for the worker Unix user reported `Not logged in`. A no-input, unauthenticated probe in an isolated git checkout confirmed `initialize`, `initialized` and a matching read-only `thread/start` reply. That probe neither exercised the model nor qualified an executable. No login, host config change, or live model request was attempted.

Before activation, run an opt-in smoke as the worker Unix user with authorized Codex authentication in the approved launcher configuration, an entitled model, and a trusted disposable git checkout. Review the resolved real binary path and digest, launch environment, explicit model and effective sandbox and approval settings (including the mode/settings that expose `request_user_input`). Use direct `app-server --listen stdio://`, a wall-clock cap (at most eight minutes for the sequence), no unbounded retry, and a pre-approved spend cap with short prompts. Then verify:

1. Start a thread, perform one harmless successful tool call, and route a real approval by its exact request ID. Confirm that no reply is sent before the caller decides. Verify a native file request is declined and that no stale preview can authorize a write.
2. Receive and answer a native `item/tool/requestUserInput` (not a prose question). Steer the observed active turn and interrupt it. Check the actual terminal turn notification, late tool ends, and separate thread usage/account limits. A `turn/start` or interrupt receipt alone is not evidence of success.
3. Stop and reap the server, prove tool containment, then resume the recorded thread ID in a new stdio process from the same private store. Send only next-round input and verify normalized history identity and no duplicate entry, leaked private body, or unexpected tool process.
4. Exercise rollback before qualifying: select terminal transport for new work, drain structured attempts on the binary that recognizes their journal, and preserve the private history and incomplete-delivery evidence. Do not downgrade against unreadable state or delete it to get past admission.
