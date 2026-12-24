# Result: create a worker's successor with one command

A parent can now hand a worker's unfinished job to a successor with one command:

```bash
taskfleet run create --continue-from <old-run-id> [--profile <profile>] \
  [--task "<parent note>" | --prompt-file <file>]
```

Taskfleet inherits the predecessor's kind, title, source repository and source
branch, resolves the successor's profile (the predecessor's recorded profile by
default, or `--profile`), and starts the successor's worktree branch from the
predecessor's last commit while keeping the predecessor's source branch as the
merge target. The composed brief contains the root original brief verbatim, the
old worker's `handoff_message` when present, the old branch and its commit list,
any uncommitted leftovers in the old worktree (named for the successor to read,
never copied), the old session file, and any parent notes carried forward. It
states that facts (branch, commits, tests, the successor's own run id) win over
the message.

The successor's brief discovers the old session file and checks that it exists.
Pi uses the archived transcript under the run's evidence (`pi-session.original.jsonl`)
or, before archiving, the checked live run-bound transcript; it never points at
`events.jsonl`. Claude searches its projects directory (`CLAUDE_CONFIG_DIR`, or
`$HOME/.claude`) for the recorded session id and names a single existing file.
It says the location is unknown when the harness, session id, or file is
unknown. Both ready commands cut every line with `cut -c1-300`: `tail -n 50` for
the end of the file and `grep -n -i` for a word search.

A worker ends a handoff with a direct `node report`, never `run merge`:

```json
{
  "success": true,
  "outcome": "handed-over",
  "summary": "what is done",
  "handoff_message": "what is done, what comes next, what is unfinished or uncertain"
}
```

`run show`, `run list` and `run wait` report `handed-over` as a terminal
success status, not a failure; `run wait --fail-on-error` does not grade it as
an error, and progress and `--notify` use the same status word. On disk the
schema-5 node/manifest status stays `done` so an older supervisor or reader can
still decode the projection; the report outcome is the new optional fact. The
supervisor's typed table preserves the branch and worktree for a handed-over
node rather than auto-disposing them.

The predecessor and successor manifests gain optional `successor_run_id` and
`predecessor_run_id` fields (`run show` and `run list` expose both). Repeating
`--continue-from` returns the same successor; an explicit `--idempotency-key` is
refused because the command derives one key from the predecessor run id. The
command refuses while the predecessor's worker is alive, while a still-live
supervisor could retry an empty-handed dead worker, and for structured or
foreign-store predecessors. A successor creation whose model resolver refused
releases the derived key so another profile can be chosen.

When a successor chain reaches a confirmed `run merge`, a predecessor reports
`landed: true` with `landed_method: "successor-merged"` (the successor's merge
report, not the rewritten predecessor commits) and `run discard` removes its
preserved copy without `--force`, including a dirty worktree of uncommitted
leftovers. The discard output and audit event name the `successor_run_id` that
authorized it.

## Proof

`crates/taskfleet/tests/continue_run.rs` exercises a three-worker chain with
real scripted worker processes in an isolated `TASKFLEET_HOME`, scratch Git
repository, private tmux/workmux doubles, and a real supervisor:

- the old worker commits one file, leaves an untracked leftover, and ends with a
  `handed-over` report and message; `run show`, `run list --status handed-over`
  and `run wait --fail-on-error` report `handed-over`, the raw manifest remains
  `done`, and the branch/worktree are kept;
- a `--continue-from` while that worker is alive is refused with
  `predecessor_alive`;
- the successor inherits the root brief and message, lists the old branch
  commits, points at the old leftover without copying it, names the existing
  archived Pi session file with the two cut-line commands, and records both
  predecessor/successor links;
- the second worker is killed with SIGKILL while its worktree has uncommitted
  work, becomes `failed`, and its dirty worktree is preserved;
- two simultaneous `run create --continue-from <second>` invocations return the
  same third run id (one materializes, the other replays);
- the third worker rewrites the predecessor commit with its own file and lands
  with `run merge`; the source branch gains both files, the first two runs show
  `landed: true` / `successor-merged`;
- both predecessor copies discard without `--force` (`force_required: false`,
  `successor_run_id` set) and both worktrees and branches disappear.

Focused runs of the continuation, discard, wait, help-snapshot and skill-example
tests passed, as did the workspace unit tests and clippy. The repository gate in
`AGENTS.md` was run before landing.

## Limits

- `--continue-from` currently accepts terminal-transport, Taskfleet-owned,
  single-worker runs in the active native schema-5 store. Structured Pi workers
  and predecessors in legacy/schema-4 stores are refused rather than writing an
  older store with this binary.
- The successor branch starts from the predecessor branch tip when that ref
  still exists, otherwise from the recorded worktree HEAD, otherwise from the
  current source branch tip; a merged-and-torn-down predecessor has no preserved
  branch to fork from.
- Pi transcript evidence and the old worktree are point-in-time hints in the
  immutable brief; if the old run's supervisor is still archiving or a user
  later removes files, the successor must inspect the run record again.
- The step does not add context-size thresholds, automatic worker changes,
  running memos, or message length limits. Existing report file caps in
  `node report`/`run merge` remain as they were.

## Decisions for later review

- **Schema 5 stays at 5 with optional chain fields.** The task requires schema
  5 to gain only optional fields. `successor_run_id` also fences retry/message
  and authorizes dirty predecessor discard, so an older live supervisor admitted
  by `upgrade-lock --allow-live-runs` can drop it on its next manifest write.
  Predecessor creation refuses while an old worker may still be retried; a
  repeated `--continue-from` repairs the projection from the idempotency
  reservation, and the event log retains the link. If a future format allows a
  bump, making the link event-authoritative or fencing via a schema gate would
  close the residual display/fence loss under mixed writers.
- **Dirty predecessor discard without `--force` is intentional once the chain's
  confirmed merge lands.** The successor brief told it about uncommitted
  leftovers but did not copy them, so this deletion removes leftovers that may
  still exist only in the old worktree. The discard records `successor_run_id`
  in the receipt and output, and the relaxation applies only to a chain with a
  confirmed `run merge` report.
- **`handed-over` is a new wire status, while on-disk status stays `done`.**
  Older binaries and readers of the projection see `done` plus ignored optional
  fields; a strictly closed-set consumer of the new CLI JSON must accept
  `handed-over` (or read `manifest.status`/the report outcome). This follows the
  issue's requirement that the three read verbs report `handed-over`.
- **Pi live transcript fallback may move after the brief is written.** When the
  archive is not yet complete the brief names the checked live path; a live
  supervisor may archive and remove it later, leaving the archived evidence path
  in the run record. Waiting for archive would block a crashed worker whose
  supervisor is gone.
