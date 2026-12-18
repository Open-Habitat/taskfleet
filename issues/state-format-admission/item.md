---
created: 2026-12-18
updated: 2026-12-18
type: task
status: untriaged
priority: normal
provenance: chat
source_ref: taskfleet:01ma4hkmbhd55e9fsghgkrd8fb/decision:state-format-admission
originating_run: 01ma4hkmbhd55e9fsghgkrd8fb
originating_run_kind: technical-decision
preparation: pending
---

# Qualify the isolated schema-4 transition for installers

## Description

An installer cannot distinguish a safe store change from an in-place schema bump today. ADR 0006, step 3 after @state-format-routing. Implementation requires maintainer approval.

Ship the 0.29.x maintenance-line transition contract and fixtures in Taskfleet. Publish machine-readable layout, predecessor and continuation support separately from the write schema. Extend the staged gate to survey each store with its own rules, preserving strict legacy flags, receipts, inhibition, recovery and executable retention. Document pin selection, refusal and rollback in docs/UPGRADE-ADMISSION.md. Do not edit downstream repositories.

Test both install orders, later old binaries, empty roots, unpartitioned 0.29.0, waiting residents, failed activation and resume, missing artifacts and incompatible targets. Reproduce unfinished staging separately on 0.28.1; demonstrate proof-based archival versus refusal without loss. Require no signal or activation on refusal. Only enable isolated schema 4 after the cross-version matrix passes.
