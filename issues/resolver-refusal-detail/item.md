---
created: 2026-12-13
updated: 2026-12-13
type: feature
reporter: conductor
status: open
priority: normal
provenance: chat
source_ref: chat:2026-12-13/refusal-detail
lane: unlaned
---

# Retain the resolver's structured refusal detail on the run

## Description

A host's model resolver (TASKFLEET_MODEL_RESOLVER, 0.27.0) can refuse a launch with {code, message}; run show / run list retain only those two fields, and the run's model field is the last launched pair, not the refused one. A successful later resident round also clears the refusal projection. A host that shows the refusal (which harness/provider/model was refused, where that selection came from, which launch: create, child, retry, resident round N) has to parse the message today. Retain an optional, resolver-supplied structured detail object with the refusal (bounded size, opaque to Taskfleet apart from validation), plus the refused selection Taskfleet passed to the resolver and the launch occurrence, on the node/run; keep a resident's refusal history for the blocked round even after a later successful round; expose it in the run show/list/wait JSON and the envelope snapshots.
