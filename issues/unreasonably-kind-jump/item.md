---
created: 2026-12-08
updated: 2026-12-09
type: feature
status: done
priority: normal
provenance: other
source_ref: taskfleet:01m9bfxvsfgwp18sd9ptfdcbjs/workspace-model-worker-fallback
originating_run: 01m9bfxvsfgwp18sd9ptfdcbjs
originating_run_kind: spinoff
lane: unlaned
preparation: ready
closed: 2026-12-09
---

# Accept a per-run workspace model fallback for workers

## Description

Taskfleet v0.21.0 launches workers from user-owned profiles whose ordered harness candidates supply their own command and arguments. Run creation accepts a profile name but no model fallback. A host that stores a personal default per source workspace cannot apply it to a Pi worker using an ambient profile, including resident helpers. Editing the global Pi settings changes unrelated work and hand-started terminal Pi; rewriting profile commands in the caller loses Taskfleet’s fallback and launch semantics. Add a scoped fallback input applied after candidate selection, only for a compatible candidate that does not select a model, and preserve it across retries and helper launches. An explicit profile model must win, and a missing fallback must leave native defaults alone. Do not infer the fallback from the creating session’s active model.

## Resolution

### 2026-12-09T20:16:40Z · @issuectl

Added run create --model-fallback for Pi and Claude workers. Profile selections take precedence, and retries and resident resumes replay the recorded worker command.
