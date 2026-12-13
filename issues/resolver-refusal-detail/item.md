---
created: 2026-12-13
updated: 2026-12-13
type: feature
reporter: conductor
status: done
priority: normal
provenance: chat
source_ref: chat:2026-12-13/refusal-detail
lane: unlaned
closed: 2026-12-13
---

# Retain the resolver's structured refusal detail on the run

## Description

A host's model resolver (TASKFLEET_MODEL_RESOLVER, 0.27.0) can refuse a launch with {code, message}; run show / run list retain only those two fields, and the run's model field is the last launched pair, not the refused one. A successful later resident round also clears the refusal projection. A host that shows the refusal (which harness/provider/model was refused, where that selection came from, which launch: create, child, retry, resident round N) has to parse the message today. Retain an optional, resolver-supplied structured detail object with the refusal (bounded size, opaque to Taskfleet apart from validation), plus the refused selection Taskfleet passed to the resolver and the launch occurrence, on the node/run; keep a resident's refusal history for the blocked round even after a later successful round; expose it in the run show/list/wait JSON and the envelope snapshots.

## Resolution

### 2026-12-13T08:58:32Z · @issuectl

##### Result

`run show`, `run list`, and `run wait` JSON retain optional resolver detail along with the refused request's harness, profile, explicit model arguments, launch kind and occurrence, and event timestamp. The last launched model remains separate. Two-field resolver replies and their error envelopes still work as before. Invalid detail inside a valid reply is logged and discarded without changing the refusal or starting a worker.

##### Decisions for later review

- Keep the latest policy refusal for each of the last eight blocked resident resume rounds. It remains visible after a successful launch; earlier refusals remain in the event log. Scope the history to refusals the resolver actually returned, not temporary execution or protocol errors.
- Cap `detail` at 16 KiB and 32 object/array levels. The depth cap leaves space for the event and projection wrappers, so accepted detail remains readable after persistence and replay.
- Retain the explicit model flags from the refused request, not the executable or general argv. Record the profile's selection layer separately; provider, model provenance and eligible alternatives can come from the resolver's opaque object.
- Advance stored state to schema 3: schema 2 readers reject unknown fields inside the refusal record, so mixed writers must not share live runs across this upgrade. Existing records remain readable in the new version.

##### Review and verification

Independent review and assessment confirmed the need to leave depth headroom and to clarify that retry and resume can reuse previously approved model arguments. Both are addressed; no follow-up issues were filed. Tests exercise create, child, retry, resident history after a successful later launch, legacy replies, invalid detail, and the depth boundary. The release gate's first run found three schema-version snapshots in the core reducer suite; those were regenerated and inspected. No production runners or installed tools were changed.

The full local release validation passed on `4cfdb745` (1,445 tests passed; one skipped). The issue is fixed; its closing status is `done` because the tracker reserves `fixed` for bugs and this issue is a feature.
