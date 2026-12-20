# Result: isolated schema 5

The staged Linux gate accepts the published 0.29.1 only when it already owns an
active `isolated-4` home. It adds `formats/5` under the logical admission lock
and durable inhibition, leaving the schema-4 policy and existing run files in
place. Schema-3 and schema-4 callers continue to create in their own stores.
The router reads all stores and sends controls and keyed retries to the original
writer by full ID or reservation version. Live transcript paths stay relative
to the logical home, and partitioned read views expose `run_root` for archive
paths. An empty home can initialize straight to schema 5 without a predecessor.
The operator contract and rollback limits
are in [Upgrade admission](../../docs/UPGRADE-ADMISSION.md).

The focused fixtures use published 0.28.1 and 0.29.1: verify late writers and
byte preservation, prove older binaries cannot recover a failed schema-5
activation, and race both keyed create modes on the 4→5 boundary. The caller
fixture also kills a create in each store before publication and checks that
retries recover the same worktree in the owning store. The same-format structured fixture checks that a pending
structured start in schema 5 blocks activation even with both overrides.

## Decisions for later review

- **No migration, no 3→5 upgrade shortcut.** Existing isolated 4 must use the
  staged edge even if empty; unpartitioned 0.29.0 and development schema 5 are
  not predecessors. Keep the standalone single-format mode, per the parent's
  decision, without claiming it is safe for mixed writers. Do not select the
  successor as a shared-home router before successful admission. Isolation
  remains unqualified on macOS.
- **Retain writers, not translated records.** Reuse the logical admission and
  key locks, the published schema-4 policy, and the per-store runtime and Git
  ownership checks. Only the native gate archives stale native creations;
  settle foreign staging with its owning release first. A schema-5-only first
  install does not manufacture a schema-4 store or require a 0.29.1 binary.
- **No process/transport matrix for every older release.** Reuse the existing
  single-format resident resume, merge, override, supervisor, and structured
  owner tests. Two actual predecessor binaries cover the boundaries where a
  record could have two writers or a key could dispatch twice. No production
  structured profile is enabled; containment by itself does not qualify
  dispatch, settlement, or teardown. No consumer repository or installer was
  modified.
