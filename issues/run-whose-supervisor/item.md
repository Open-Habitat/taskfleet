---
created: 2026-12-12
updated: 2026-12-12
type: bug
reporter: conductor
status: fixed
priority: normal
preparation: ready
lane: unlaned
closed: 2026-12-12
closed_by: taskfleet-agent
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

## Acceptance Criteria

- [x] Start the supervisor independently of the caller's cwd and copy the caller-local brief before launching a worker.
- [x] On supervisor boot failure, stop the worker and record a failed run without discarding the checkout.
- [x] Cancel without a live supervisor stops the worker so discard is no longer blocked by `worker_live`.

## Decisions

### 2026-12-12T20:22:18Z · @jari

(via conductor) 12.12.2026: fix in the next conductor round.

## Resolution

### 2026-12-12T21:02:30Z · @taskfleet-agent

The supervisor is launched from its own run directory, and create snapshots a caller-local `--prompt-file` before materialization. A failed top-level boot stops the exact agent recorded by the creator before recording the failed node/run; it does not discard the checkout or clear an in-flight merge transaction. Cancel stops the recorded Taskfleet-owned agent even without a supervisor, while caller-owned runs retain their separate settlement path.

All three `creation_reliability` regressions failed against the pre-fix code and pass with the fix. Targeted real user-manager smoke with isolated state and stub worker placement also verified manager-side cwd, prompt copying, failed startup, and cancel followed by discard. The broader real tmux/workmux smoke failed at the earlier worker-handshake step on both the pre-fix and patched binaries, before exercising supervisor startup. Independent review (Claude Fable and GPT Astra) and assessment addressed five findings; one unsupported claim was dropped.

##### Decisions for later review

- Keep checkout teardown with the supervisor. Cancellation and failed create stop the identity-verified agent, not a process group or an unverified descendant. A failure to confirm shutdown leaves cancellation available; a wedged run lock cannot prevent the creator from stopping the worker.
- Detached supervisor notification hooks inherit the stable run directory. Document absolute paths rather than changing a relative command to run from a different, potentially unrelated source checkout.
- The asynchronous child-supervisor retry protocol is unchanged; failed synchronous create compensation is applied where create itself waits for supervisor readiness.
- The intermittent over-120-second headless create was not reproduced. On Linux, supervisor startup waits for readiness with a 120-second systemd start timeout plus a 130-second CLI backstop, separate from worker materialization and stop time; this explains the possible duration but not the observed trigger. No timeout change without a measured cause.
