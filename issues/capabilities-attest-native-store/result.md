# Result

`run capabilities --profile … --json` identifies the harness and reports the sign-in probe separately from role admission. A conclusive result includes the native directory kind, Unix UID, filesystem identity and, where possible, a path relative to `HOME`. A missing pin, unsupported route, failed/malformed reply or changed directory never becomes `required` or identifies an attested store. Taskfleet emits neither credentials nor child output.

Focused release-mode nextest passed (34 tests, including help snapshots, policy refusals, malformed Pi model lists and replacement of a native store during a probe). Native smoke passed for Pi 1.10.0 (`present` with a loopback model, `unknown` after a pin change), Codex 0.156.1 and Antigravity 1.5.28 ACP (both `required` in unsigned private stores with input still disabled). The tests compared each attestation against `stat` of the directory actually passed to the probe.

Claude is `unknown` / `unqualified`. The [Agent SDK account API](https://code.claude.com/docs/en/agent-sdk/typescript#accountinfo) reports optional account metadata on an initialized query, not an explicit signed-out or store-identity signal. Taskfleet has only a fixture Claude SDK owner, not a pinned production SDK route to attest. No fallback to a terminal CLI or direct credential lookup was added. Settings should not offer a sign-in link on this result.
