# crates/taskfleet

This crate is the whole product surface: the `taskfleet` binary, its JSON
contracts, the supervisors, and the bundled skills that other agents run. Two
things are at stake in every change here. The CLI output is a contract that
skills and other agents parse, so a changed field or message is a public
change even when it looks cosmetic. And the code touches things on the
developer's machine that are precious and outside the repository: installed
skill directories, the tmux server the user works in, git worktrees, and the
run state under `~/.taskfleet`. Most of what follows exists to keep those two
facts in view.

The module headers (`//!`) are thorough and current. Read the header of any
module before changing it; this file only holds what the headers and the root
`AGENTS.md` do not say. The CLI conventions themselves are the
`/ai-first-cli-canon` skill (the `§` numbers in code comments refer to it).

## One binary, one home

Every hidden re-entry (detached supervision, reattach, doctor fixes, the
worker shim) goes through `src/self_exec.rs`, which starts `current_exe()`.
Looking the product name up on `PATH` could land on a different installed
version, and a run that mixes binaries cannot enforce newer invariants such as
evidence capture. `src/home.rs` is the only reader of the public `TASKFLEET_*`
inputs (`TASKFLEET_HOME`, `TASKFLEET_PROFILE`, `TASKFLEET_HARNESS`,
`TASKFLEET_LOG`) and the only chooser of the repository config file, and
it freezes its answers for the process so a command cannot switch state roots
midway. Help output does not touch the filesystem, so `--help` works with no
home and no config.

ADR 0002 (`docs/decisions/0002-taskfleet-identity.md` in history) made the
identity single: no second home, config file, resolver,
state mover, or transition warning for any earlier name. This is enforced
mechanically. `scripts/check-canonical-identity.sh` fails the gate on any
tracked path or text that mentions the retired name, comments and test
fixtures included.

## Skills: catalog, installer, and the pi record

A bundled skill is `skills/<name>/SKILL.template.md`, rendered by `build.rs`
with the crate version and embedded with `include_str!`. Three places name the
catalog by hand and none of them notices the others: the `SKILLS` constant in
`src/skill.rs` (a template that is not listed there never ships), the `vec!`
literal in `tests/skill.rs::skill_list_json_pins_catalog_shape` (pinned on
purpose so a silent addition or removal fails a test), and the skill-list
snapshots. Adding or removing a skill means touching all three; the snapshot
loop below catches only the third.

`skill list --output json` describes the install contract (layouts, flags,
no-clobber default), and the same test pins it. The parts worth knowing before
editing the installer: a plain install targets Claude, pi, and Codex together;
Claude and pi get byte-identical skill trees while Codex gets one
self-contained prompt with any companion files inlined; nothing is overwritten
without `--force`; and `--target` is an isolated base that never touches
Taskfleet's own state. `--dest` survives only for one named skill on one
runtime.

The pi mirror is the delicate part. Its directory carries no ownership marker,
so the only proof that Taskfleet wrote a file there is the out-of-band record
at `<home>/state/pi-installed-skills.json`, a flat per-file map of hashes
(schema v3; older nested records are upgraded on read, and a record newer than
v3 or corrupt fails the install closed rather than being replaced by an empty
one, because that would erase tracking for every mirror at once). Everything
that deletes in the pi tree follows from that: a file is removed only when its
bytes still hash to the record, a user-edited copy is dropped from tracking
and left alone, and a hand-authored pi skill was never recorded so is never
touched. `doctor` reports pi drift but offers no automatic fix, because the
fix command reinstalls to all runtimes with `--force` and would overwrite a
deliberately newer or edited Claude copy. The record's read-modify-write is
unlocked, like the Claude and Codex markers, so two installs at once can lose
each other's additions. The mechanics are in `src/skill.rs` around
`cmd_install` and in `src/doctor/checks/skill.rs`; `git log` on those files
carries the rest of the reasoning.

Repository work leaves the developer's installed skills alone (root
`AGENTS.md`), and the tests honour that by pointing `HOME` and
`TASKFLEET_HOME` at temp dirs. A test that installs to a real home would edit
the user's tools.

## Tests: snapshots, spawn hygiene, end to end

Many integration tests lock the envelope shapes, help text, and skill catalog
with `insta`. Any change to the CLI surface, including an edited error message
or a workspace version bump, leaves `.snap.new` files after
`cargo test -p taskfleet`. Accept and re-run:

```bash
find crates/taskfleet/tests/snapshots -name "*.new" -exec sh -c 'mv "$1" "${1%.new}"' _ {} \;
cargo test -p taskfleet
```

Expect two or three rounds, because settling one snapshot exposes the next.
Read each accepted diff: the snapshot is the contract, and a blanket accept
can bless a dropped field or a schema-version bump that no test would then
catch (`tests/envelope_snapshots.rs` asserts a few invariants structurally as
a backstop, not a substitute). Five snapshots bake in the literal crate
version, so a version bump stales them like any other surface change;
`scripts/check-version-snapshots.sh` exists because that once surfaced only
on `main` after a tag. The release bump hook regenerates those five fixtures
using stable's real Cargo in its own checkout: an ambient offload wrapper can
drop `INSTA_UPDATE` and leave regenerated files in a remote sandbox, which
broke the 0.17.1 bump. Keep its isolated
protocol fixture's lookup-only rustup stub aligned with that tool selection.
The release gate also refuses to run with any `.snap.new` left in the tree.

Tests that exercise the real `run create` path spawn a real supervisor. On
Linux, `common::configure_linux_units` provides an explicit user-manager stub
and disposable runtime directory (automatically used by `NativeSpawnTools`);
other platforms retain the native double-fork/setsid path. Neither path makes
the supervisor a waitable child of the test process. The `TestHome` fixture in `tests/common/mod.rs`
reaps by the pid files under its own home on drop; a production-path test
that uses a bare `TempDir` instead leaks a supervisor. `NativeSpawnTools`
uses real Git in a disposable repository with a fake `tmux` and `workmux`
launcher, and strips `TMUX` so a test that forgets to declare `--headless`
or `--tmux-session` fails deterministically instead of landing in the
developer's real session. Everything else (materializer, generated launchers,
PID handshake, publication, supervisor) is production code. After a test run,
a surviving `taskfleet supervise` process from `target/debug` is a
missing-fixture bug; scope any `pgrep` to that path, since the same pattern
matches supervisors from every repository on the machine.

Linux production lifetime requires a user manager, not detachment. The real
bounded service-parent restart smoke is `scripts/linux-lifetime-smoke.py`;
`docs/LINUX-LIFETIME.md` distinguishes that evidence from the bare-CI stub.
The Taskfleet tmux client uses `-N` so a disappearing manager-owned server can
never be silently recreated in the caller's cgroup.

`tests/e2e_spinoff.rs` drives complete headless spinoffs (create, live stub
worker, `run merge` in real disposable Git worktrees, roll-up, teardown, and
`run merge` recovery of a failed run) and asserts the lifecycle events they
must emit, so a change to the lifecycle shows up there first. For a check
against a real pi, `scripts/native-spawn-smoke.sh` runs a bounded prompt from
a built `target/release/taskfleet` inside a disposable home, repository, and
private tmux server, and fails if anything outside that sandbox changed. An
improvised live smoke from an issue prompt has none of that containment and
runs a real agent against the real checkout and tmux server.

The home upgrade is tested against published binaries, because the promise is
about writers this source tree no longer contains. Those tests in
`tests/upgrade_home/publication.rs` are `#[ignore]`d, since the gate cannot
assume old releases or `strace`. A change to `src/run/upgrade_home*`,
`src/store.rs`, the admission gate, or reservations runs them explicitly;
`docs/UPGRADE-ADMISSION.md` has the command. The gate alone proves only the
synthetic cases.

## Worker launch: profiles, launchers, evidence

Executable profiles live only in the user's `config.toml`; the repository's
`.taskfleet.toml` may choose profile names but is parsed through a
selection-only schema that rejects any argv, adapter path, or residency. The
reason is that a cloned repository must not be able to make `run create`
execute a command of its choosing on the user's machine. Selection precedence,
the `[profiles.<name>]` schema, and the legacy `--harness` alias are documented
in `src/config/mod.rs` and `src/harness/profile.rs`. Two properties are easy
to break from a distance: fallback between candidates is decided once at
create time from static eligibility (missing executable, autonomous harness
support, telemetry support), so a launch or runtime failure never advances to
the next candidate; and a retry regenerates its launcher from the recorded
`manifest.agent_selection`, never from current config, so a run reproduces
its own launch and a retry is never a way to move a run to another profile.
Autonomous runs accept pi with the `worker-v1` telemetry adapter
(`contracts/worker-telemetry-v1/`) or Claude without telemetry. Explicit
interactive runs accept pi or Claude. Claude's headless launcher adds `--print`
and archives only its final pane and terminal report, not a Pi transcript.
New Claude launchers also own `--session-id` and invocation-local `--settings`
hooks (`src/claude_hooks.rs`, `docs/CLAUDE-PROMPT-SIGNALS.md`). Native permission
notifications feed awaiting-input without ordinary telemetry; bare idle is ignored
because background-shell waits need not require a human. No pane inference or
permission decision is involved. Tool progress clears legacy hook-owned idle input,
not parallel permission prompts; only main turn boundaries clear the latter.
Mixed/manual requests remain explicitly resolved. Missing hooks are unknown,
not health; parents can use `run wait --check-in 30m` (outcome check-in, exit 4).

Worker telemetry is advisory. Its samples are replaceable projections that
can never report, change status, select a retry, satisfy a wait, prove a merge
or landing, classify an outcome, authorize cleanup, or delete work; corrupt,
missing, or stale telemetry stays a localized warning and is never turned into
failure, retry, or completion, and nothing repairs canonical state from it.
The production pi adapter is a separately owned package. This repository
tests its side of the boundary only through the published v1 contract and its
`conformance.json` traces: the test fake submits caller-supplied bytes to the
public `node telemetry update` endpoint and contains no pi hooks, timers, or
adapter code, so a passing suite is no claim about real pi hooks. Rolling back
a telemetry profile means selecting another one and letting existing runs
finish; nothing edits run projections or telemetry samples, and taskfleet
never installs or edits global pi extensions.

Launch is native code in `src/run/spawn.rs`. The opt-in `src/run/direct.rs`
path must record the Git intent before checkout creation and the exact pane
before releasing the launcher. An unpublished direct attempt with a durable
intent blocks same-key replacement. Keep its Git and launcher evidence; a
failure or a missing handshake is not evidence that the worker never started.
Direct teardown can remove the recorded pane, never infer that a same-named
window or a companion shell belongs to it. The generated launcher publishes
its own PID through the hidden `worker-handshake` command immediately before
it `exec`s the recorded candidate, so the recorded PID is the agent's without
any process-name or process-tree inference, and autonomous candidates are
wrapped in the hidden `run-worker` shim that records the true exit status as
a `worker.exited` fact. This is the "told, not guessed" model of ADR 0001; a
proposal to recover a worker's identity from names, trees, or timestamps is a
step back toward what that ADR removed.

Every pi launcher also owns its session: it assigns the UUID, writes the
native session header into a private run-bound directory under the state root
(`.creating/pi-sessions/<run-id>/`, outside the run's staging directory), and
starts pi with
`--session <path>`. That is why a profile whose argv contains session
selection flags is rejected rather than overridden, and why evidence can be
exact instead of "the newest session file". On the terminal transition
`supervise::evidence` archives the transcript, a resume copy, the final pane
history, and the terminal report before any cleanup. Transcript or archive-write
failures are durable `worker.evidence.failed` facts that veto cleanup and retry with backoff to protect the resumable source.
Pane capture is bounded and best-effort: failures are cached per attempt and
recorded durably, and the archive contains an unavailable-pane diagnostic so a
vanished pane cannot block Git cleanup. These diagnostics grant no teardown
authority; the existing outcome and Git preservation checks still decide it.
The original transcript is never rewritten. A named resident round (ADR
0003, `src/run/resume.rs`) is the one launch that reuses a session: its
launcher reopens the recorded Pi transcript with `--session` (the handshake
verifies the file instead of writing a header, and the header's original cwd
stays the evidence identity) or resumes the recorded Claude id with
`--resume`, and it starts in the existing worktree with `tmux respawn-pane` or
`new-window`, never `workmux add`. Reaching into pi's session store
by mtime or newest file, or into a harness process manager, was considered and
rejected (root `AGENTS.md`, homebase ADR 0011).

## Sessions and retention

`[tmux]` in the user's `config.toml` opts autonomous workers into a named
persistent session with bounded inert displays for completed runs; the fields
and their validation are in `src/config/mod.rs`, and an explicit
`--tmux-session` or `--headless` on `run create` always wins. Without the
section, workers take the historical foreground placement and immediate
cleanup.

The retention code in `src/session.rs` is deliberately paranoid about
identity: it records the exact socket, server PID, window, and pane at create
time and rechecks all of them, plus its own option markers, before it removes
anything. Names carry no authority. A window-name prefix match once found the
user's own pane, and the same session hosts the user's real shells. So the
rules that look excessive (remove only the owned pane, close the workmux
companion shell only when it is provably untouched, leave a modified or shared
window alone, keep the last pane as an inert anchor rather than killing the
session) each protect something the user was using. `session maintain`
applies the TTL and count bounds from a timer; it scans state without `$TMUX`
or a repository cwd, rechecks every identity under the run's exclusive lock
(taken without waiting, so a busy run is left for the next pass), and
never starts a tmux server or removes archives or git-preserved work. Homebase
owns the timer unit. A unit that binds to the shared tmux server with
`Requires=` or `PartOf=` would let maintenance start or restart the user's
server, which is the one thing the command itself refuses to do.

## Caller-owned force discard

`run discard <full-id> --force --reason ... --settlement-key ...` is a
separate, destructive operator action for a failed/cancelled single-node caller
run. A Failed run can record a sticky Discard intent after terminalization;
a Cancelled run, or a Failed run whose Cancel intent preceded an unrelated
failure report, reuses that existing Cancel intent and original key without
replacing it. The new `run/caller_discard.rs` path holds the recorded writer
inode under an exclusive lease, verifies Pi history (including the event-log
proof that no Pi was ever reserved), source Git identity and source-relative
retained work, then writes a target/OID-pinned audit receipt *before* Git-only
force removal. It repeats checks between worktree and branch removal; a
partial result is retried with the same key and reason, never retargeted.
Supervisor cleanup only acknowledges verified absence under the lease; it
never performs the caller's discard. The host's gate-held Pi launch remains a
separate integration requirement; CLI intent/lease alone does not launch Pi.

## Worker prompt context and ownership discovery

Every materialized prompt gets a preamble from
`harness::prompt::worker_prompt_preamble`. It is the right place for worker
policy because it is the only text that knows the exact run id and reaches
workers launched from a custom `--task` or `--prompt-file`, which no bundled
skill does. Today it carries the closing identity, the decision path, and
the issue-filing
boundary (worker-filed issues go through `issuectl intake file`, are born
unlaned, and carry machine-visible `ai-review` provenance), plus, for pi
research workers only, the translation shim for Claude-flavoured briefs and
the literal `run merge` close; the full text is
in `src/harness/prompt.rs`. issuectl remains the only writer of issue storage.
The decision path and the "who pushes" sentence are written from the run's
declared decider. By default a parent answers `node ask` and pushes after the
landing. `run create --no-parent` (`manifest.no_parent`) declares that nobody
does: the worker is told that the brief and repository policy decide, that an
undecidable security or authority question ends in a `success: false` report,
and that the landing stays local, and `node ask` refuses with `no_parent`. The
decider is told by the creator and never inferred from absent parent or
creator ids, because a conductor that answers questions may record none of
them (`TASKFLEET_CREATOR_SESSION` is Pi-only and a main checkout has no
creating run); guessing "no parent" from those nulls would tell its workers
that nobody answers.
A caller's `--prompt-file` is copied to `<run-dir>/prompt.md` so the preamble
can be prepended without mutating the caller's file.

A worker branch name contains a short display fragment of the run id, not the
id. A legacy fragment can be an ambiguous prefix, a new one may not resolve at
all, and neither sorts chronologically, so nothing should pass a fragment as a
run-id argument. Generated prompts carry the full id, and `run show --current`
(`src/run/ownership.rs`) resolves the owning run from the durable node
projection whose recorded worktree path is the current worktree root, with
the branch as corroboration; it fails closed on anything ambiguous because a
guessed owner would merge or discard the wrong work.

## Inspection surfaces

`config path` and `config show` are read-only and documented in
`src/config/mod.rs` and `src/config/show.rs`. The one design point to
preserve: `config show` parses the file tolerantly and separately from the
strict execution loader, so an invalid value stays visible and individually
validated even when an environment variable shadows it, while `run create`
still refuses it. Secret redaction is wired but inert until a key is marked
secret.

`doctor` runs its checks in a fixed order with `binary.commit` first. A build
commit that differs from the checkout's `HEAD` is a warning, since released
binaries and branch work differ legitimately, and `doctor` never manages the
installed binary. The `--fix` subset is Claude skill-drift reinstalls and
removal of dead supervisor PID files older than 24 hours. Pi and Codex drift
get no fix of their own, for the reasons above, though the reinstall a Claude
fix runs (`skill install <name> --force`) still writes every runtime.
