---
created: 2026-12-17
updated: 2026-12-22
type: bug
reporter: jari
status: testing
priority: normal
lane: first-create-handshake-timeout
---

# run create sometimes fails with worker_handshake_timeout on the first try

_Source: chat_

## Description

Anonymized report from a production deployment.

`taskfleet run create --kind spinoff --headless --profile <claude profile> ...` returned `worker_handshake_timeout: worker did not publish a PID handshake within 90s`. No run was listed afterwards, and an identical retry succeeded immediately.

## Expected

The first launch succeeds, or the error says whether anything was left behind and whether a retry is safe.


## Acceptance Criteria

- [x] Reproduce the lost pre-exec dispatch and distinguish it from a launcher that started without completing the PID handshake.
- [x] On timeout, report the exact staging record, checkout and branch, whether cleanup was verified, and whether the same request is safe to retry. Preserve work when cleanup cannot be proved safe.
- [ ] Upstream: prevent the first dispatch from being lost during shell startup. This requires a Workmux change, not a longer Taskfleet handshake deadline.

## Implementation notes

Reproduced with installed Taskfleet 0.28.0, Workmux 0.1.288 and tmux 3.4 in a disposable Git repository. The test target was a sleep script configured as a Claude candidate. The first launch never reached the candidate. A one-time PTY input flush in the pane login shell produced the same timeout and no public run; the identical retry crossed the PID handshake. The original deployment did not retain a launcher trace, so the exact trigger there remains unconfirmed.

Workmux signals its own readiness before `exec <shell> -l`, then sends the pane command as keystrokes. A shell startup that flushes pending input can consume the whole launch request. The Taskfleet handshake runs before the harness binary, and the Linux tmux server readiness check runs before Workmux add; neither is the delayed stage in this reproduction.

Taskfleet now records launcher entry separately from the handshake. A clean rollback must win an exclusive claim before the queued launcher can enter, so a delayed pane command cannot start after cleanup. If the launcher already entered, pane closure is unverified, or non-forced Git removal refuses, Taskfleet preserves the work and reports what remains. If a valid late handshake was observed, the error also preserves the observed worker PID, start identity and pane ID. The error retains `worker_handshake_timeout` and adds observed state and `retry_safe` in `error.details`. A verified clean timeout can be retried with the same idempotency key. An existing branch is rejected before rebuilding attempt-bound launch files, so a supervisor retry does not overwrite retained evidence. A remaining checkout or branch can be recovered with Git; no public run was created. No automatic reopen or raw retry in the pane: Taskfleet does not own the Workmux readiness gate or the final shell command (including its configured layout, prompt injection, and sandbox wrapper). On affected installations, use a pane login startup that does not flush pending terminal input until Workmux fixes dispatch.

### Ready-to-post upstream reproduction for raine/workmux #155

I can reproduce the lost pane command without Pure, zsh or an AI harness, on Workmux 0.1.288 and tmux 3.4. The first `workmux add` below returns success, creates the pane and leaves it at a shell prompt, but the marker never runs. The second runs the same marker because only the first login initialization flushes input. A Workmux caller waiting on its own launch acknowledgement therefore times out even though `workmux add` succeeded.

The race is between `TmuxHandshake` unlocking the channel and `setup_panes` calling `send_keys` before the shell is ready. Could Workmux offer an opt-in launch mode for non-interactive callers that hands the complete pane command to tmux as a startup command, rather than typing it into a login shell? For users who need interactive shell startup, use a bounded, explicit readiness signal or a visible delivery failure instead. A prompt appearing briefly is not proof the shell has finished startup. This is the same failure class as PR #193; the fixture below does not depend on a particular prompt theme.

```bash

#!/usr/bin/env bash
set -euo pipefail
root=$(mktemp -d "${TMPDIR:-/var/tmp}/wm-repro.XXXXXX")
export FIXTURE="$root"
export HOME="$root/home" XDG_CONFIG_HOME="$root/home/.config"
mkdir -p "$HOME" "$root/repo"
socket="$root/tmux.sock"
trap 'tmux -S "$socket" kill-server 2>/dev/null || true' EXIT
unset TMUX TMUX_PANE
cd "$root/repo"
git init -qb main
git -c user.name=Fixture -c user.email=fixture@example.invalid commit --allow-empty -qm base
cat > "$root/shell" <<'EOF'
#!/bin/bash
if [[ "$#" = 1 && "$1" = -l ]] && mkdir "$FIXTURE/flushed" 2>/dev/null; then
  # Make one login initialization flush input before the real shell reads it.
  sleep .7
  python3 -c 'import termios; termios.tcflush(0, termios.TCIFLUSH)'
fi
exec /bin/bash --noprofile --norc -i "$@"
EOF
cat > "$root/marker" <<'EOF'
#!/bin/sh
/bin/pwd > "$FIXTURE/marker-ran"
EOF
chmod +x "$root/shell" "$root/marker"
printf 'set -g default-shell %s/shell\n' "$root" > "$root/tmux.conf"
tmux -S "$socket" -f "$root/tmux.conf" new-session -d -s fixture -c "$PWD" /bin/sleep 30
export TMUX="$socket,0,0"
printf 'disposable repro\n' > "$root/prompt"
timeout 8 workmux add missed -b --parent-session fixture -a "$root/marker" -P "$root/prompt"
sleep 1
test -d "$root/flushed" && test ! -e "$root/marker-ran"
timeout 8 workmux close missed
timeout 8 workmux add received -b --parent-session fixture -a "$root/marker" -P "$root/prompt"
sleep 1
grep -E 'received$' "$root/marker-ran"
```

## Tests run

- Real Workmux/tmux: the theme-free `tcflush` fixture loses the first launch command, then runs the second.
- Real Workmux/tmux with packaged Taskfleet 0.28.0 and the patched binary (a disposable user-manager stub for the successful launch): the packaged binary emits a bare timeout; the patched binary verifies cleanup and publishes the same-key retry.
- Added a failing-before regression for the missing timeout details. Release-mode focus suites `spawn_all_kinds`, `model_resolver` and `e2e_spinoff` passed (32 tests), including dirty hook output and a pane still present after close acknowledgement. A generated-launcher test checks that a fenced entry cannot execute the queued launcher, and the started-launcher regression covers checkout and Pi state preservation even with no visible pane. The retained-branch test verifies that the early Git preflight runs before any launcher files can be rebuilt.
- Exact-commit release gate outcome is recorded in the worker report.

## Comments

### 2026-12-22T10:53:55Z · @conductor

Seen again on 22 December 2026 with Taskfleet 0.32.0 and workmux 0.1.290, on the third `run create --headless` in a row in one script; the first two succeeded. The new error details worked: `launch_phase: launcher_entry_unobserved`, `launcher_fenced: true`, staging and worktree absent, but `branch: present` and therefore `retry_safe: false`. A new request without the old key succeeded about a minute later. Because the launcher was never entered, the leftover branch should not have held any work (it was not inspected); if so, rollback could remove it and report the retry as safe.
