# Result: retry a lost launch once

`run create` now separates launcher entry from the PID handshake. The launcher
claims its exclusive entry receipt before running anything else. Taskfleet waits
for that receipt for 5 seconds (or `--agent-startup-timeout` when that is
smaller), then keeps the full handshake timeout after entry. If entry is not
observed, rollback fences the queued launcher with the existing exclusive
receipt, cleans up as before, and retries once only when that cleanup is fully
verified: entry fenced, Workmux close accepted, no checkout panes, no late
handshake, no retained worktree or branch, and no remaining private launcher
files.

The second launch runs under the same request, staging run id, idempotency
reservation and public node attempt 0 (including worker telemetry attempt 0).
It uses a fresh launcher generation and therefore fresh outer and inner launcher
paths and a fresh token-bound entry receipt; the attempt-bound handshake path is
reused only after rollback proved it absent. The first launcher and its fenced
receipt remain in the run directory as evidence. A model resolver's approved
selection and route are reused rather than asking policy again for the same
request. On a successful second launch the run records
`worker.launch_retried` before `node.created`, with the first attempt's
`launcher_entry_unobserved` summary and cleanup facts; the event changes no
projection, so readers can count retries in the event log. If cleanup is not
verified, no retry is made. If the second launch fails too, the error keeps
today's `worker_handshake_timeout` code and details, adds `launch_attempts` and
the first-attempt summary, and says that two launch attempts were made.

## Measurements

Real Workmux 0.1.290 and tmux 3.4 on a 16-core Linux host, release binary, real
Git worktree, private tmux server and a fake worker. Entry time was measured
from process start through worktree creation to the entry receipt mtime, an
upper bound on the wait after the launcher is typed:

- idle, 6 runs: 376, 423, 409, 404, 388, 376 ms (max 423 ms);
- with 16 CPU-bound background loops, 6 runs: 524, 381, 346, 524, 526, 523 ms
  (max 526 ms).

The 5 second entry window is about 9.5 times the loaded maximum; a handshake
timeout below 5 seconds bounds the entry wait too. The handshake after entry
still gets the full `--agent-startup-timeout` (default 90 seconds).

## Proof

- Real Workmux/tmux scratch reproduction with the one-shot `tcflush` login
  shell: the binary before this change failed with `worker_handshake_timeout`,
  `launch_phase: launcher_entry_unobserved`, and no worker; the patched binary
  self-repaired, published the run, started exactly one worker, and recorded one
  `worker.launch_retried` event (4.4 seconds with `--agent-startup-timeout 3`).
- `tests/spawn_all_kinds.rs`:
  `lost_first_dispatch_self_repairs_once_and_records_the_retry` proves a lost
  first dispatch succeeds once, both launcher generations exist, one
  `worker.launch_retried` event and one `node.created` are recorded, and the run
  list contains one run;
  `late_first_launcher_wakes_around_the_fence_and_starts_no_second_worker`
  wakes the first launcher during rollback while its receipt is fenced and
  proves only the retry's worker starts; the existing missed-dispatch and
  dirty-hook tests now prove two attempts are reported and that unverified
  cleanup is not retried.
- `tests/model_resolver.rs`:
  `create_checks_worktree_and_child_inherits_resolver_without_a_child_edge_on_refusal`
  now loses its first dispatch and still passes with the original resolver
  request count and one retry event, then retains its child-refusal and child
  inheritance checks.
- Focused commands passed: `cargo nextest run --locked -p taskfleet --test
  spawn_all_kinds --test model_resolver` (23 tests). The repository local
  release gate is run on the final commit before merge.

## Limits

- Only Workmux native materialization retries. Direct launch deliberately
  retains its checkout on timeout and never retries.
- A first launcher that already claimed entry (`launcher_entered`) appears to be
  running and is never retried; only a fenced `launcher_entry_unobserved`
  rollback with fully verified cleanup is.
- Dirty Workmux hook output or a retained branch/worktree makes cleanup
  unverified, so the same-key retry remains manual, as before.
- `worker.launch_retried` is visible in the run's event log; `run show`/`run
  list` do not aggregate a retry count.
- The 5 second window is capped by `--agent-startup-timeout`, so a test or
  caller that sets a timeout below 5 seconds also shortens the entry wait.

## Decisions for later review

- **Fixed 5 second entry window, no new flag.** The measured loaded maximum on a
  16-core host was 526 ms, so 5 seconds leaves headroom without adding operator
  surface; `--agent-startup-timeout` still owns the handshake phase and caps the
  entry wait when smaller.
- **Retry lives inside native materialization for both create and supervisor
  re-spawn.** Both callers share the same failure fencing and cleanup, and a
  supervisor re-spawn is a new launch of the same request too. Direct launch is
  excluded by its existing retained-attempt contract.
- **Launch generation affects launcher filenames and receipts, not identity.**
  Public node attempt, worker telemetry attempt and handshake filename stay
  attempt-bound so readers and the hidden handshake helper see one attempt; the
  fresh launcher path prevents a late queued command from invoking the retry's
  script.
- **Reuse the resolver approval for the one retry.** The worktree is recreated
  from the same source tip and the same request keeps one policy decision and
  one resolver request; a refusal is never retried as a transient launch error.
- **Audit event rather than a new manifest field.** `worker.launch_retried` is a
  no-op projection event like the cleanup audit records, avoiding a state-schema
  change and keeping the fact countable from `events.jsonl`.
