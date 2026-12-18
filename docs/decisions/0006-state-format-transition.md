# ADR 0006 — Give incompatible writers different run stores

- **Status:** Accepted 2026-12-18 with a scope constraint (see Owner decision)
- **Date:** 2026-12-18
- **Decider:** Taskfleet product owner
- **Issues:** `state-format-stores`, `state-format-routing`, `state-format-admission`, `state-format-five`

## Context and decision drivers

A worker started yesterday may call a launcher by absolute path. A shell opened
tomorrow may find an old CLI before the bundled one. Both may use the same
Taskfleet home. Replacing a binary, draining today's workers or locking during
activation cannot decide what either command writes tomorrow.

The requirement is **one compatible family of writers per mutable record**.
Keep old work operable and history visible. Do not trade safety for an automatic
upgrade, or require an installer to understand a user's run files. This is a
contract for cooperating binaries, not protection against arbitrary code running
as the owner of the files.

### Evidence from the release tags and working tree

- In `crates/taskfleet-core/src/{schema,projections,reducer}.rs`, 0.28.0 and
  0.28.1 write 3 and read 1–3. The projection readers reject unsupported
  versions. That protects a **read of that projection**, not the whole home.
  Creation stamps manifests and nodes separately; model configuration and
  refusal can restamp an existing manifest. Replay above `applied_seq` can
  write too. A run lock orders writes; it cannot teach a reducer new events.
- 0.29.0 writes 4 in the original layout. Marking direct runs as 3 would let
  a typed rewrite lose `direct_launch` and turn pane-only cleanup into window
  cleanup. The development tree already writes 5, even before the opt-in
  release in [ADR 0005](0005-structured-workers.md). Losing an attempt's
  ownership or send claim can authorize a second dispatch. Changing a profile
  default does not change the reducer's schema constant.
- In both 0.28 tags, `crates/taskfleet/src/run/admission.rs` checks
  `.worker-admission-inhibited` on admission for create (including caller
  creation), reattach and resident resume. Successful synchronous activation
  clears it; failure leaves a recovery obligation. `run merge`, node reports
  and already running supervisors do not all pass through that check. There
  is no mandatory home writer epoch.
- `run/upgrade_survey.rs` and `run/admission.rs::accept` distinguish staging,
  live runs and waiting residents. A declared target must match the gate even
  on an empty home, and every accepted live or waiting manifest and node.
  Refusal precedes stopping waiting supervisors. The tests in
  `crates/taskfleet/tests/upgrade_lock{,_overrides}.rs` exercise inhibition,
  recovery, schema refusal and stale creation proof. None grants future
  write authority. See [upgrade admission](../UPGRADE-ADMISSION.md).

## Considered options

1. **Keep writing the old format.** A bridge could read 3 and 4 but write
   only 3, including on replay. A late 0.28 CLI then works, in-flight runs
   stay put, the bundled pin can advance under same-format checks and rollback
   is cheap. This is the preferred path for genuinely compatible changes.
   Here it would have to disable direct ownership and later structured work
   until *every* coexisting writer preserved both fields and event meaning.
   Shipping a bridge does not replace an old executable. It also cannot undo
   0.29.0 writes. No release date makes that final switch safe.
2. **Versioned stores with a one-way change of destination** (chosen).
   Old programs still reach their original runs, not new-format ones. The
   bundled client needs routing and the installer needs a qualified transition.
   Existing work finishes in place; rollback retains the newer writer. This
   costs more than a bridge but does not depend on retiring every old CLI.
3. **Raise a durable epoch in place.** If every writer checked it under lock
   before any effect, a later old CLI would refuse. An installer could drain
   or transfer ownership, advance the epoch and pin a new writer. Rollback
   would need an epoch-aware reader and writer, not a lower number. Neither
   0.28 tag implements that protocol. Repurposing the inhibit marker would
   strand resumes while leaving other writes possible. A new epoch can govern
   future participants, not bootstrap this transition.

## Decision outcome

Keep one logical home selected by `TASKFLEET_HOME`. Change the destination of
**new runs**, never the format of a live run. The old `runs/` and `.creating/`
remain where they are. Give 4 and 5 separate private stores, for example
`formats/4/records/<id>` and `formats/5/records/<id>`, with their own staging,
control files, abandonment records and locks. Use a layout that is not itself
an old-style home. Never point `runs/` or an inherited home variable at the
new store. Reject aliasing and symlink traversal. Include store identity in
runtime sockets, manager units, tmux servers and session paths.

The migration is explicit and one-way: activation selects the new create
policy; no bulk rewrite, dual write, move or automatic promotion on read.
An old CLI started later may still create legacy work. It cannot see new runs
and must never be the client chosen to manage them. A newer client reads all
supported stores, including legacy work created **after** activation. There is
no final scan after which it can forget the old store.

### Ownership and continuity

- Bind the store before staging. Resolve full IDs across stores, fail on
  duplicates, and refuse ambiguous prefixes, names or current-worktree matches.
  A resident name is not cross-version authority: an old creator cannot see a
  new name. Require full IDs on routed control paths. Keep one history and
  wait view; expose unavailable stores rather than reporting an empty list.
- Route every mutation to the original format's writer, including replay,
  repair, parent events, callbacks, merge recovery and teardown. Use a tested
  format-specific implementation or a retained verified executable, never the
  newest reducer with a lower version label. Keep children with their parent.
  Running, awaiting-input, merging and waiting resident runs retain their
  worktrees, sessions and launch paths. Missing writer or uncertain ownership
  blocks the operation. Pin worker commands, hooks and services; a bare CLI
  selected from an older PATH is not a fallback.
- Keep a compatible coordination boundary. In `src/idempotency.rs` under the
  CLI crate, both 0.28 tags and 0.29.0 reject JSON reservations whose
  `schema_version` is not 1. Use the existing per-key lock and atomic reserve
  with a distinct reservation version for isolated work, binding store and ID
  before effects. Old retries must refuse before reclaim; new retries follow
  earlier reservations, including unpublished ones. Prove this in both create
  modes. Never mint a fresh key to work around an uncertain result.
- Stores do not isolate Git. Preserve source-ref compare-and-swap and shared
  repository serialization. Require distinct branches, worktrees and native
  sessions; reject conflicting ownership before launch or removal. Never
  infer ownership from a short handle. Share only coordination formats tested
  in both directions. Keep incompatible configuration out of legacy profiles.

**Existing unpartitioned 4 is a separate case.** A 0.29.0 installation and
0.28.x already target the same paths. No successor can make those two old
executables safe together. Do not admit that pair or infer a legacy writer
family from the highest file version. Keep an existing 0.29.0-only home on
its original 4 writer for old work, isolated from 0.28; mixed, unknown or
unisolatable origins require reconciliation, not automatic conversion.
Development homes with unpartitioned 5 are not production predecessors.

## Release and adoption sequence

1. **0.29.x maintenance line, based on 0.29.0, not schema-5 main.** Build
   `state-format-stores` then `state-format-routing` behind disabled activation.
   Keep the shared-home pin on 0.28.x until the next step. Do not pin 0.29.0
   as an intermediate. Preserve the existing single-format gate.
2. **First qualified 0.29.x patch (target 0.29.1)** — `state-format-admission`.
   Ship isolated 4 and legacy continuation together. Qualify 0.28.0 and 0.28.1
   → this patch with real predecessor executables. Use the staged, store-aware
   gate for personal activation, not an old gate told the target is 3. Survey
   each store against its own continuation writer under admission exclusion;
   keep strict same-store schema checks, durable inhibition, receipts and
   recovery. Retain the old executables. The bundled pin may now advance **only**
   with a client that selects the qualified router even with a personal CLI
   earlier on PATH and replaces fixed-path reads with store-aware reads.
3. **0.30.0** — `state-format-five`. Require the qualified 0.29.x predecessor.
   Port the router before shipping the existing 5 writer. New runs go to
   isolated 5; late 0.29.x still creates in isolated 4. Qualify 3, 4 and 5
   together, including pending starts, descendant ownership and teardown.
   Only then allow ADR 0005 step 6 with its separate opt-in and smoke gates.
   No automatic 3 → 5 shortcut.

An unfinished create is **not** a schema exception. On 0.28.1 inspect the
reported creation IDs. Let live creation finish. Only an explicit
`--abandon-stale-creations` under the owning gate with successful lock, lease,
PID, socket and post-move checks may archive proven abandoned work. Preserve
Git resources and reservations. Unverifiable evidence still stops activation;
never delete staging, clear a marker or drop a target check to get past it.

### What the fleet operator can verify

Publish a versioned transition contract alongside `version --json` evidence.
Keep `data.state_schema_version` as the native write schema; readable schemas
are not writer compatibility. Identify the layout, new-run destination,
continuation writers, required retained executables and exact supported
predecessor policies. Supply a tested mapping for old artifacts without this
metadata. These are proposed capabilities, not present-day permissions.

At initial activation and continuation verify the original authenticated
predecessor and successor artifacts and digests, not the current selector.
Unchanged bytes or a verified same-layout, compatible same-schema replacement
need no new drain. Removing a bundled writer adds none, but cannot remove a
required continuation path. For a changed layout or schema require the exact
qualified edge, routing guarantees and retention through rollback. First
addition without a known policy, unsupported pairs, missing proof or a changed
plan stop before activation. Do not run personal binaries with elevated
privileges or substitute an account inventory for that proof. The per-home
Taskfleet gate handles local blockers; it is not a global installation lock.

## Consequences and confirmation

Before first new-format use, revert the create policy after reconciling any
interrupted activation. Afterwards roll back features for **new** work (in
particular select terminal transport), retaining a router and matching writers
for every extant store. A previous bundle without that support is not a safe
rollback. Preserve history indefinitely; no reverse migration or implicit
cleanup. The cost is maintaining old writer paths and a combined read view.

Qualify each edge in disposable homes in both personal/bundled install orders.
Start the old executable again after activation and after a simulated restart.
Race same-key creates, interrupt publication, replay a model refusal, resume a
resident, complete a merge and attempt foreign cleanup. Check actual dispatch
counts, projection versions, event meaning, Git refs and untouched foreign
panes, not just exit codes. Include empty homes, failed activation and resume,
missing writers, lost structured owners and rollback after the first write.
No edge is supported until those tests pass.

## Owner decision (2026-12-18)

Accepted for its central property: no migration. Existing runs finish where they are; new runs go to a store of their own format. The product owner does not want the upgrade made into a large project. Implement the lightest version that keeps incompatible writers apart and lets installations upgrade without manual steps: reuse existing locks, admission and tests where they already cover a case, and add cross-version proof only for the paths that would otherwise let two formats write the same record. The issue texts below are the full list of concerns, not a mandate to build every matrix they mention; record anything consciously left out as a Decision for later review.

