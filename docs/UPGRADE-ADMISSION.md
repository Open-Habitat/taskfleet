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

## Partitioned run stores (not yet qualified for activation)

The 0.29.x router understands a partitioned home, but this implementation does
not provision one or change an installation's deployment policy. Do not use
this build as a shared-home upgrade from 0.28.x. An already-partitioned home
refuses the single-store `upgrade-lock`: surveying just one side cannot
qualify an install or a rollback. A malformed or partially provisioned
partition never falls back to writing schema 4 under `runs/`.

The public home stays the same. Legacy records remain in `runs/`; isolated
schema-4 records live in `formats/4/records/`. Read clients must use the CLI
rather than glob a physical directory. `run list` and `run wait` combine the
stores; routed controls use full run IDs. If a legacy writer is unavailable,
reads are still possible, but legacy mutations refuse instead of replaying
with the schema-4 reducer. The admission step must authenticate and retain
the original executables; path selection on its own is not upgrade admission.

## Residents waiting between rounds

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
