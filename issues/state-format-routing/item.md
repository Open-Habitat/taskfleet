---
created: 2026-12-18
updated: 2026-12-18
type: task
status: untriaged
priority: normal
provenance: chat
source_ref: taskfleet:01ma4hkmbhd55e9fsghgkrd8fb/decision:state-format-routing
originating_run: 01ma4hkmbhd55e9fsghgkrd8fb
originating_run_kind: technical-decision
preparation: pending
---

# Route commands and keyed retries to the original run store

## Description

Splitting storage alone hides history and can launch the same request twice. ADR 0006, step 2 after @state-format-stores. Implementation requires maintainer approval.

Expose one read inventory and resolve full IDs, prefixes, current checkout, resident names and parent edges across stores without guessing. Route all mutations including repair, hooks, retry, land, merge and cleanup to the owning writer. Bind generated commands and services to a verified executable and stable home. Preserve source CAS, checkout and session exclusivity. Document consumer changes for direct file readers.

Use the existing per-key lock and a reservation version older clients reject before reclaim. Race both create modes against both 0.28 tags, kill before publication and retry through changed PATH. Assert one dispatch, no foreign cleanup, intact history, explicit ambiguity and no fallback when an owner is missing. Test a resident round and a child spawned across activation.
