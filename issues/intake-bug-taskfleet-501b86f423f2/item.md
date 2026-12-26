---
created: 2026-12-26
updated: 2026-12-26
type: bug
reporter: jari
status: untriaged
priority: normal
provenance: agent:homebase-wrapup
source_ref: agent:homebase-wrapup/reporter:jari/id:homebase-wrapup-20261226-own-brief-dirty
---

# run merge refuses because of Taskfleet own untracked brief under histor…

## Description

run merge refuses because of Taskfleet own untracked brief under history/

In a repository that does not ignore `history/`, `run create` (0.34.0) writes the brief to `history/.worktree/wt/<name>.md` in the worker's worktree. When the worker then calls `taskfleet run merge <run-id>`, the merge is refused because of that untracked file. The worker cannot fix it within its brief, and the run stays pending. Adding `history/` to `.git/info/exclude` and repeating the same merge succeeds.

Expected: Taskfleet's own brief never blocks its merge, for example by excluding the path in the worktree's git exclude or ignoring exactly that file in the clean check.

Reported by jari via agent:homebase-wrapup.

<!-- intakectl:analysis:start job:2165e838-b119-4092-b245-70430b09f12f generation:0 -->
## Triage analysis

**Model-generated analysis:** openai-codex/gpt-6-luna (medium)

The report matches the current implementation. `crates/taskfleet/src/run/spawn.rs` copies each run's prompt into the worker worktree at `history/.worktree/<branch>.md`. The merge path in `crates/taskfleet/src/run/merge.rs` then requires `git status --porcelain --untracked-files=all` to be empty. In a repository that does not ignore `history/`, the prompt copy is therefore reported as an untracked change and blocks the merge; adding the path to `.git/info/exclude` makes that status clean, consistent with the reported workaround.

This is an observed user-facing blocker, not just a theoretical edge case. The merge cleanliness check is appropriately strict about other untracked worker files, so the narrow fix should make only Taskfleet's own copied prompt invisible to Git status (for example, by registering its exact path in the worktree's Git exclude), rather than weakening the general check. No code change was made as part of this analysis.
<!-- intakectl:analysis:end job:2165e838-b119-4092-b245-70430b09f12f generation:0 -->
