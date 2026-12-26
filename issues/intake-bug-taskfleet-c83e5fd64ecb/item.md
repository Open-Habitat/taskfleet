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
