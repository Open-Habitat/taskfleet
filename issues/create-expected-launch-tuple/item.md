---
created: 2026-12-21
updated: 2026-12-21
type: feature
status: testing
priority: normal
reporter: conductor
preparation: ready
---

# Bind conversation create to an expected launch tuple

## Description

Consumer need: Open Habitat's first owner-only harness-conversation trial (its `harness-owner-actions` issue, owner decision 21.12.2026). A consumer currently previews capabilities and then calls create, but nothing binds the profile Taskfleet actually reads at create to what the consumer reviewed: `config.toml` in the account's Taskfleet home can change between preview and create.

Add an optional create-time **expected launch tuple** to the manual conversation create (`run conversation` create path, and any structured create a consumer uses): harness program identity (resolved executable path plus content digest, not a version string), model and provider, profile name, and the ordered consumer extensions/hooks with their digests (and native store path where the route has one). Taskfleet compares it against the candidate it actually selects, refuses a mismatch before launch with a stable, typed refusal naming the differing fields, and records the accepted tuple in the create transaction.

- Bind the tuple to the existing create idempotency key: a replay with the same key and the same tuple returns the original result; the same key with a different tuple is refused as a conflict.
- Enforce the recorded tuple on resume and parked resume: a later launch whose candidate differs is refused, not silently relaunched with new pins.
- Without a tuple, behaviour is unchanged.
- Publish the field in capability discovery so a consumer can detect support, and document it in `docs/RUN-CONVERSATION.md` (JSON envelopes, nulls, refusal codes).

## Acceptance Criteria

- [x] Create with a matching tuple succeeds and records it; mismatch in each field is refused with a typed reason before any launch.
- [x] Same key + same tuple replays; same key + different tuple is a conflict.
- [x] Resume enforces the recorded tuple.
- [x] Capability discovery advertises the field; docs and consumer fixtures updated.
- [x] The tagged conversation smoke (standalone Pi, loopback model) exercises one matching and one mismatching create.
