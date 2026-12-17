---
created: 2026-12-17
updated: 2026-12-17
type: feature
reporter: jari
status: open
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

- [ ] Reproduction of the input-flush loss (from `first-create-handshake-timeout`) fails under Workmux and passes under the direct path.
- [ ] Pi and Claude workers, interactive and headless, named session, concurrent creates, resident continuation, setup failure, creator killed at each step: one worker or a recoverable record, never two workers, never a foreign pane or dirty worktree removed.
- [ ] Runs with Workmux absent from PATH succeed under the direct path; `doctor` does not require Workmux when the direct path is selected.
- [ ] Runs created by 0.28.x still attach, merge, cancel and clean up.
- [ ] Docs and skills updated for the new option.
