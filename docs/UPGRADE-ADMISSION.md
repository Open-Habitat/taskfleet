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

## Preview and apply an installer plan on Linux

```sh
TASKFLEET_HOME="$canonical_home" "$target" run upgrade-home --plan "$plan" --dry-run --json
TASKFLEET_HOME="$canonical_home" "$target" run upgrade-home --plan "$plan" --json
```

Preview checks the installer’s authenticated v1 plan and the existing stores
without creating a home, lock or log, replaying events, or stopping workers.
Run both calls as the bound non-root account. The installer must authenticate the target and the
artifact inventory, establish the source writer and mount identity, and exclude
incompatible writers; run schemas alone do not prove origin. The plan is
strict JSON: `version: 1`, a 32-digit lowercase hex `operation`, integer
`uid`, absolute `home`, lowercase `target_sha256`, `artifacts` (absolute
`path`, lowercase `sha256`, `version`), and `source` (an inventory path or
`null` on first install). Digests have 64 hex digits. Keep the plan and all
verified artifacts unchanged for the operation.

Only apply with `data.state: "done"` admits the home. Apply publishes the
schema-5 policy without moving or rewriting runs. It can select schema 5 on
an empty home, enroll authenticated 0.28.1 directly from unpartitioned schema
3 without creating a schema-4 store, or upgrade an isolated-4 home while
retaining its 0.29.1 writer. It can also verify an already-isolated-5 home and
enroll a qualified late schema-3 writer without replacing an existing pin.
Unpartitioned schema 4 (0.29.0) or 5 and active pre-3 work are refused.
Keep all `data.required` paths, links and targets across preview and every
attempt; no reply is permission to prune. An installer must keep its own
durable entry guard closed until it receives `done` and retain the same plan
bytes, operation ID and executable bytes for retry.

If interrupted, or if the reply is lost, repeat apply with that same plan.
`busy` is retryable. While `error.details.inhibited` is true, starts, reattach
and resident resume are blocked, but existing workers still report and merge
and waiting residents keep their session. Do not generate another operation or
delete the marker.

| Refusal | What to do |
| --- | --- |
| `busy`, `io_uncertain` | Resolve any I/O fault, then repeat. |
| `unfinished_create` | Let the creator finish, or repeat its create with the same key. If it was killed, run the **original** release's `run upgrade-lock --abandon-stale-creations --json -- /bin/true`, adding its live-run flags if work is running. Then repeat. |
| `continuity_missing` | Restore the named paths to their original bytes, then repeat. |
| `unknown_state`: no admission lock | Run the original release's `run upgrade-lock --json -- /bin/true`, then repeat. |
| `unknown_state`, `unsupported_origin` | Inspect the named runs and paths with the original writer. Settle the work or keep the home on its original installation. |
| `plan_changed` | Restore the exact plan bytes and target that started the operation. |
| `foreign_inhibit` | Finish with the gate and evidence that wrote the marker. Neither this command nor an older gate can clear the other's marker. |

A refusal at the unchanged source clears this command's own fence, so the
original writer can settle the work. Uncertain reads, I/O faults and missing
artifacts keep it. After publication the fence stays until the home verifies;
if its evidence cannot be restored, preserve it for operator reconciliation.
Archives made by `--abandon-stale-creations` are kept and do not block a later
upgrade. A key whose creator was killed stays with its original writer.

These edges were exercised with the published 0.28.1, 0.29.1, 0.33.0 and
0.34.0 Linux binaries, on amd64 natively and on arm64 under full-system
emulation (an emulated CPU with a real arm64 kernel and ext4): SIGKILL around
every sync, rename, mkdir and marker change; two installers at once; a live
worker that merges and a waiting resident that resumes, both across a killed
apply; and keyed retries. The user manager, tmux and agent harness were
stand-ins. Live work from 0.30.0 to 0.32.0 is admitted because its state and
policy formats are the same, not because it was exercised. Physical power loss and native arm64 hardware were not tested. The
same tests run with `cargo test --release -p taskfleet --test upgrade_home --
--include-ignored`, with `strace` installed and
`TASKFLEET_TEST_UPGRADE_RELEASES` naming a directory that holds
`<version>/taskfleet` for each release.

## Activating isolated schema 5 on Linux

`version --json` exposes `data.state_transition`: the supported activation
policy (`isolated-5`), its new-run destination, writer for each store, and the
qualified predecessor releases, layout and platforms. `active_policy` describes
what this home actually selected: `isolated-4` before the staged transition,
`isolated-5` after publication, or `null` in standalone mode. Its writer fields
report enrollment, not whether the retained artifact is currently reachable.
`data.state_schema_version` is the executable's native write schema; readable
schemas do not confer write authority.

| Physical records directory | Writer after activation |
| --- | --- |
| `runs/` | The enrolled 0.28.0 or 0.28.1 writer (schema 3); older settled history stays readable. |
| `formats/4/records/` | The original, retained 0.29.1 (schema 4), if the predecessor store exists. |
| `formats/5/records/` | 0.30's native writer (schema 5). |

0.29.1 still selects schema 4 when invoked directly on a transitioned home.
0.28.x still selects `runs/`. Both can start after activation without writing
schema-5 records. Shared reservation locks and distinct reservation versions
keep a keyed retry with its first writer, even before publication. The router
requires full IDs for forwarded mutations and dispatches to the retained bytes,
not to a binary found on PATH. An unavailable writer still permits inspection;
its mutations refuse rather than falling back to the native reducer.

Before selecting this router, switch clients from fixed `runs/` reads to
`run list`, `run show`, `run wait`, and `event tail`. For archived and live Pi
files, use the [transcript locators](RUN-TRANSCRIPTS.md) in the read views. Pin the router explicitly,
even with a personal CLI earlier on PATH. Always select the canonical logical
home with `TASKFLEET_HOME`, never the physical store or a symlink alias.

### First install or empty home

Run the authenticated router as the home owner:

```sh
TASKFLEET_HOME="$canonical_home" "$staged_router" run init-isolated --json
```

This mode is supported on `empty_home_init_platforms` (Linux). It takes the
same exclusive admission lock as `upgrade-lock`. An absent home is fine; a run,
staging entry, reservation, archival evidence, or unrelated inhibit marker is
not. It publishes the schema-5 store without installing or enrolling any older
writer. An existing `isolated-4` home instead requires the staged transition,
even if it has no runs. A late 0.29.1 without its own provisioned store cannot
use a schema-5-only home. A late 0.28.x can still create in `runs/`; its work
is visible but unqualified. Enroll the authenticated legacy artifact with the
staged gate below before managing it through the router.

Repeat `init-isolated` after interruption. It either rechecks emptiness or
finishes publication of the same complete policy. `data.recovered` and
`data.already_initialized` distinguish recovery from a repeat after success.
An incomplete or invalid `formats/` tree refuses rather than falling back to
`runs/`. A version read reports policy, not admission readiness: check that
initialization or activation actually succeeded before selecting the router.

### Staged 0.29.1 → 0.30 upgrade

For this historical gate the supported edge is from authenticated **0.29.1
with an active isolated-4 policy**. This command does not offer a direct
0.28.x → 0.30 transition. The published 0.29.0
wrote schema 4 in `runs/`, not `formats/4/records/`; its unpartitioned state
is not an eligible origin. Development homes with unpartitioned 5 are also not
eligible. Keep standalone mode to a single compatible writer family; the
original single-store gate is not an authorization to mix releases or bypass
either isolated activation path. macOS isolated activation is not qualified.

Authenticate both artifacts and bind the install plan to their absolute,
versioned paths and digests before touching the selector. Run the **staged
successor**, as the home owner, with the original 0.29.1 kept at its canonical
path:

```sh
TASKFLEET_HOME="$canonical_home" "$staged_router" run upgrade-lock --json \
  --legacy-predecessor "$retained_0291" --predecessor-sha256 "$verified_sha256" \
  -- "$synchronous_activation" [args...]
```

The gate verifies the retained 0.29.1 and its active layout. It keeps schema 4's
policy intact and uses its legacy enrollment. If the isolated-4 home already
has unqualified work in `runs/`, enroll its authenticated legacy writer with
the 0.29.1 gate **before** the transition. If unqualified work arrives only
after schema 5 is active, repeat the staged command with an authenticated
0.28.0/0.28.1 executable and its digest. Do not enroll a different legacy pin
with the older gate after that. Neither enrollment grants authority to a
0.29.0 executable that used `runs/`. Without staged or published legacy
records, no new enrollment is needed. Retain every enrolled writer even if
its store is momentarily empty.

The gate surveys each store against its owning schema. Waiting predecessor
residents keep their existing supervisors; waiting native supervisors stop and
restart on their next round. `--allow-live-runs --target-state-schema 5` permits
classifiable live runs only at their own store's write schema, not by accepting
4 as the new native target. Unknown ownership, conflicting projections, and
ambiguous staging refuse before signalling or running activation. Settle
unfinished predecessor creates with their owning gate before attempting this
upgrade. `--abandon-stale-creations` on this line archives only provably stale
native staging. Published structured records still block admission even with
overrides: the current fixture cannot certify terminal settlement or teardown.

The gate publishes only the new destination and writer pins under durable
inhibition, then invokes the selector change. No existing records are moved
or replayed into the new format. The installer must preserve authenticated
bytes at retained writer paths and at all still-live launcher paths, including
during the activation program. The before/after checks cannot guard against
replacing one of those executables temporarily.

A failed activation is inhibited, not rolled back. Recover with the staged
router and the original plan (`--recover --confirm-quiescent`; repeat the
predecessor flags if the policy was not published). Restore altered or missing
writer/launcher artifacts to their original bytes before recovery. Both older
gates honor the inhibit marker but cannot recover a schema-5 activation.
Likewise, finish any interrupted 0.29.1 activation with its original gate and
plan before attempting this transition. Do not remove the marker or policy
to make a different gate accept the home.

To roll back the feature after publication, select terminal transport for new
workers while retaining a schema-5-capable router, its continuation writers
and live launchers. A bundle pinned back to 0.29.1 alone cannot manage schema-5
work. Neither rollback nor recovery moves records to a different store.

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

The next `run message` resumes the same native session through its owning
writer (the newly installed release only for its native store): it generates the next attempt's launcher (and Claude hooks)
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
home. Native staged creations archive under `formats/5/abandoned/<id>/`.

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

State schema 5 includes structured attempt ownership. No production profile
selects it. The internal Linux test fixture requires systemd 254 or later,
cgroup v2, and an explicit `TASKFLEET_TEST_STRUCTURED_HOME` matching a
disposable, canonical `TASKFLEET_HOME`; do not create fixtures in an
installation's state home.
The gate refuses published structured records even with `--allow-live-runs`:
terminal PIDs cannot establish containment, and the fixture cannot settle or
tear down a run. Existing terminal state schemas remain readable; the retained schema-4 writer
never takes ownership of schema 5.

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

**`--abandon-stale-creations`** handles an unpublished creation left by a
killed creator under `.creating/runs/` in standalone mode, or under
`formats/5/.stage/records/` in a partitioned home. Such a creation counts
as abandoned only when nothing that could still write it is alive: the
exclusive admission gate is held (every participating creator holds it shared
until publication), its staging `.lock` is free, its keyed materializer lease,
if any, is released, no recorded supervisor, agent, or handshaked worker pid is
live, and no staged `message-<id>-<attempt>.sock` still accepts connections.
Any probe that cannot decide refuses `upgrade_state_unverifiable`; a probe that
finds a live writer refuses `upgrade_creation_live`. Nothing is deleted: the
staging tree becomes `run/` inside its archive (`abandoned-creations/<id>/`
for standalone mode), with its control files and an `abandoned.json` recording
the evidence and original paths beside it. Restore it by renaming back while no
Taskfleet process uses the state root. The creation's git worktree and branch,
if the materializer got that far, are left untouched. A worker launcher that
`workmux add` started can outlive its killed creator and holds no lease. Its
handshake fails closed once the staging path is gone, and the gate re-probes
the moved tree right after the rename, so a handshake that landed in between
is caught: the tree is renamed back and the gate refuses
`upgrade_creation_live` with admission still inhibited. Direct launch also
retains its Git intent, pane and release records when moved aside. A keyed
retry checks both locations; abandonment does not authorize dispatching a
replacement worker. Structured staging with a launch intent or unapplied event
tail also refuses; a prepared attempt with no request can be archived without
granted launch authority. An unrecognized staging entry is never treated
as a creation and still refuses.

A control file whose run is published in the same store belongs to that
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
