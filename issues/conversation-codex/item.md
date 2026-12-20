---
created: 2026-12-20
updated: 2026-12-20
type: feature
status: untriaged
priority: normal
provenance: agent
source_ref: taskfleet:01ma90nrmyaygnec0k9wfex4sz/adr-0007:codex
originating_run: 01ma90nrmyaygnec0k9wfex4sz
originating_run_kind: technical-decision
preparation: pending
---

# Qualify the Codex thread adapter for both conversation and worker controls

## Description

ADR 0007 step 3 (proposed; owner approval required). After @conversation-pi use @structured-codex for the single app-server implementation, moving it ahead of Claude on approval. Add interactive thread lifecycle, shared read and role-specific admission, not a second server or SDK. Reconcile the older ordering before scheduling.

Verify sandbox and approval policy before input, typed question and file/command decisions, stale turn refusal, failed completion after acceptance, interrupt and fresh-process resume with no duplicate history. Test interactive-only policy refuses worker creation and automated sends. Require authorized native evidence separately for each enabled role, including ordinary worker reporting independent of turn completion.
