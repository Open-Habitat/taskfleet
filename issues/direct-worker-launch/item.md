---
created: 2026-12-17
updated: 2026-12-17
type: feature
reporter: jari
status: testing
priority: normal
preparation: ready
lane: direct-worker-launch
---

# Launch workers without Workmux: create the worktree and start the launcher as the tmux window's command

_Source: chat_

## Description

Taskfleet creates each worker's git worktree and tmux window with `workmux add`, which types the launch command into the pane's login shell. When the shell's startup discards pending terminal input, the command is lost and the create ends in `worker_handshake_timeout` (see `first-create-handshake-timeout`; upstream raine/workmux#155). Taskfleet already creates worktrees itself for caller-created runs and opens resident windows itself; the ordinary first launch should do the same and start the launcher as the window's own command, so nothing is typed into a shell.

## Scope (phase 1)

- An opt-in direct launch path for ordinary runs: `git worktree add` at the usual `<repo>__worktrees/wt-…` path and branch name, then `tmux new-window` with the launcher passed as argv (the prompt delivered via a private file read by the launcher, not on the tmux command line), pane ownership recorded before the launcher is released, the existing handshake and timeout semantics kept.
- Repository setup equivalent for what is used today: the window name prefix (`window_prefix` from `.workmux.yaml`, read if present) and a setup command run in the new worktree before the worker starts (`post_create` from `.workmux.yaml` when present, trusted the same way Workmux trusts it today; a failure stops the launch and keeps the worktree). Nothing else from Workmux's config.
- `branch.<branch>.workmux-base` written as today (Open Habitat reads it for comparisons).
- Cleanup and timeout rollback verify the pane Taskfleet created, not a window found by name.
- Old runs created through Workmux keep working (attach, merge, cancel, cleanup).
- Default stays Workmux in this phase; the direct path is enabled by a config key and a flag, and documented.

## Acceptance Criteria

- [x] Reproduction of the input-flush loss (from `first-create-handshake-timeout`) fails under Workmux and passes under the direct path.
- [x] Pi and Claude workers, interactive and headless, named session, concurrent creates, resident continuation, setup failure, creator killed at each step: one worker or a recoverable record, never two workers, never a foreign pane or dirty worktree removed.
- [x] Runs with Workmux absent from PATH succeed under the direct path; `doctor` does not require Workmux when the direct path is selected.
- [x] Runs created by 0.28.x still attach, merge, cancel and clean up.
- [x] Docs and skills updated for the new option.

## Agent Runs

### 2026-12-17T11:19:33Z · @taskfleet-worker

Opt in with `run create --worker-launch direct` or `[tmux] worker_launch = "direct"` in user `config.toml`. Workmux remains the default. Direct launch captures a local source branch and base commit before Git side effects. It handles only the checkout-root `window_prefix` and `post_create` values, keeps a private setup log, and does not inherit Workmux layouts or sandboxing. The launcher waits for a recorded exact pane; rollback preserves Git and staging evidence and fences identified workers. Schema 4 prevents an older writer from losing the direct-pane cleanup policy.

Tests: reproduced the one-time PTY input flush with Taskfleet 0.28.0, Workmux 0.1.288 and tmux 3.4; the direct launch succeeded against the same shell without invoking it. Separately attached to, merged, cancelled, and cleaned actual 0.28.0 Workmux runs using the new binary. Release-mode tests exercised Pi/Claude launcher fixtures in interactive and autonomous modes on real Git and tmux without Workmux on PATH, named placement, concurrent same-key replay, Claude resident continuation, config and hook handling, startup timeout after a session rename, stale pane IDs after a tmux restart, dirty worktree preservation, and creator SIGKILL around Git, pane ownership, release, handshake and publication. The harness binaries are deterministic fixtures; no model service was called by the launch tests. No macOS runtime claim.

Independent Astra/Fable review completed. Corrected the pane absence check; added identity-checked worker shutdown on failed publication, non-retryable attempt diagnostics, and recovery coordinates for model refusal. The exact-commit release gate result is in the worker's closing report.

### 2026-12-17T11:26:13Z · @taskfleet-worker

The first full release gate caught a real parallel-launch race: both Pi creators tried to create the shared session directory and one received EEXIST. Directory initialization now checks what won the race and still refuses symlinks. The concurrent launch fixture remains part of the gate.

### 2026-12-17T11:32:13Z · @taskfleet-worker

The concurrency matrix also exposed Git’s immediate refusal when a sibling creator holds the repository config lock. The direct path retries only the idempotent comparison-base write for a bounded interval; a focused fixture steals the first config lock and checks the written value.
