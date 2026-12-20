---
created: 2026-12-20
updated: 2026-12-20
type: feature
status: testing
priority: normal
provenance: agent
source_ref: taskfleet:01ma90nrmyaygnec0k9wfex4sz/adr-0007:claude
originating_run: 01ma90nrmyaygnec0k9wfex4sz
originating_run_kind: technical-decision
preparation: ready
---

# Use a pinned Claude Agent SDK permission helper in both roles

## Description

ADR 0007 step 4 (proposed; owner approval required). After @conversation-codex replace, rather than implement alongside, the direct stream-json scope of @structured-claude. Reconcile that ticket before scheduling. Pin the helper runtime, SDK and native Claude Code executable. Require a reviewed native auth route for SDK use; never relay subscription credentials.

Prove the permission callback and trusted settings cover required actions before work. Reject bypass, missing proof and stale or changed approval details. Exercise typed questions, denial followed by a successful result, hooks, MCP, background drain, interrupt and session resume. Preserve old Claude reads. Gate each role on bounded authorized native proof with no direct fallback.

## Decisions

### 2026-12-20T10:20:43Z · @agent

Both roles stay disabled. Bounded signed-in trials on the pinned Linux tuple verified the same-process mode/hook gate, callback denial followed by a successful result, a typed question, a trusted MCP call, and a fresh-process resume of the same workspace/session. An interrupt at a pending dialog did not yield positive settlement within its bounded test. A background task emitted an empty task set after the first result and then triggered another untagged turn. The helper does not infer settlement from either fact. Before admission, prove native queue drain and interruption, integrate the profile probe and launcher with the shared conversation owner, and repeat authorized role-specific qualification. Existing Claude paths are unchanged.
