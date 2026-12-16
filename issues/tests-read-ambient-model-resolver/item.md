---
created: 2026-12-16
updated: 2026-12-16
type: bug
reporter: jari
status: fixed
priority: normal
closed: 2026-12-16
---

# Two supervise tests fail when TASKFLEET_MODEL_RESOLVER is set in the environment

_Source: chat_

## Description

The local release gate (`scripts/validate-local-release.sh`) fails in any environment that carries `TASKFLEET_MODEL_RESOLVER`, which a worker launched through a profile with model resolution has. Two unit tests read the variable from the ambient environment and fail deterministically:

- `supervise::tests::empty_handed_death_retries_and_then_succeeds` (expected `retry_attempts` 1, got 0)
- `supervise::tests::profile_retry_uses_recorded_candidate_and_absolute_attempt` (`Launch no_tmux_session`)

Both pass when only that variable is unset. `TMUX` and `TASKFLEET_HOME` make no difference. Observed 16.12.2026 in a worker changing a skill template. The worker ran the gate as `env -u TASKFLEET_MODEL_RESOLVER scripts/validate-local-release.sh` to get a green result.

Expected: the tests set or clear the variable themselves, as they already do for other ambient inputs, so the gate's result does not depend on who runs it. Any worker that changes Taskfleet runs into this.

## Resolution

### 2026-12-16T10:29:47Z · @issuectl

The two retry fixtures clear TASKFLEET_MODEL_RESOLVER under the existing test environment lock so a host resolver cannot bypass the fixture materializer. The tests also isolate the other caller overrides that can affect their retry paths. Production resolver behavior is unchanged.

## Comments

### 2026-12-16T10:39:28Z · @taskfleet-worker

Both named unit tests passed with the worker profile resolver present and with it absent. The first resolver-present release gate also exposed the same leak in creation_reliability integration tests. NativeSpawnTools now removes the inherited resolver from child commands by default; resolver-specific tests still set their own executable explicitly.
