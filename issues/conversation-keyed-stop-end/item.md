---
created: 2026-12-21
updated: 2026-12-21
type: feature
status: testing
priority: normal
preparation: ready
---

# Keyed, receipt-backed Stop and End for conversations

## Description

A consumer such as Open Habitat sends every owner action with a stable operation key so a lost response can be recovered without a second dispatch. In 0.30.0, create, send and typed reply accept keys, but Stop (`run interrupt --target`) and End (`run cancel --target`) reject `--idempotency-key`; End's `--settlement-key` conflicts with `--target`. Revision fencing prevents a second dispatch from a stale target but gives no receipt for the first operation after a lost response.

Expected: `run interrupt --target … --idempotency-key K` and `run cancel --target … --idempotency-key K` record a durable receipt; a retry with the same key and target returns the original outcome; the same key with a different target or action is refused. Maintainer-side decision (conductor, 21.12.2026): keep the keyed contract rather than accept revision-only fencing with unknown outcomes.
