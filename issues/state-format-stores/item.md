---
created: 2026-12-18
updated: 2026-12-18
type: task
status: untriaged
priority: normal
provenance: chat
source_ref: taskfleet:01ma4hkmbhd55e9fsghgkrd8fb/decision:state-format-stores
originating_run: 01ma4hkmbhd55e9fsghgkrd8fb
originating_run_kind: technical-decision
preparation: pending
---

# Isolate incompatible run stores under one Taskfleet home

## Description

A schema-3 CLI restarted after activation must not reach direct-launch ownership data. ADR 0006, step 1 (0.29.x maintenance line); implementation requires maintainer approval.

Keep the original store intact. Bind each new run to an immutable store before staging. Separate schema-4 paths, leases, staging, abandoned attempts, sockets, manager units, tmux and session resources from legacy paths, including explicit home overrides. Reject aliases, unknown formats and ambiguous ownership before effects. Keep legacy reducers and replay at their original write semantics; no implicit upgrade on model selection or recovery.

Prove with both 0.28 tags that a later create, repair, resume, report and teardown cannot touch isolated evidence. Exercise crash boundaries, mixed projections and a pre-existing unpartitioned 0.29.0 home. Keep activation disabled until routing and admission are qualified.
