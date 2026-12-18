# Fleet activation and worker admission

`taskfleet run upgrade-lock -- <trusted executable> [args...]` takes the exclusive
worker-admission lock, checks existing runs, persists
`$TASKFLEET_HOME/.worker-admission-inhibited` (including directory fsync), and
only then starts the activation. A successful synchronous exit clears the
marker; an error, timeout, or hard-killed Taskfleet process leaves it in place.
New `run create`, `run reattach`, and a `run message` that resumes a resident
refuse admission while the marker exists, even after the flock is released. Do not delete or rename the marker manually.
Use the same state root and a Taskfleet release that understands the marker for
**every** creator: older binaries cannot enforce this fence.

The activation executable is trusted: exit zero must mean *all* writes to the
installation have completed, including any background subprocesses, and no
writer can start later. Taskfleet cannot prove this from a PID: a descendant
can call `setsid()`, close its inherited flock FD, and continue writing after
its parent exits. The lock is not process-tree containment. A nonzero exit
also leaves admission inhibited, even if the installation looks unchanged.
Keep activation synchronous; no detached installers or post-exit writes.

## Activating isolated schema 4 on Linux

`version --json` exposes `data.state_transition`: contract version, supported
activation policy (`isolated-4`), its new-run destination, writer for each
store, and the qualified predecessor releases, layout and platforms. These
fields are capabilities. `data.state_transition.active_policy` instead describes
this logical home's selected isolated policy, or is `null` before selection.
Its `legacy_writer` is `unqualified` or `retained-predecessor` (enrolled, not
necessarily reachable). `data.state_schema_version` is still the executable's
native write schema; `data.supported_state_schemas` is read support, not write
permission.

### First install or empty home

Run the authenticated router as the home owner with the canonical logical home:

```sh
TASKFLEET_HOME="$canonical_home" "$staged_router" run init-isolated --json
```

This mode is qualified on the platforms in
`data.state_transition.empty_home_init_platforms` (Linux). It takes the same
exclusive admission lock as `upgrade-lock`. The home may be absent; its parent
directory must be accessible for syncing the home entry. A legacy run,
staging entry, key reservation or lease, archival evidence, or unrelated
inhibit marker stops initialization. Inspect the evidence and use
the staged gate for a legacy home; do not remove files to make it look empty.
The command runs no activation program and needs no legacy executable. It
publishes the new layout as one durable decision. On success, check
`data.state_transition.active_policy` before selecting the router for the home.
A `version` read reports the selected layout, not whether admission is still inhibited;
use successful initialization, not the version read alone, to confirm readiness.

Repeat the same command after interruption. It rechecks emptiness if the layout
was not published, or finishes its own interrupted publication without changing
the selected policy. `data.recovered` and `data.already_initialized`
distinguish recovery from a repeat after success. An invalid layout in `formats/`
blocks admission rather than falling back to `runs/`; do not clear its marker
or repair it by rerunning the staged gate.

A personal legacy binary started later may still create in `runs/`. The router
keeps those runs visible (`run list` and `run show` warn about the unqualified
writer) but refuses their mutations and keyed retries with
`legacy_writer_unqualified`. Native creates still use `formats/4/records/`.
Enroll an authenticated 0.28.x continuation using the staged gate below before
managing legacy work through the router; enrollment does not move either store.
With no legacy records or staging evidence, a later same-policy `upgrade-lock`
can survey and activate the native store without enrolling any legacy writer.
Recover it with the usual `--recover --confirm-quiescent`, still without
predecessor flags. If an unknown writer or released 0.29.0 creates unpartitioned
records later, neither activation mode qualifies them. Reconcile that origin
rather than presenting a 0.28.x executable as its writer.

### Staged upgrade with a retained predecessor

The pre-contract mapping is exact: authenticated 0.28.0 and 0.28.1 artifacts
write schema 3 in `runs/` and use `.creating/` for staging. The released 0.29.0
also uses those paths but writes schema 4; do not install it as an intermediate
or let it use the same home as 0.28.x. Do not infer the origin from the newest
file, from PATH, or from the version string of unauthenticated bytes. Unknown
origins, mixed writers, and platforms not listed in the contract are not
qualified for this transition. Existing unpartitioned schema-4 installations
keep their single-store policy.

For the first activation the installer must authenticate both artifacts and
bind the plan to their absolute versioned paths and digests before touching
the selector. Run the **staged successor**, as the home owner, with the
canonical logical home and the original predecessor executable kept at its
canonical absolute path:

```sh
TASKFLEET_HOME="$canonical_home" "$staged_router" run upgrade-lock --json \
  --legacy-predecessor "$retained_predecessor" --predecessor-sha256 "$verified_sha256" \
  -- "$synchronous_activation" [args...]
```

The gate checks the retained executable against the supplied digest and exact
predecessor policy. Use the same command to enroll a legacy writer after
empty-home initialization; in that case the gate surveys both stores and
updates only the legacy writer decision. The installer remains responsible for authenticating all
artifacts, including any additional executable paths embedded in live
launchers. The gate checks those paths for executable bytes before and after
activation; it cannot protect an already-running callback if the activation
program replaces those bytes even temporarily. It surveys legacy runs with schema 3 rules (settled 1–3
history is readable) and, when already provisioned, the isolated store with
schema 4 rules. Neither live nor waiting runs cross writer families:
`--allow-live-runs --target-state-schema 4` explicitly accepts live runs only
at their **own** store's write schema, not by accepting schema 3 as the new
native target. Waiting legacy supervisors keep their owning executables;
native waiting supervisors stop and restart on their next round. The gate
refuses duplicate ownership, incompatible projections, and undecidable
staging before running activation. It publishes the private continuation
record under the inhibit marker, before invoking the selector change. There
is no run migration, replay to a new format, or move of legacy data to the
isolated store. The existing single-store flags and checks are unchanged
when there is no partition or partition request.

Pin all client invocations to the verified router, even if a personal CLI is
earlier on PATH. Do not select the successor for this home before the staged
gate commits the layout. Replace fixed-path reads with `run list`, `run show`,
`run wait` and `event tail`; use full IDs for routed controls. The predecessor
may still start and create under `runs/`; it cannot see isolated records in
`formats/4/records/`, and a fresh router invocation still sees both. Keep all
launcher paths at their original authenticated bytes; in particular, the
retained predecessor is required as long as legacy can be used, even if the
store is momentarily empty. A missing retained writer does not hide history,
but blocks legacy mutation and further staged activation. Do not point
`TASKFLEET_HOME` at a physical store or symlink stores together.

Treat a failed activation as inhibited, not rolled back. Recover with the
staged router and the same authenticated plan (repeat the predecessor flags
for an interrupted first activation). Restore missing or changed executable
paths to the original authenticated bytes; recovery checks the digests
recorded before activation, not fresh baselines. Do not remove the policy or
marker. The partitioned marker deliberately refuses recovery by a 0.28.x
binary, which cannot survey the isolated store.
Verified unchanged or compatible same-policy replacements do not require a
new format transition. To roll back the feature after provisioning, retain a
compatible router, its continuation executable, and every live launcher;
select the terminal/Workmux launch policy for new workers if necessary. A
0.28.x-only bundle cannot manage isolated runs. Do not move them to `runs/`
or use the old single-store gate to authorize rollback.

## Residents waiting between rounds in a single-store upgrade

A named resident (`run create --resident`) whose worker has reported its round
with `node round-report` and exited (`round_state: waiting` or `dormant` on
`run show`, `worker_running: false`) does not block activation, and needs no
flag. No process of such a run runs Taskfleet code except its supervisor,
which only waits for idle expiry. The gate stops that supervisor with SIGTERM,
its graceful exit, before persisting the inhibit marker: it finishes its
current tick, records `supervisor.exited`, and removes its pid file. It never
ends the run or touches the worktree. The gate holds the resident's operation
lock through the activation so no `run land` or idle expiry acts on it
meanwhile, and a `run message` resume holds the admission gate shared, so it
cannot start a worker during the activation (it fails with `admission_busy`
or `upgrade_inhibited` and can be retried). The resident's worktree, branch,
round marker, Pi message adapter and Pi session under `.creating` are left
exactly as they were.

The next `run message` resumes the same native session with whatever release
is then installed: it generates the next attempt's launcher (and Claude hooks)
from the new executable and starts a supervisor from it. `run merge` and
`run reattach` also start a supervisor; until one of them runs, idle expiry
does not act on the resident.

The gate stops the old supervisor rather than leaving it running because it
would otherwise adjudicate the resident's next round with the old reducer
beside the new CLI, which is exactly the mixed fleet `--allow-live-runs`
guards with the state schema. The supervisor itself would survive the binary
swap: it keeps its mapped image and starts no Taskfleet executable while the
resident waits.

The JSON envelope lists them in `data.waiting_residents[]` (`run_id`,
`state_schemas`, `supervisor_pid`, `supervisor_stopped`). They are not an
override: `data.quiescent` stays true and no receipt is written for them. A
resident still in its round (no report yet, or reported but its worker has
not exited), one whose operation lock is held by a land or expiry in
progress, or one whose live supervisor's start identity cannot be verified
against its pid record still refuses as a live run. When the operator
declares `--target-state-schema`, a waiting resident whose manifest or node
is at another schema refuses `upgrade_state_schema_incompatible`. Every such
refusal is decided before any supervisor is stopped. If a supervisor does not
exit within 30 seconds the gate refuses `upgrade_supervisor_stop_timeout`
with admission unchanged; the error's `details.stopped_supervisor_run_ids`
names the residents whose supervisors were already stopped, which resume the
same way. A failed activation carries the same field.

## Operator overrides

By default activation requires a quiescent state root. Two separate flags let
an operator accept exactly one kind of non-quiescence each. New admissions stay
excluded throughout in every case: the gate is held exclusively and the
inhibit marker is persisted before anything is moved or activated. A refused
override changes nothing, not even the marker.

For a partitioned home, the gate applies the overrides below per physical
store as described above; receipts and inhibition remain in the logical
home. Native staged creations archive under `formats/4/abandoned/<id>/`.

**`--allow-live-runs --target-state-schema <N>`** activates while runs are live,
awaiting input, or mid-merge. Their supervisors and workers keep running the
old executable image (Linux and macOS keep a replaced binary's image mapped),
so the only thing the old processes and the new CLI share is the on-disk run
state, versioned by the state schema (`taskfleet version --json` reports it as
`data.state_schema_version`). The rule: `<N>` is the target release's state
schema, read from the *staged* binary, and it must equal the gate binary's own
schema and every manifest and node schema of every accepted run. Otherwise the
gate refuses with `upgrade_state_schema_incompatible`; settle those runs and
upgrade quiescently. A release that changes the on-disk format so an older
reducer or a newer CLI would misread it must bump the state schema. Schema
equality is a release discipline, not a field-level proof: projections are
typed and rewritten whole, so an older supervisor that rewrites a node drops
any optional field a newer release added within the same schema. Releases up
to 0.17.3 did add such fields (0.17.3 added the kernel start identities of
agent and merge-driver PIDs), so a run accepted across such a boundary falls
back to the older behaviour for those fields until it settles. A run whose
supervisor pid record is unreadable cannot be classified and refuses
`upgrade_state_unverifiable` even with the flag.

Accepted runs keep calling the executable path that created them: their
worker launchers and Claude hooks embed it, for example a versioned
`.../taskfleet/v0.17.1/taskfleet`. The activation must therefore leave each
such predecessor executable in place, or replace it in place, until those
runs settle (for Homebrew, avoid the automatic cleanup of the old keg, for
example with `HOMEBREW_NO_INSTALL_CLEANUP=1`). The gate reads those paths from
each accepted run's `candidate-launch-*.sh` and reports
`data.predecessor_executables[]` (`path`, `run_ids`,
`present_after_activation`), with a warning for any path missing after
activation.

**`--abandon-stale-creations`** handles an unpublished `.creating/runs/<id>`
left by a creator that was killed before publication. Such a creation counts
as abandoned only when nothing that could still write it is alive: the
exclusive admission gate is held (every participating creator holds it shared
until publication), its staging `.lock` is free, its keyed materializer lease,
if any, is released, no recorded supervisor, agent, or handshaked worker pid is
live, and no `.creating/message-<id>-<attempt>.sock` still accepts connections.
Any probe that cannot decide refuses `upgrade_state_unverifiable`; a probe that
finds a live writer refuses `upgrade_creation_live`. Nothing is deleted: the
staging tree moves to `abandoned-creations/<id>/run` with its
`.creating` control files (`message-<id>*`, `round-<id>-*.reported`) beside it
and an `abandoned.json` that records
the evidence and the original paths; restore it by renaming back while no
Taskfleet process uses the state root. The creation's git worktree and branch,
if the materializer got that far, are left untouched. A worker launcher that
`workmux add` started can outlive its killed creator and holds no lease. Its
handshake fails closed once the staging path is gone, and the gate re-probes
the moved tree right after the rename, so a handshake that landed in between
is caught: the tree is renamed back and the gate refuses
`upgrade_creation_live` with admission still inhibited. Direct launch also
retains its Git intent, pane and release records when moved aside. A keyed
retry checks both locations; abandonment does not authorize dispatching a
replacement worker. An unrecognized `.creating` entry is never treated as a
creation and still refuses.

A control file whose run is published (`runs/<id>` exists) belongs to that
run and is never a creation: a live run refuses on its own, and a terminal
run's adapter, socket, or round marker is an inert leftover that neither a
plain gate nor the override touches. Terminal teardown removes them; releases
before that fix could leave them behind. A control file whose run does not
exist, such as a lone round marker, is an unpublished creation like any other
and moves aside only under the override.

Every override that accepted something writes
`upgrade-receipts/<receipt-id>.json` before the activation starts and rewrites
its `outcome` afterwards (`completed`, `failed`, `timeout`, ...). The JSON
envelope carries `data.quiescent` (false when anything was overridden),
`data.accepted_live_runs[]` (`run_id`, `reasons`, `state_schemas`,
`executables`),
`data.abandoned_creations[]` (`creation_id`, `moved_to`, `moved`, `evidence`),
`data.receipt`, and `data.recovered`. A failed or timed-out activation keeps
the marker, and its error carries `error.details.receipt`,
`accepted_live_runs`, and `abandoned_creations`. The overrides also apply
under `--recover`.

## Recovery after timeout, crash, or failure

1. Inspect the activation's logs and installation, identify **all** writers
   from the prior invocation, and ensure they have stopped or completed.
   Do not infer this solely from the immediate child PID, a process group, or
   the absence of a lock holder. If this cannot be established, leave
   admission inhibited and escalate rather than clearing the marker.
2. Choose a trusted synchronous reconciliation executable that verifies and
   repairs/rolls back the installation. Its exit zero must assert that the
   installation is consistent and no prior or new activation writer can
   mutate it after exit. A failed or timed-out reconciliation keeps the marker.
3. Run `taskfleet run upgrade-lock --recover --confirm-quiescent -- <executable> [args...]`.
   This holds the exclusive lock throughout and checks run quiescence before
   executing. `--confirm-quiescent` is the operator's attestation for step 1;
   Taskfleet cannot verify detached descendants automatically. Recovery does
   not run without an existing valid marker. If the marker is a symlink or
   has unexpected contents, stop and investigate the state-root integrity.

On a clean upgrade there is no manual approval or recovery step. A recovery
that exits zero prematurely would reopen admission unsafely; use a checker
specific to the activation, not `/bin/true` in production.
