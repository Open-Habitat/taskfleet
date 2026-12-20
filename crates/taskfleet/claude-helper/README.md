# Claude Agent SDK helper (not admitted)

The Rust attempt owner owns dispatch and durable receipts. This helper owns a
single native SDK query. The same private protocol works for `worker` and
`interactive`; neither role is selectable from a production profile yet.
Legacy Claude launch and transcript reads are unchanged. There is no direct
stream-json fallback.

## Run the offline fixtures

`npm test` here uses no SDK, installed Claude, or network. The Rust
`claude_sdk` nextest fixtures run a separate fake subprocess and exercise the
private dialog and one-use outbox, including dialog-before-ack ordering.

## Qualifying a native tuple

Use a disposable trusted project with the official native subscription
sign-in already present for the Unix user. Prepare a disposable copy of this
directory with `npm ci --ignore-scripts --omit=optional`. The helper checks the
exact SDK entry point and the exact native ELF and Node binaries, not wrappers
or their version output. A test launcher must also verify the helper and its
locked dependency tree before exec, clear the inherited environment (in
particular `NODE_OPTIONS`), and supply only canonical `HOME` and a controlled
`PATH`. Run with bounded time, turns and spend in a disposable project; never
point a smoke at a live Taskfleet attempt or session.

`node helper.mjs /absolute/native/claude status subscription` is the
profile-policy probe. It returns only `present`, `sign-in-required`,
`route-not-enabled`, or `unavailable`, never account details or a login flow.
`status disabled` does not permit the subscription route. A future admitted
profile must explicitly select the route; a successful probe is not permission
to enable either role. `serve subscription` uses the same native identity and
requires it again from the exact process before any input. The `start` frame
from the owner supplies the role, native session, canonical workspace and
model. Any production launcher must supply the role and policy from trusted
configuration, not prompt content or checkout settings.

Do not qualify background work from a successful `result` or an empty native
background-task set. The pinned CLI can still start a main-thread turn from a
task notification after both. The helper keeps the instruction unsettled in
that case; observation of an untagged follow-on result is not proof of queue
drain. Admitting the role requires positive drain evidence (or a qualified
policy that rules those follow-ons out), along with demonstrated permissions,
MCP, questions, interruption, native resume, and the shared owner integration.
