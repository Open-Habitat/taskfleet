# Result

A Taskfleet-launched Pi worker can create another worker with an explicit
profile while using Pi's standard agent directory. Genuine alternate agent
directories remain visible to the model resolver and subject to its policy.

## Cause and reproduction

The live `sol` worker's recorded selection was from `--profile`, with an
explicit provider/model. The run's `created_by_session` named the launching
Pi conversation. The worker itself inherited the run/node/attempt IDs and
model resolver path, but not `TASKFLEET_CREATOR_SESSION` or
`TASKFLEET_PI_TRUST_DEFAULT`. Nested creator-run attribution comes from the
owning worktree and branch, not from either of those unset variables.

The launcher's Pi trust handoff had exported `PI_CODING_AGENT_DIR` as the
absolute `$HOME/.pi/agent`. The host resolver refuses any nonempty value of
that variable for Pi, before examining model flags. In a disposable checkout,
`run create --profile sol --model-fallback PROVIDER/MODEL` duly returned
`worker_model_required`. Unsetting only `PI_CODING_AGENT_DIR` let the same
request pass model admission and reach the intentionally blocked launch. A
fallback cannot fix this: the explicit profile already supplies the model.

Taskfleet now treats an exact, absolute spelling of the native agent directory
as no override for the resolver only when `$HOME` agrees with the effective
account's home. It hands that same directory to the worker privately so stale
tmux state cannot change which directory it uses. An alternate directory or
alternate home is not normalized, and a conflicting recorded trust handoff
cannot replace the checked default. See the
[resolver contract](../../docs/MODEL-RESOLVER.md).

## Regression coverage

The integration test creates a parent with a caller trust default and then
runs a nested create from the parent's worktree with the Pi worker environment,
an explicit profile, and a fallback. It checks the resolver sees the profile
model, the child records the creator run instead of the original creator
session, the child sees the right agent directory despite a stale tmux value,
and alternate directories still produce a policy refusal, even when they
look like a default under an overridden `$HOME`.

Against the live host resolver, the fixed CLI reached the deliberately blocked
launch with the worker's unchanged environment, and continued to refuse an
alternate directory. No real worker was dispatched by that probe.
