---
created: 2026-12-20
updated: 2026-12-20
type: feature
status: untriaged
priority: normal
provenance: agent
source_ref: taskfleet:01ma90nrmyaygnec0k9wfex4sz/adr-0007:pi
originating_run: 01ma90nrmyaygnec0k9wfex4sz
originating_run_kind: technical-decision
preparation: pending
---

# Run person-driven Pi conversations through the structured worker adapter

## Description

ADR 0007 step 2 (proposed; owner approval required). After @conversation-state, @state-format-five and @structured-pi-release, open an opt-in interactive conversation in the existing workspace without a worker prompt. Reuse Pi RPC and the private outbox. Publish versioned capability and policy discovery, the private snapshot/follow read for both roles and typed, revision-bound controls. No credential handling.

Test two tabs racing send, reply and stop, lost acknowledgement, settlement across several turns, parked resume, policy revocation and explicit end without report or git effects. Supply consumer fixtures for reconnect, gaps, final entry replacement, legacy reads and visibility refusal. Prove a bounded authorized real conversation survives browser disconnect and restart with one history; keep unsupported provider routes off.
