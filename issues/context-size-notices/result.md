# Result: tell the parent when a worker's context passes a size

`run wait` now returns `data.outcome: "context-size"` (exit `5`) when a live
worker first passes an unreported token threshold. The per-run
`context_size_notice` carries `threshold`, `tokens`, `window` when known,
`model`, `turns`, `observed_at`, growth over the last while
(`growth_tokens`, `growth_secs`, `growth_tokens_per_minute`), `last_commit_at`
from the recorded worktree, compaction state (`compacted`, `compacted_from`) and
a short hint. Defaults are 300,000, 500,000 and 700,000 tokens, configurable
under `[context] thresholds`; model windows can be supplied under
`[context.windows]`. A window smaller than the largest threshold replaces
thresholds at or above it with one last notice at 85% of the window.

Each threshold is delivered once per worker attempt across new waits, concurrent
waiters and supervisor restarts. Delivery is durably claimed by a
`node.context_notice` event under the exclusive run lock; an unreported notice
waits for the next `run wait`. After a compaction the size drops and
`compacted_from` shows the earlier peak while delivered thresholds stay
delivered, so growing back past an old threshold does not report it again.

`run show` and `run list` carry `context_size` for every run: `known: false`
and null tokens when unknown, never zero. On schema 5 the new node fields
(`context`, `claude_transcript`) are optional; the new event kinds are
`worker.context`, `worker.claude_transcript` and `node.context_notice`.
The worker is never stopped, compacted, limited or told anything; `--terminal`
ignores context notices like other non-terminal attention and
`--fail-on-error` does not grade them. Details are in
[CONTEXT-SIZE-NOTICES](../../docs/CONTEXT-SIZE-NOTICES.md).

## Proof

- Unit tests in `src/run/context.rs` cover Pi and Claude parsing, last-call
  component sums, turn counts, the bounded tail against a 1 MiB-plus file with
  a long line, compaction, growth arithmetic, the 85% small-window rule and
  explicit unknown fields.
- `tests/context_size.rs` runs a scripted Pi worker and a scripted Claude worker
  in an isolated `TASKFLEET_HOME` and scratch repository through real native
  materialization and a real supervisor. Each crosses two thresholds and each
  wait returns its own `context-size` notice (thresholds 100 and 200, 250 tokens
  at the second, model, turns and window/unknown fields); the Claude run records
  the transcript path through the real `claude-hook` path. It also proves that a
  threshold passed before any wait is delivered by the next wait, that a new wait
  does not repeat it, that two concurrent waiters see it exactly once, and that
  compaction prevents a repeated threshold while growth and last-commit time
  appear in the notice.
- One real cheap Pi worker (`deepseek-flash`, `--print`) ran in an isolated
  `TASKFLEET_HOME`, scratch Git repository and private tmux/workmux doubles. Its
  first model call measured 7,202 tokens (`deepseek/deepseek-flash`, 1,000,000
  configured window, 1 turn) against a 1,000 threshold and `run wait` returned
  exit `5` with the notice while the worker was still running. The run was then
  cancelled and left no process behind; the host Taskfleet home and other runs
  were untouched.
- A home with 100 finished runs was measured with the release binary before and
  after the change (30 alternating runs each after warmup): `run list --json`
  median was 29.16 ms before and 28.06 ms after, because list only reads the
  persisted node field and performs no session-file reads.

## Limits

- Pi reads the bounded tail (last 1 MiB) of the run-bound Taskfleet transcript
  on the supervisor's existing tick; Claude reads the bounded tail of the
  transcript path its hook reported. `turns` counts distinct valid assistant
  model calls in that tail (Claude's repeated content-block lines for one call
  count once) and is null when the session exceeds the tail window.
- Codex terminal workers are not admitted by current profile selection, and the
  structured Codex flow publishes cumulative thread usage rather than a last
  call's context; its `context_size` is therefore explicit unknown unless a
  `worker.context` observation exists. Older records also report unknown rather
  than reconstructing from archives.
- `window` is known only from the session record or `[context.windows]`; growth
  uses at most the last 15 minutes of recorded observations.
- The durable claim is written before the envelope is printed: a crash between
  the append and the output can lose that one notice, in exchange for never
  reporting a threshold twice.
- Notices apply to live terminal-transport workers observed through the
  supervisor; a worker that exits before the next tick does not wake the wait,
  though an older sample can still be shown by `run show`.

An independent Claude review of the diff found five candidates. Four were fixed
and covered by tests: the supervisor no longer rewrites an unchanged observation
after reducer-inferred compaction; resident rounds carry context and transcript
attempts forward so already-reported thresholds are not repeated; Claude turns
count distinct message ids and truncated tails report unknown turns; and the
last-commit notice excludes the base commit and runs git after releasing the
lock. The fifth (one threshold per wait and exit-5 precedence) is a deliberate
reading of the brief, recorded below.

## Decisions for later review

- **Schema 5 stays at 5 with optional node fields.** `context` and
  `claude_transcript` are optional and carry no lifecycle, merge or teardown
  authority. An older writer admitted beside a newer one can drop them, which
  falls back to unknown size and may repeat a notice; it cannot change status.
- **Context observation rides existing flows.** No new poller or telemetry
  protocol change: the supervisor's existing tick reads only a changed session
  file, and Claude's hook records the exact `transcript_path` from its native
  payload. Worker telemetry v1 remains activity-only.
- **The wait outcome is exit 5 and an additive field.** Old callers see a
  non-zero exit code (`5`) and `data.outcome: "context-size"`, so they cannot
  mistake the notice for completion; `context_size` on show/list is additive.
- **A small window gets configured thresholds below 85% plus the 85% notice.**
  This drops thresholds that would fire at or after the window rather than
  emitting both a late token threshold and the last notice.
- **Compaction is detected as a drop below the earlier peak (or Pi's explicit
  `tokensBefore`), and thresholds are never reset for the attempt.** Shown as
  `compacted: true` with `compacted_from`.
- **The real-worker proof used a `--print` Pi profile with a sleeping tool
  call.** A `--print` Pi turn without a tool exits quickly, which can beat the
  one-second supervisor tick; production interactive Pi workers stay alive
  through the observation window.
- **One wait delivers one threshold.** The brief's "when a worker first passes
  a threshold" and "the parent then starts a new wait" are implemented
  literally: crossing several thresholds while nobody waits costs one immediate
  exit-5 wait per threshold, each carrying the current size. A combined notice
  could report the highest threshold and mark lower ones delivered if parents
  prefer one wake.
- **A context notice is not graded as a failure and takes precedence over a
  same-poll terminal sibling in `--all`.** The run outcomes still carry that
  sibling's status and error, and the next wait sees it. Changing precedence
  would let an old caller mistake exit 0 for completion while a live worker had
  only a notice settle it.
- **Last commit is measured after the recorded base OID.** A worker with no
  commit after its fork point reports `last_commit_at: null`, and the git probe
  runs after releasing the notice-claim lock.
