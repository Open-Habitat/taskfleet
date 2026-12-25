# Result: cancel a run together with the runs it started

`taskfleet run cancel <run-id> --with-children` now ends the run and every live
run started from it by `created_by_run_id` or `parent_run_id`, at any depth.
The command walks the tree breadth-first, closing each run to new starts before
it discovers and cancels its children. A cancelled run refuses new child
creates at publication with `run_closed` (holding that creator's shared lock
across the publish rename), so a worker racing a create with the cancel has
exactly two outcomes:

- the child publishes before the creator closes: the cancel scans after closing
  the parent, finds the published child, and stops it in the same reply;
- the creator closes first: the create is refused before publication, or at
  publication if it was already inside materialization, and no live child
  escapes.

A child already ended is reported `already_ended` without mutation. A child
that is merging is left alone while its merge transaction is pending: cancel
refuses with `merge_in_progress`, and a dead merge driver is recovered once
before refusing, so a merge that landed stays `done` rather than becoming
`cancelled`. A repeat after the merge resolves reports it `already_ended`; an
all-Done node set is refused as already Done by the locked cancel transaction,
so a landed merge (including one completed by recovery) is never overwritten
with `cancelled`. The reply lists every run in the tree with its id, title, depth, status,
and outcome (`stopped` with `proven_ended: true`, `already_ended`, or
`not_stopped` with a reason). It exits non-zero while any run is `not_stopped`,
and repeating converges. Plain `run cancel` works as before and adds
`live_children` (id, title, status) to its reply without stopping them.

Stopping is per run and deepest-first, with each run's own lock acquired and
released alone; no several run locks are held at once. Cancellation remains a
single-run transaction in core, and the CLI orchestrates the tree. Workers are
stopped through the recorded agent PID with the existing identity verification
and SIGTERM-to-SIGKILL escalation, then the run is verified terminal with no
live or unverifiable recorded worker. `ResidentLock` serializes each resident
entry with `run message`; `run show`/single-run admission rules (legacy kind,
conversation, caller-owned, structured transport) apply to every descendant, so
an unsupported descendant is reported `not_stopped` rather than mutated. Every
branch, worktree, and uncommitted change stays, as with single cancel.

`--dry-run` previews the same tree from one snapshot without locks that mutate
or stopping anything, showing `would_stop` for admissible live runs,
`not_stopped` with the refusal reason for inadmissible ones, and
`already_ended` for terminal ones. Because `--with-children` traverses recorded
`created_by_run_id`/`parent_run_id` links only, a `--continue-from` successor
belongs to its own creator, not its predecessor.

## Proof

`crates/taskfleet/tests/cancel_tree.rs` uses real scripted workers in an
isolated `TASKFLEET_HOME`, a scratch repository, private tmux/workmux doubles,
and real supervisors:

- depth-three tree (root -> child -> grandchild by `created_by_run_id`), dry
  run shows all three and changes nothing, dirty files and branches in all
  three survive cancellation, and the leaf ignores SIGTERM so stopping
  escalates to SIGKILL; a repeated command reports all three `already_ended`
  with no new `run-cancel:` events;
- a create blocked inside workmux while `run cancel --with-children` closes the
  root is refused at publication with `run_closed`, and no child remains in the
  run list;
- a plain cancel names its live linked child and grandchild (by
  `parent_run_id`) without stopping them; `--with-children` then stops both and
  converges on repeat;
- a child whose recorded PID cannot be identity-verified reports
  `not_stopped` with exit 1 and structured details, and converges on repeat
  after that process is gone.

Core unit tests cover the cancel ledger's pending-merge refusal and release via
`merge.aborted`; the existing resident land-then-cancel test exercises clearing
the pending transaction on `node.round_landed`. Focused runs of the cancel, run,
help-snapshot, skill, resident, merge, ownership, and continuation tests passed,
as did workspace clippy. The repository local release gate was run on the final
tree before landing.

## Limits

- `--with-children` accepts terminal-transport, Taskfleet-owned runs. A
  structured-transport, caller-owned, conversation, or legacy-kind root is
  refused; such a descendant is reported `not_stopped` and is not cancelled by
  the tree walk.
- A live merge transaction blocks cancellation until it finishes. If its driver
  is dead and Git cannot verify the transaction, cancel reports
  `merge_recovery_unverifiable` instead of guessing; inspect and recover the
  merge first. Cancellation can therefore wait behind a merge queued for the
  repository merge lock, which also applies to plain cancel while a merge is
  pending.
- A resident operation lock wait is bounded to 5 seconds per resident tree
  entry; a busy resident is reported `not_stopped` and a later repeat retries.
- If the creator process itself is killed between launching a child agent and
  publishing that child's manifest, no published run exists for the tree walk
  to find; that launch-rollback window belongs to the existing create
  transaction, not to cancel.

## Decisions for later review

- **Close only cancelled creators, not every terminal run.** Refusing new
  creates from a cancelled worktree closes the tree race without blocking a
  Failed run's preserved worktree from spawning a recovery spinoff, and Done or
  Failed runs remain exactly as before.
- **Refuse cancel while a merge driver is alive.** Recording `merge.started`
  before Git's mutation means a cancel during the merge-lock wait is refused
  too. Moving transaction recording after acquiring the merge lock would keep
  queued merges cancellable, but that changes the merge transaction boundary
  and is left as a separate decision.
- **Distinct creator and parent relations are closed one lock at a time.** A
  child with two different relations is checked against the secondary relation
  again after publication under its own shared lock; if that relation won the
  race, the just-published child is cancelled and preserved and create returns
  `run_closed` with `published_and_cancelled: true`. Holding both locks was
  rejected to keep the per-run lock invariant.
- **A run whose own nodes are all Done is refused as already Done by plain
  cancel.** This preserves landed work when a merge report arrived before the
  supervisor roll-up; the tree walk still discovers and cancels linked children,
  because it follows recorded links rather than cancelling through the parent.
- **Unstoppable or inadmissible descendants stay in the tree with
  `not_stopped`.** The command's exit code is the completion signal; the JSON
  envelope is still emitted so callers can see exactly which run remains and
  why. Repeating the command is safe and converges once the cause clears.
