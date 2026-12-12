---
created: 2026-12-12
updated: 2026-12-12
type: bug
reporter: conductor
status: open
priority: normal
preparation: ready
lane: unlaned
---

# A run whose supervisor fails to boot leaves its agent running; the supervisor depends on the caller's cwd

Observed 12.12.2026 by a conductor running inside a service whose `/tmp` and `/var/tmp` are private to it (systemd PrivateTmp; an Open Habitat browser conversation is one).

1. `taskfleet run create --kind spinoff --headless ... --prompt-file <brief>` started from a working directory under that private `/var/tmp` failed with `supervisor_spawn_failed`: the supervisor's transient user unit got the caller's cwd as its working directory, which the user manager cannot see (`Changing to the requested working directory failed`, status 200/CHDIR). The run stayed `pending` on disk.
2. The node's agent process (pi, and claude for another profile) had already been started and kept running without a supervisor.
3. `taskfleet run cancel` marked the run cancelled but did not stop the agent; `taskfleet run discard` then refused with `worker_live` until the agent was killed by pid.

Expected:
- The supervisor never depends on the caller's cwd: it runs with a working directory it owns (the run directory or the source repository), and `run create` reads the prompt file itself before spawning anything (it already copies the brief into the worktree).
- If the supervisor cannot boot, no agent is left running: either the agent is started only after the supervisor confirms boot, or the failed create stops what it started.
- `run cancel` stops a node agent the run started even when no supervisor is alive.

Also seen the same day: `run create --headless` occasionally took over 120 s to return.

## Decisions

### 2026-12-12T20:22:18Z · @jari

(via conductor) 12.12.2026: fix in the next conductor round.
