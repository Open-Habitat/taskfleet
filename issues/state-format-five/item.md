---
created: 2026-12-18
updated: 2026-12-18
type: task
status: untriaged
priority: normal
provenance: chat
source_ref: taskfleet:01ma4hkmbhd55e9fsghgkrd8fb/decision:state-format-five
originating_run: 01ma4hkmbhd55e9fsghgkrd8fb
originating_run_kind: technical-decision
preparation: pending
---

# Qualify isolated schema 5 before enabling structured workers

## Description

Schema-4 writers cannot adjudicate structured attempt ownership. ADR 0006, step 4 after @state-format-admission and before activating @structured-pi-release. Implementation requires maintainer approval.

Port the store contract to the 0.30 line. Add a separate schema-5 destination, keep existing terminal runs in their stores and qualify the 0.29.x to 0.30 transition. Include pending starts, invocation identity, descendants, outstanding delivery and teardown in admission; unknown ownership must refuse even with overrides. Publish the exact supported pair and rollback limits.

Run the three-generation matrix with a late schema-3 CLI and a schema-4 CLI, old terminal and resident work, lost owner, stale callbacks, mixed attempts and rollback to terminal for new work. Assert no duplicate dispatch, no older reducer or cleanup on structured records and no evidence loss. This does not replace ADR 0005 adapter or real smoke gates.
