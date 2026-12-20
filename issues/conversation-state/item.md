---
created: 2026-12-20
updated: 2026-12-20
type: task
status: untriaged
priority: normal
provenance: agent
source_ref: taskfleet:01ma90nrmyaygnec0k9wfex4sz/adr-0007:state
originating_run: 01ma90nrmyaygnec0k9wfex4sz
originating_run_kind: technical-decision
preparation: pending
---

# Fence borrowed workspaces and conversational sessions in format 5

## Description

ADR 0007 step 1 (proposed; owner approval required). A conversation owns a native session but not the directory it works in. Before the first released schema-5 writer, coordinate with @state-format-five to persist only safety facts missing from ADR 0005: conversation purpose, borrowed workspace identity, exclusive native binding across parking, and stale-control fences. No activation here.

Prove replay and admission across a parked run, a replaced directory, competing resumes and stale replies. No worker report, merge, discard or supervisor cleanup can modify a borrowed workspace. Preserve legacy interactive behavior. If a released writer could erase the distinction, defer it to a new isolated format rather than write incompatible 5.
