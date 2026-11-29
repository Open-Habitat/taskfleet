# Result

## What changed

- **Supervisor teardown** (`crates/taskfleet/src/supervise/cleanup.rs`,
  `force_remove_disposable_submodule_worktree`). On a non-merge
  (source-relative) teardown, when non-force `git worktree remove` refuses a
  worktree that is still present, the supervisor now forces the removal only
  when all of the following are proven right before the call: the worktree
  has populated submodules; a source branch is recorded and the branch has no
  commits outside it; HEAD is on the recorded branch or inside source; and
  `Git::worktree_submodules_disposable` (new, `crates/taskfleet/src/git/repo.rs`)
  passes. Any other refusal (dirt, lock, git error, unrecorded source) keeps
  the existing `cleanup.branch_preserved` with the same reason. Branch
  deletion stays non-force `-d`. Merged teardown is unchanged.
- **`Git::worktree_submodules_disposable`** returns `Some(true)` only when the
  superproject and every populated submodule, recursively, have an empty
  `status --porcelain --untracked-files=all --ignore-submodules=none` (run in
  each submodule itself, because the superproject's view honours the
  submodule's own `status.showUntrackedFiles`/`ignore` settings), and every
  submodule repository, populated ones and the deinitialized Git directories
  under the worktree-private `modules/` storage, has no commit reachable from
  HEAD, a local branch, the stash, or another non-tag ref that is missing from
  its remote-tracking refs. Symlinks in the storage, a populated gitlink that
  is not its own repository, and unreadable state return `None`.
- **Resident idle expiry** (`remove_landed_resident_worktree`) uses the same
  fallback, since the same Git refusal would otherwise flag every idle
  resident in a repository with submodules.
- **`run discard`** accepts a `done` run and node
  (`run/retained.rs::discardable_status`), going through exactly the same
  verification, audit event, `--force` rule (dirty or populated submodules),
  idempotency, and `--dry-run` as for failed and cancelled runs. Caller-owned
  discard is unchanged (failed or cancelled only).
- `run wait`'s error for a report-only done run with preserved work now names
  `run discard`; `run discard --help` and the `taskfleet-overview`,
  `taskfleet-run-overview`, and `stint-handoff` skills say discard accepts
  done runs. `AGENTS.md` invariant 5 records the submodule exception.

## Evidence

Real Git repositories with an initialized submodule in the linked worktree,
through the production paths:

- `cleanup_node` (supervisor teardown): clean plain success removes worktree
  and branch with no preservation event
  (`clean_submodule_worktree_is_removed_on_plain_success`, which also asserts
  Git's own non-force refusal); a modified file in the submodule, an untracked
  file in the superproject, an untracked file in the submodule hidden by the
  submodule's `status.showUntrackedFiles=no`, a local-only submodule commit,
  a locked worktree, and an unrecorded source branch all keep worktree and
  branch. Mutating `worktree_submodules_disposable` to always pass makes the
  hidden-untracked and local-commit tests fail, so they exercise the new check.
- `remove_landed_resident_worktree`: clean releases, hidden dirt preserves.
- `Git` unit tests: clean and published, git error is unverifiable, a
  deinitialized submodule's local-only commit and a submodule stash are not
  disposable.
- `tests/run_discard.rs`: a done run with a retained populated-submodule
  worktree is previewed (`force_required: true`), refused without `--force`
  with no event written, then removed with `--force`, one
  `cleanup.discard_authorized` event, run still `done`, `preserved_work`
  empty; a clean done worktree discards without `--force`; a non-terminal run
  is still `run_not_discardable`.

## Decisions for later review

- **Tags are not counted as local-only refs** in submodule repositories. A
  fetched tag lives on its remote; counting tags would preserve every clean
  worktree of a repository whose remote has tags off every branch. A tag an
  agent created inside a worktree's submodule, with no branch, would be lost.
- **A submodule repository without any remote** counts all its commits as
  local-only, so such a worktree is preserved (fail closed) and needs
  `run discard --force`.
- **Resident idle expiry was included**, beyond the brief's teardown scope,
  because it hits the same refusal and the same proof applies.
- **No new event kind** records the forced removal; it logs at info level.
  A successful teardown records no event today, and adding one would touch the
  reducer's documented kind list (a hot file) for an audit record nobody reads.
- **Forced removal has a short race window**: Git does not re-check
  cleanliness during a forced removal, so a file written between the proof
  and the removal (a few Git calls, after the terminal report) is lost. This
  is documented in the function; closing it needs the worktree lease that is
  also deferred for HEAD movement.
- **Caller-owned discard stays failed/cancelled only**; its settlement
  protocol was not designed for done runs, and the issue did not ask.
