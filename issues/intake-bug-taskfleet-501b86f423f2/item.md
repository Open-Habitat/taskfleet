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
