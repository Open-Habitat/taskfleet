# Taskfleet 🎬

[![License: MIT](https://img.shields.io/badge/License-MIT-blue.svg)](LICENSE)

**Rust CLI for orchestrating AI-agent workflows on a developer's machine.**
It spawns one or many coding agents into isolated git worktrees, supervises
them through a file-based event log, and merges their work back, all behind
one canonical command surface.

Worker creation requires `git` and `tmux`. The default launch path also needs
`workmux`; the opt-in direct path does not. Bundled issue workflows use `issuectl`.

## What you get

- **One autonomous agent in a worktree.** `run create --kind spinoff` spawns
  an agent that works in its own git worktree and merges itself back with
  `run merge` when done. Zero manual cleanup. To select Claude Code for a
  headless run, define a **user-owned** profile in `~/.taskfleet/config.toml`:
  `agents = [{ harness = "claude", command = ["claude"] }]`
  under `[profiles.claude]` (with `description`, `capability`, and `residency`),
  then pass `--profile claude --headless`. The launcher adds `--print` and
  records the true exit; only an explicit `run merge` marks success. Choose
  permission flags deliberately in the user profile if unattended tool use
  requires them; never take permission policy from repository config. Claude
  has no `worker-v1` telemetry or Pi transcript: the final pane and terminal
  report are archived under the run's `evidence/<node-id>/`, with a
  `claude-headless.json` capability marker. Failed exits preserve unmerged work.
- **N identical units in parallel.** `--kind fan-out` runs many disjoint
  workers, each in its own worktree, each merging itself back.
- **Research and decision workers.** `--kind research` (multi-source
  investigation into a sourced report) and `--kind technical-decision`
  (drives one architectural decision to an ADR).
- **Experimental caller-owned Git worktree provisioning.** `run create
  --agent-owner caller --kind spinoff --source-repo /absolute/repo
  --source-branch main --title 'Task' --task 'Task' --idempotency-key <stable-key>`
  reserves a single-node run, provisions a Git-only checkout without workmux,
  tmux or an agent, verifies registration, and confirms its supervisor. The
  JSON response includes full run/node IDs and the verified checkout/branch;
  retrying the same key returns the same identities. A crash may instead yield
  `creation_uncertain` with the original run and resource ledger: inspect it,
  never force-prune the checkout. **Not ready for external Pi use:** there is
  no external-writer fence or session binding yet. Merge, cancel, salvage and
  discard refuse caller-owned runs pending the writer-fence implementation.
  The supervisor detaches from the terminal, but not from a caller's systemd
  service cgroup; a daemon integration must arrange independent launch.
- **Interactive mode when you want hands on.** `run create --interactive`
  makes the supervisor wait for your explicit `run merge` or `run cancel`
  instead of finalizing the run itself.
- **Run state on disk.** Every spawn writes an append-only event log plus
  crash-safe projections under `~/.taskfleet/runs/<run-id>/`, so any
  consumer (CLI, scripts, a future UI) reads the same source of truth.
- **Work is never silently lost.** Success has exactly one meaning: the
  worker called `run merge`. On any other outcome (failure, cancel, a worker
  that finished but never merged) the supervisor preserves the branch and
  worktree instead of deleting them, and uncommitted changes block teardown.

The orchestration workflows ship as bundled agent skills: install once with
`taskfleet skill install` and commands like `/worktree-spinoff`,
`/worktree-research`, and `/fan-out` appear in your agent sessions. A default
install targets all supported runtimes: Claude Code (`~/.claude/skills/`),
[pi.dev](https://pi.dev) (`~/.pi/agent/skills/`, invoked as `/skill:<name>`),
and Codex (`~/.codex/prompts/<name>.md`). Select one with `--agent
claude|pi|codex`, or use explicit `--agent all`. `--target <dir>` preserves
those layouts beneath a different base, and `--dry-run` previews every write.

## Install

Cargo installs the Taskfleet command:

```bash
cargo install taskfleet
```

The source repository is
[`Open-Habitat/taskfleet`](https://github.com/Open-Habitat/taskfleet). Homebrew
installs the same command:

```bash
brew install open-habitat/taskfleet/taskfleet
```

## Quick start

```bash
# Deploy the bundled skills to Claude, pi, and Codex (the default is all):
taskfleet skill install

# Preview an isolated install without writing anything:
taskfleet skill install --target /tmp/taskfleet-skills --dry-run --json

# Verify the installation (expect 0 fail):
taskfleet doctor

# See what's bundled:
taskfleet skill list

# From inside an agent session in any git repo:
#   /worktree-spinoff fix the typo in src/main.rs
# taskfleet handles spawn → work → merge → cleanup.
```

An agent meeting the tool for the first time should read the bundled
overview; it defines the run / supervisor / node vocabulary every other
skill assumes:

```bash
taskfleet skill print taskfleet-overview
```

## Direct worker launch (opt-in)

Pass `--worker-launch direct` to `run create`, or set this in your user
`$TASKFLEET_HOME/config.toml` (default: `~/.taskfleet/config.toml`):

```toml
[tmux]
worker_launch = "direct"
```

The flag overrides the file, including `--worker-launch workmux`. With the
config set to direct, `taskfleet doctor` does not require Workmux. Existing
Workmux runs do not change launch mode.

Direct launch creates the worktree at the usual `<repo>__worktrees/wt-…`
location and starts one worker pane without typing into a login shell. It
recognizes only `window_prefix` (including `{project}`) and `post_create`
(a list of shell commands) from the source checkout's root `.workmux.yaml`.
Commands run with `bash -c` in the new worktree and receive `WM_HANDLE`,
`WM_WORKTREE_PATH`, `WM_PROJECT_ROOT`, and `WM_CONFIG_DIR`. `--no-hooks`
skips them. The `<global>` placeholder is skipped; global and nested config,
file operations, layouts, and Workmux sandboxing are not used. Only opt in
for trusted repositories; stay on Workmux if you rely on its isolation or
other setup. `--layout` requires Workmux. A detached source checkout needs
`--source-branch <local-branch>`.

On setup failure or uncertain delivery, Taskfleet preserves the worktree
and a private attempt record under `.creating/runs/<run-id>/` in its state
home. Inspect `direct-launch-0.json` for the checkout and exact Git base,
`direct-pane-0.json` if the pane was recorded, and `direct-launch-0.setup.log`
if setup ran. A `direct-release-0.json` means the worker **may** have been
released; the separate handshake records a worker PID. Recover the work and
verify the worker is stopped before starting a replacement. Replaying a
retained idempotency key cannot start a second worker. Direct cleanup closes
only the recorded worker pane; it leaves the named session and its other
panes alone.

## How it works

Every spawn is a **run** (`~/.taskfleet/runs/<ulid>/`). A run owns:

- `events.jsonl`: the append-only event log, the canonical source of truth.
- `manifest.json` and `nodes/`: projections reduced from the event log under
  a single per-run flock, with an `applied_seq` watermark so a crash between
  the append and the projection write is replayed on the next lock
  acquisition. State is recoverable from `events.jsonl` alone.
- A per-run **supervisor** process that records told facts (the worker's
  real exit status, the durable `run merge` transition) rather than guessing
  liveness from indirect signals, and that owns worktree and tmux teardown.

Agents read and append events via the CLI; they never touch the projection
files directly. `run merge` itself is a recorded, OID-pinned transaction
across the git refs and the event log, so a crash mid-merge is recovered
instead of stranding work.

Every command follows the family's AI-first CLI conventions: strict input
validation, `--json` / `--output jsonl` envelopes with a schema version,
JSONL logs, meaningful exit codes, and no interactive prompts.

Useful surfaces:

```bash
taskfleet run list                      # all runs
taskfleet run show <run-id> --json      # landed + current preserved_work inventory
taskfleet run wait <run-id> [...]       # block until runs settle
taskfleet run discard <run-id> --reason "superseded" --dry-run # preview audited terminal cleanup
taskfleet event tail <run-id> --follow  # stream the event log
taskfleet config show                   # effective config with per-key source
```

External worker harnesses can report bounded advisory activity through the
public `node telemetry update` endpoint. Its stable, runtime-neutral v1 DTO and
conformance fixtures live in
[`contracts/worker-telemetry-v1/`](contracts/worker-telemetry-v1/). The adapter
runtime is intentionally owned outside this repository.

## Bundled skills

| Skill | Purpose |
|---|---|
| `taskfleet-overview` | First read: the run / supervisor / node vocabulary |
| `taskfleet-run-overview` | Inspect run state (`run list`, `run show`, reports) |
| `taskfleet-spawn-spinoff` | Low-level spawn primitive |
| `worktree` | Router: classifies a request to the right worktree variant |
| `worktree-spinoff` | Autonomous worktree (fire-and-forget, self-merging) |
| `worktree-research` | Autonomous multi-source research into a sourced report |
| `worktree-technical-decision` | Autonomous ADR-producing decision worktree |
| `worktree-bug-analysis` | Read-only bug analysis written back to the issue |
| `worktree-merge` | Close an interactive worktree with one `run merge` |
| `worktree-status` | Plain-language status brief of a worktree session |
| `fan-out` | N identical units in parallel |
| `stint-start` / `stint-handoff` | Session-level orchestration round + handoff |
| `night-stint-prep` | Prepare an unattended overnight stint: a committed `TODO.md` handoff for the next conductor |

## Development

```bash
cargo test --workspace
cargo clippy --workspace --all-targets
cargo fmt --all --check
RUSTDOCFLAGS="-D warnings" cargo doc --no-deps --workspace
```

Repo layout:

- `crates/taskfleet-core/`: schema, event log, locking, reducer, atomic file I/O.
- `crates/taskfleet/`: the `taskfleet` binary, supervisor, and bundled
  skills (`skills/<name>/SKILL.template.md`, embedded at build time).
- `issues/<slug>/`: accepted open work and its design documents, managed by
  [`issuectl`](https://github.com/jarimustonen/issuectl). Closed issues and
  implemented decision records live in git history
  (`scripts/from-history.sh <path>`).
- `contracts/` and `docs/`: the interface contracts and operator guides that
  other tools and operators read.

See [ARCHITECTURE.md](ARCHITECTURE.md) for the code map and process
boundaries. `AGENTS.md` contains the operating policy and state-integrity
invariants governing the reducer, lock layer, and teardown paths.

## License

MIT: see [LICENSE](LICENSE).
