---
created: 2026-12-24
updated: 2026-12-24
type: feature
status: done
priority: normal
provenance: chat
source_ref: taskfleet:01makd1y1epmnnqf7q0q0ammqt/technical-decision:home-upgrade
originating_run: 01makd1y1epmnnqf7q0q0ammqt
originating_run_kind: technical-decision
closed: 2026-12-24
closed_by: worker
---

# Preview and complete a home upgrade with the target router

An installer upgrading a dormant home has to guess a path through empty initialization, staged gates and policy probes. If activation dies before callback proof, it cannot establish ownership of the inhibit. A person can be locked out of new launches even though an old worker can still report.

[Accepted ADR 0008](../../docs/decisions/0008-home-upgrade.md) gives this decision to the authenticated target router. The minimum installation carries 0.28.1. No migration, automatic abandonment or selector callback. Do not enable the new edge until qualified.

## Independently testable slices

1. **Ship preview alone** (~350–550 Rust lines + ~300 test lines). Add `run upgrade-home --plan FILE --dry-run --json`; require `--dry-run` in this release and advertise preview only. Share one read-only classifier across all stores. Compare before/after trees including absent home and missing locks; no replay, signals, probes that write, or admission claims. Return stable blockers, required paths and intended action even for a dormant account. Snapshot help and envelopes. This already lets operators find blockers before an outage.
2. **Native publication and retry** (~400–650 lines + ~450 test lines). Add apply for empty, isolated 4 and existing 5, with exact owner marker under admission exclusion, endpoint comparison, immutable pins and no callback. Refuse unsupported apply paths explicitly. Inject failures around each sync, marker and rename; test changed plans, concurrent starts, foreign recovery, missing paths, late records, old reports and a healthy no-write repeat. Keep historical recovery available.
3. **Qualify direct legacy admission** (~100–200 lines + ~350–550 fixture/test lines). Publish 5 with 3 enrolled and no artificial 4. On Linux amd64 and arm64 use released 0.28.1, 0.29.1 and prior 5 writers. Start on populated 3, not just late 3 on 5. Exercise live merge/report, waiting resume, child and same-key retry, interrupted publication and delayed old invocation. Prove original paths and event history, one dispatch, correct new store, foreign work untouched. Include pre-3 and unpartitioned-4 refusals. Publish supported edges and operator recovery in the admission guide only with evidence.

Estimates exclude installer adoption. That client must separately prove retention through pruning, account isolation, launch denial across restart and same-owner retry before deferring a home. No release or installer change is implied by this decision.

## Agent Runs

### 2026-12-24T08:02:43Z · @worker

Run 01makg4jb3fs6qm0k5tvcrxm55 delivers slice 1 only: read-only preview; apply is explicitly refused. Use the existing activation and recovery gates. Preview takes a nonblocking exclusive flock on the existing admission inode (shared would race creators), reads projections under existing shared run locks, and refuses unqualified archives/fixtures rather than attempting to settle them. Slices 2 and 3 remain open: implement durable same-operation publication and retry, then qualify populated direct legacy admission with all requested released versions on native amd64 and emulated arm64, including interruption, concurrent installers, worker completion, resident resume, and replay checks. Archive verification and native marker recovery are not part of this preview.

## Resolution

### 2026-12-24T11:07:46Z · @worker

Slices 2 and 3 are complete. `run upgrade-home` applies and resumes for empty, isolated-4 and isolated-5 homes, and publishes 5 directly over a populated unpartitioned 3 with 0.28.1 enrolled and no schema-4 store.

Proved with the published 0.28.1, 0.29.1, 0.33.0 and 0.34.0 binaries, on amd64 natively and on arm64 under full-system emulation (QEMU TCG, real arm64 kernel, ext4). SIGKILL at 30 (empty), 22 (legacy-3), 24 (isolated-4), 17 (late 3 on 5) and 2 (healthy repeat) distinct points, each followed by the same command until `done`. Live workers merged and waiting residents resumed, also across an apply killed before and after publication. Run counts and event-history prefixes were unchanged, and keys used before the upgrade returned their original run.

Changes made while testing: archives from `--abandon-stale-creations` and keys of killed creators no longer block a home for good. The fence is released for every survey blocker at the unchanged source. Every earlier schema-5 release is accepted, because the projection fields have not changed since 0.30.0.

**Release qualification, native arm64 only:** run the ignored `upgrade_home` tests on real arm64 hardware (`docs/UPGRADE-ADMISSION.md` has the command). Emulation cannot show that machine's memory ordering, its disk's durability across power loss, or a real systemd user manager, tmux and agent harness on arm64. The amd64 tests also use stand-ins for those last three.

Known limit, by ADR 0008: if a machine dies between publication and the reply and leaves a run that cannot be verified, the home stays fenced until an operator restores that evidence. No ordinary sequence reached this in the tests or the two readings.
