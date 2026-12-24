# ADR 0008 — Admit an old home with the target router

**Accepted · 2026-12-24 · `home-upgrade`**

The conductor accepts this design under the product owner's decision of
2026-12-24: upgrade directly to the newest version and let each program
repair its own old state. Acceptance does not qualify an untested edge.

An installer should supply the binaries it can keep, not choose a writer or
reconstruct a failed activation. Give the newest Linux router one operation:
select the destination for new work. Never move, copy, replay, cancel or
relabel a run. Keep [ADR 0006](0006-state-format-transition.md)'s writer
isolation; **replace its mandatory intermediate 4 for a verified 3-only home**
only after qualifying the new edge. Until then use the [existing gates](../UPGRADE-ADMISSION.md).

## Installer contract

Run the authenticated target as the bound account, with `TASKFLEET_HOME` set
to the canonical logical home. No root, download, PATH lookup, selector edit
or activation program. Use the same immutable input on both calls and retries:

```sh
"$target" run upgrade-home --plan "$plan" --dry-run --json
"$target" run upgrade-home --plan "$plan" --json
```

`--plan` is an absolute path to strict JSON. Required fields: `version: 1`,
`operation` (fresh 32 lowercase hex digits from the installer's durable
journal), `uid` (integer), `home` (absolute), `target_sha256`, `artifacts`
(array of `{path, sha256, version}` for the independently authenticated source
and all retained executables), `source` (source path or null for first install).
The installer verifies the account's mounted filesystem and directory identity
before each call and at launch, pins that exact home in every managed entry
point and rejects overrides. A missing mount is not an empty home. Do not
activate the target as an unrestricted standalone writer on other homes.
Digests are 64 lowercase hex digits. Reject duplicate keys, conflicting paths,
unknown fields, mismatched account, home or running bytes. The installer
attests writer origin and excludes incompatible writers; an inventory is not
proof by itself. Taskfleet checks that evidence against layout, embedded pins,
actual executable bytes and supported release metadata. Prefer the committed
pin, then the matching source, otherwise require one unambiguous candidate.
Never trust a home-selected executable as its own proof. Retain original
launcher paths, links **and** targets, including older same-format launchers,
through pruning and rollback. Verify each against trusted inventory; missing
coverage blocks, not an invitation to use the newest binary at that path.

Example stdout (exit 0), for a legacy home with one live run:

```json
{"schema_version":1,"data":{"contract":1,"dry_run":true,"operation":"0123456789abcdef0123456789abcdef","state":"ready","before":"legacy-3","after":"isolated-5","would":["enroll-3","publish-5"],"live":1,"waiting":0,"inhibited":false,"required":["/opt/example/old/taskfleet"]},"warnings":[]}
```

`before` is `empty`, `legacy-3`, `isolated-4` or `isolated-5`; `after` is
predicted on preview and verified on apply. `required` lists sorted unique
absolute continuation and launcher paths to preserve. Apply returns the same
fields with the verified set, not the preview cache. Keep the union across
attempts, including paths needed by future invocations of retained writers;
no survey grants pruning permission. `live` excludes `waiting` residents. `inhibited` reports the
observed marker at return. Preview states: `ready`, `resume`, `current`.
Apply always returns `done`, `dry_run:false`, `would:[]`, `inhibited:false`;
a healthy repeat has `before:isolated-5` and makes no writes. Preview actions
in order: any needed `enroll-3`, `retain-4`, `publish-5`, `finish-inhibit`
(the last only for recovery). Only apply `done` admits this home.

Example stderr (exit 2, no stdout):

```json
{"schema_version":1,"error":{"code":"foreign_inhibit","message":"Resume with the original gate and plan","details":{"contract":1,"state":"blocked","inhibited":true,"run_ids":[],"paths":[],"next":"original-owner"}}}
```

Same details for every home refusal; use null for unreadable `inhibited`.
`busy` → `retry`, next `repeat`; `unfinished_create` → `blocked`, `settle`;
`continuity_missing` → `blocked`, `restore`; `unknown_state`, `unsupported_origin`
or `plan_changed` → `blocked`, `inspect`; `io_uncertain` → `retry`, `repeat`
after resolving the I/O fault. Include implicated full IDs and paths, never
worker text. Exit 1 for invalid invocation/input. Unknown contract, outcome,
missing output or nonzero exit never means admitted. On lost output repeat
apply; do not generate a new operation. Additive fields only within v1.

## State table (first applicable refusal wins)

| Observation | Action under exclusive admission |
| --- | --- |
| Foreign, malformed or older inhibit, including interrupted init or external callback | Refuse `foreign_inhibit`. Finish with its original owner and evidence, including proof prior activation descendants stopped. No proof: preserve and escalate. |
| Matching native inhibit | Revalidate owner, endpoints and all stores. At recorded source retry publication; at exact target verify and finish inhibition. Apply the refusal rule below at either endpoint. Neither endpoint: `plan_changed`. |
| Unknown layout, conflicting ownership, duplicate ID, unverifiable work, unsafe staging, missing writer or launcher | Refuse with reason above, including during recovery. Never abandon staging or remove evidence. |
| Absent or proven empty, no predecessor obligations | Publish isolated 5 alone. Empty records alone prove nothing: check reservations, staging, archives and policies. |
| Authenticated unpartitioned 3, even if temporarily empty | Publish 5 with the original 3 pin and null 4. No 4 store or helper. |
| Isolated 4, even empty | Keep 4 and its policy intact. Pin 0.29.1 in 5; inherit its legacy enrollment. If 3 work lacks enrollment in 4, refuse until its owning gate qualifies it; do not leave a second router unable to continue it. |
| Isolated 5 | Verify every store and pin again. Enroll a proven late 3 writer if missing, never replace one. Otherwise no change. |

Require manifest and node schema equal to the owning writer for **all** live,
recoverable and waiting work. Preserve readable settled 1–2 history under the
qualified 3 writer. The installation floor is 0.28.1; keep already qualified
0.28.0 pins, not a new bridge for active pre-3. Let such work finish with its
original writer (resume waiting work there), exclude its return, then
re-survey with a proven 3 origin. For an unfinished create, wait for the
creator or have the operator use the original gate's explicit stale-creation
proof and archival procedure. Never turn that option on in this command.
Unpartitioned 4 (0.29.0), standalone 5 records, mixed or unknown origins and
unsupported structured state need separate native qualification. Keep those
homes on their original isolated installation; never infer origin by maximum
schema or delete a directory to pass.

## Why a native inhibit, not a callback

Preview uses the same classifier without creating even locks, logs or a home.
Use existing shared locks and consistent projection reads without replay;
report busy or uncertainty if a populated snapshot cannot be proved. The
current survey can create lock files, so it is not itself a dry run. Preview
is advisory: the installer rechecks approved scope before applying; apply
reloads under the permanent admission lock, checks every store and refuses
changed prerequisites before mutation. Keep the existing per-run lock order.

For a change, publish one nonempty, versioned `.worker-admission-inhibited`
record under that lock **before** policy publication. Include operation, exact
plan-byte digest, UID, canonical home, target digest and exact prior and intended
policy identities (including absence and pins), plus the verified launcher
paths and digests so retirement during retry cannot hide a dependency.
Use an fsynced private temp,
atomic no-replace publication and directory fsync. No separate owner receipt
or empty-marker interval. Stage the complete policy out of view, sync it,
rename atomically as in `Stores::provision` or `enroll`, sync parents, reload,
verify paths, bytes and routing, then remove only the exact matching marker
and sync the home. Sync newly created ancestors too. On retry sync the observed
endpoint before clearing. A crash before inhibition leaves no policy change;
a lost reply after clear is an ordinary current-home retry. Leftover private
temps are not authority. No subprocess may publish on our behalf.

Avoid a recovery deadlock: reattach itself requires admission. On a new
survey blocker **only at the provably unchanged source**, with matching
owner, intact original routes, no target effects and the installer guard
still closed, sync the source and clear our exact marker under exclusion.
Return the refusal with `inhibited:false`, not success. The original owner
can now settle work before retry. Never undo publication. At target, on
uncertainty or with broken routes keep inhibition; restore the recorded
inputs and retry. If evidence cannot be restored, preserve for operator
reconciliation. There is no timeout takeover.

A lock alone releases on death even between rename and durable publication.
The marker keeps create, reattach and resident resume out across that gap.
Admission waits or returns busy, then refuses while inhibited. Existing
supervisors, reports and merges continue with their original bytes; do not
signal even waiting supervisors. A worker needing a **new** child may need
to retry. After success the selected router creates in 5; late old binaries
still create only in their own stores (0.29.1 refuses a home without 4).
Recheck binding under admission and keep cross-store key reservations,
parent routing and source-ref locks.
If nobody retries, an inhibited home stays closed to starts indefinitely,
not to completion. A fan-out may stall and a waiting resident's normal
idle expiry still runs; inhibition is not a session lease. Before inhibition
or after clear there is no such native fence. The installer must keep its
own durable entry guard until acceptance,
show the exact retry to the operator and affected person, and retain plan
and binaries. Defer one home only with proven old continuity, durable launch
denial and same-owner retry; otherwise keep the installation fenced. Deny
all managed starts there, including old ones. Unmanaged old clients are not
controlled by an installer guard; if their exclusion is required, prove it.
Never start a second switch over an unfinished operation.

## Alternatives and evidence

* **Wrap both old gates.** Works on uninterrupted 3 → 4 → 5, but 0.29.1
  writes its own inhibit before the callback can record ownership. An outer
  receipt cannot distinguish a foreign operation after a crash. Retrofitting
  both gates costs an intermediate executable and two recovery boundaries;
  never guessing leaves the account locked out. Old workers still need pins.
* **Read old stores directly** (chosen) does not mean **write** them with
  today's reducer. A typed rewrite can lose ownership or dispatch fields.
  Embedding frozen old reducers, launchers, replay and teardown would still
  not replace absolute paths in living workers. Keep those writers, skip
  only the one that never owned work. No reverse migration after first use.

With released Linux x86-64 binaries, initialize 5 with 0.34.0, create caller
work with 0.28.1, then enroll it with the 0.34.0 staged live gate. The event
hash stayed unchanged. Retrying the same key through 5 returned the original
ID; a fresh key went to 5. Both original writers merged and reported `done`
without any 4 store. This proves the **endpoint**, not permission to initialize
over populated 3. `store.rs::Stores::prepare` still rejects that edge.
Both releases refused caller creation and generic recovery with an unknown
nonempty JSON inhibit, preserving its bytes. Their recovery hints are not
authority to clear the new marker.

## Deletion budget (production lines, not net savings)

* Taskfleet: share empty checks, survey, pin selection, publication and
  recovery between `init-isolated`, the staged gate and this command
  (~100–180 duplicate lines in `run/admission.rs` and `store.rs`). Drop the
  required intermediate state, not the 4 reader. No public deletion now:
  keep `upgrade-lock` for external activation, receipts, quiescence, stale
  creation handling and historical recovery. No callback in the new path.
* Installer: avoid ~200–250 lines of trial edge routing, staging and callback
  selection. Remove ~350–450 more from the new path
  (home callback/proof file ~240, gate reply parsing, policy probes and
  init/stage/recover branching ~110–210). These are not immediate net
  deletions: retain original recovery tooling for dormant homes indefinitely.
  Keep artifact authentication, account binding, approval, host journal,
  retention, launch guard and installed readback.
