---
created: 2026-12-24
updated: 2026-12-24
type: feature
status: untriaged
priority: normal
provenance: chat
source_ref: taskfleet:01makd1y1epmnnqf7q0q0ammqt/technical-decision:home-upgrade
originating_run: 01makd1y1epmnnqf7q0q0ammqt
originating_run_kind: technical-decision
---

# Preview and complete a home upgrade with the target router

An installer upgrading a dormant home has to guess a path through empty initialization, staged gates and policy probes. If activation dies before callback proof, it cannot establish ownership of the inhibit. A person can be locked out of new launches even though an old worker can still report.

[Accepted ADR 0008](../../docs/decisions/0008-home-upgrade.md) gives this decision to the authenticated target router. The minimum installation carries 0.28.1. No migration, automatic abandonment or selector callback. Do not enable the new edge until qualified.

## Independently testable slices

1. **Ship preview alone** (~350–550 Rust lines + ~300 test lines). Add `run upgrade-home --plan FILE --dry-run --json`; require `--dry-run` in this release and advertise preview only. Share one read-only classifier across all stores. Compare before/after trees including absent home and missing locks; no replay, signals, probes that write, or admission claims. Return stable blockers, required paths and intended action even for a dormant account. Snapshot help and envelopes. This already lets operators find blockers before an outage.
2. **Native publication and retry** (~400–650 lines + ~450 test lines). Add apply for empty, isolated 4 and existing 5, with exact owner marker under admission exclusion, endpoint comparison, immutable pins and no callback. Refuse unsupported apply paths explicitly. Inject failures around each sync, marker and rename; test changed plans, concurrent starts, foreign recovery, missing paths, late records, old reports and a healthy no-write repeat. Keep historical recovery available.
3. **Qualify direct legacy admission** (~100–200 lines + ~350–550 fixture/test lines). Publish 5 with 3 enrolled and no artificial 4. On Linux amd64 and arm64 use released 0.28.1, 0.29.1 and prior 5 writers. Start on populated 3, not just late 3 on 5. Exercise live merge/report, waiting resume, child and same-key retry, interrupted publication and delayed old invocation. Prove original paths and event history, one dispatch, correct new store, foreign work untouched. Include pre-3 and unpartitioned-4 refusals. Publish supported edges and operator recovery in the admission guide only with evidence.

Estimates exclude installer adoption. That client must separately prove retention through pruning, account isolation, launch denial across restart and same-owner retry before deferring a home. No release or installer change is implied by this decision.
