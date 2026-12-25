---
created: 2026-12-25
updated: 2026-12-25
type: improvement
status: done
priority: normal
preparation: ready
lane: worker-handoff
lane_seq: 50
closed: 2026-12-25
---

# Cancelling a run leaves the runs its worker started

`run cancel` ends one run. A worker that has started runs of its own leaves them working for nobody, and nothing in the answer says so. A host that stops a conversation's work must refuse such a case today, because it can neither end the tree nor see it from the reply.

- [x] `run cancel <id> --with-children` ends the run and every live run started from it, by `created_by_run_id` or `parent_run_id`, at any depth, children first closed to new runs so that none escapes between the listing and the stop.
- [x] Every branch, worktree and uncommitted change stays, as with a single cancel.
- [x] The reply lists each run with its title and what happened: stopped and proven ended, already ended, or not stopped. The command succeeds only when none is left; repeating it converges.
- [x] A plain `run cancel` works as today, and its reply names live child runs when there are some.
- [x] A dry run shows the tree without changing it.

## Resolution

### 2026-12-25T02:58:18Z · @issuectl

Implemented run cancel --with-children and --dry-run with tree closure, merge-safe stopping, live child reporting, and real-worker proof; see result.md.
