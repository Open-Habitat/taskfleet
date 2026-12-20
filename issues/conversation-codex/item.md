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
preparation: ready
---

# Qualify the Codex thread adapter for both conversation and worker controls

## Description

ADR 0007 step 3, accepted on December 20, 2026: after @conversation-pi and before @conversation-claude, extend the single app-server implementation from @structured-codex. Use the existing conversation owner, shared private read and role-specific admission, not a second server or SDK. Habitat Settings owns official native sign-in; Taskfleet reports only per-profile status.

Verify sandbox and approval policy before input, typed question and file/command decisions, stale turn refusal, failed completion after acceptance, interrupt and fresh-process resume with no duplicate history. Test interactive-only policy refuses worker creation and automated sends. Require authorized native evidence separately for each enabled role, including ordinary worker reporting independent of turn completion.
