---
created: 2026-12-20
updated: 2026-12-20
type: feature
status: untriaged
priority: normal
provenance: agent
source_ref: taskfleet:01ma90nrmyaygnec0k9wfex4sz/adr-0007:acp
originating_run: 01ma90nrmyaygnec0k9wfex4sz
originating_run_kind: technical-decision
preparation: pending
---

# Drive Antigravity ACP and adopt existing native session bindings

## Description

ADR 0007 step 5 (proposed; owner approval required). After @conversation-claude add one pinned agy ACP adapter for both lifecycles. Keep personal sign-in restricted to private owner-driven use. Refuse automated messages, workers and shared use without separate deployment and auth clearance. Do not collect credentials or expose a model proxy.

Test ordered chunks and partial tool updates, missing or changed permission details, once/deny mapping, cancellation and lost prompt result. Provide idempotent exclusive adoption of a drained binding; test concurrent import, crash before switch, same-profile session/load after restart and missing history without session/new. Supply consumer fixtures and require authorized signed-in proof before Habitat cutover. Exercise worker reports offline; leave worker activation blocked without separate policy and native evidence.
