---
created: 2026-12-26
updated: 2026-12-26
type: bug
reporter: jari
status: untriaged
priority: normal
provenance: agent:homebase-wrapup
source_ref: agent:homebase-wrapup/reporter:jari/id:homebase-wrapup-20261226-mac-worktree-path
---

# macOS: run create fails with worktree_path_unresolved under the default…

## Description

macOS: run create fails with worktree_path_unresolved under the default Workmux launch

On macOS with taskfleet 0.36.0 (0.29.0 behaves the same), `taskfleet run create --kind spinoff --headless --title s --task "..." --output json` in a fresh repository fails with:

{"code":"worktree_path_unresolved","message":"workmux path did not return an existing directory","details":{"launch_attempts":1}}

No worktree remains. `workmux path <unknown-name>` exits 0 with empty output, which may be why the error does not say what went wrong earlier. The same command with `--worker-launch direct` creates the worktree, and the worker merges normally.

Expected: the default launch works on macOS, or the error reports Workmux's own failure and names the direct launch as the alternative.

Reported by jari via agent:homebase-wrapup.

<!-- intakectl:analysis:start job:035d9ccc-d882-4615-bc98-7a80257fae1a generation:0 -->
## Triage analysis

**Model-generated analysis:** openai-codex/gpt-6-luna (medium).

The failure is at the Taskfleet/Workmux checkout-path handoff, before Taskfleet starts or handshakes with the worker. `run create` runs `workmux add`, then immediately runs `workmux path <branch>` and requires non-empty stdout naming an existing directory (`crates/taskfleet/src/run/spawn.rs`, `materialize`). If Workmux returns success from `add` but the path lookup is empty or not yet usable, Taskfleet emits `worktree_path_unresolved`; the reported `launch_attempts: 1` is consistent with failing on that first attempt. The error currently omits the lookup's exit status and stderr, so it does not distinguish an empty successful response from a Workmux error.

The report is credible and user-impacting: the default launch path fails reproducibly on the reporter's macOS setup, while explicitly selecting `--worker-launch direct` succeeds. The existing direct-launch work documents that path as an alternative, but also explicitly says macOS runtime behavior was not qualified (`issues/direct-worker-launch/item.md`). That makes this a platform-specific integration/compatibility failure, not evidence that the direct path is a verified macOS fix for every setup.

**Verdict:** confirmed user-reported failure; root cause within Workmux/macOS integration is not yet established. The code inspection confirms the narrow failure point and the unhelpful diagnostic, but cannot determine why Workmux's path lookup fails on that machine. A useful follow-up reproduction should capture the Workmux version, `add` and `path` exit codes/stdout/stderr, and whether the checkout exists immediately after `add`. Avoid treating the generic empty-output behavior for an unknown name as proof of the underlying cause. The issue's expected outcome—make default Workmux launch succeed or return an actionable error naming direct launch—is appropriately scoped.
<!-- intakectl:analysis:end job:035d9ccc-d882-4615-bc98-7a80257fae1a generation:0 -->
