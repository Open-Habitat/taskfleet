# Context-size notices for workers

`run show` and `run list` carry the default worker's last observed model
context at `data.context_size` (or `data.runs[].context_size`), and `run wait`
returns a notice of its own when a live worker first reaches an unreported
size threshold or the last notice near the end of its known window. The worker
is never stopped, compacted, limited or told anything.

## Read surface

`context_size` is always an object. Unknown is explicit, never zero:

```json
{
  "known": true,
  "tokens": 345000,
  "window": 1000000,
  "model": "provider/model",
  "turns": 12,
  "observed_at": "2026-12-24T12:00:00Z",
  "compacted": false,
  "compacted_from": null
}
```

`tokens` is the last model call's input, cache read, cache write and output
together, not a sum over calls. `window` is the window reported by the session
or configured for the model; it is null when unknown. `compacted` is true while
the current size remains below the earlier peak named by `compacted_from`.
For a run with no recorded observation, `known` is `false` and the other fields
are null/false.

Pi reads the bounded tail of the run-bound Pi transcript Taskfleet already owns
for the current attempt (`Node::evidence`). Claude reads the bounded tail of the
native transcript path Claude Code reports to Taskfleet's own hook payload
(`transcript_path`), recorded as the optional `claude_transcript` node field.
Reading is bounded to the last 1 MiB of the session, so a 149 MB file or a
multi-kilobyte line stays cheap. Each observation rides existing flows: the
supervisor's existing tick reads only a changed session file, and Claude hooks
record the exact path. No new poller process or telemetry contract change is
introduced; worker telemetry v1 remains activity-only and telemetry never
changes run truth.

Terminal Codex workers are not admitted by current profile selection, and
structured Codex's available token notice is cumulative thread usage rather
than a last-call context measurement. A Codex worker therefore reports
`context_size.known: false` unless a `worker.context` observation is recorded
for it. Older records likewise remain unknown rather than being reconstructed
from a session file.

## Threshold notices and `run wait`

Defaults are 300,000, 500,000 and 700,000 tokens, configurable in
`<TASKFLEET_HOME>/config.toml`:

```toml
[context]
thresholds = [300000, 500000, 700000]

[context.windows]
"provider/model" = 1000000
```

Thresholds are token counts, not window shares. Every worker whose window is
known also gets one last notice at 85% of it, besides the configured thresholds
below that point; a configured threshold at or above 85% is replaced by the
last notice. Invalid thresholds or windows fail with `invalid_config`.

A live worker with an unreported notice ends a default `run wait` with
`data.outcome: "context-size"` and exit code `5`. When several notices are
pending, one wait reports the highest and counts the lower ones as given. The
per-run `context_size_notice` carries:

- `kind`: `size` for a configured token threshold, or `window-end` for the last
  notice at 85% of a known window;
- `threshold`, `tokens`, `window`, `model`, `observed_at`;
- `turns` is the count of distinct valid assistant model calls in the bounded
  tail and is null when the session is larger than the tail window;
- `growth_tokens`, `growth_secs`, `growth_tokens_per_minute` over at most the
  last 15 minutes of observations (null when there is no earlier observation);
- `last_commit_at` from the last commit after the worker's recorded base in the
  worktree, or null when the worker has not committed;
- `compacted` and `compacted_from`;
- a one-line `hint`.

Each notice is reported once per worker attempt, across a new wait, a
concurrent waiter, or a restarted supervisor. The notice and every lower
pending threshold it counts as given are claimed durably in the node projection
(`node.context_notice`) when delivered. A notice nobody waited for remains
pending and is delivered to the next wait. After a compaction the size drops
and the delivered thresholds are not reset, so growing back past an old
threshold does not report it twice.

`--terminal` ignores context-size notices like other non-terminal attention,
and `--fail-on-error` does not grade a notice as an error. The outcome is not
completion; the worker is still pending/running and the normal settle conditions
keep their meanings.

### Waiting past notices

A caller that does not want each notice to end the wait passes
`--ignore-context-notices`. The wait then continues to its normal condition,
`--timeout` or `--check-in`, and every pending notice is still delivered once:

- as it arrives, one JSONL event to stderr:
  `{"event":"context-size-notice","run_id":"...","context_size_notice":{...}}`;
- as an entry in that run's `context_size_notices` array in the final envelope
  (empty and omitted when no notice arrived during the wait; the singular
  `context_size_notice` remains the notice that ends a default wait);
- durably claimed through `node.context_notice`, so no later or restarted wait
  tells the same threshold again.

The flag works with `--any` on several runs: a notice never counts as the one
settled run, and every run's pending notice is still claimed before a
settlement returns the wait. With `--terminal` it delivers notices while waiting
only for terminal status, where a plain `--terminal` leaves them pending. A
notice and a settlement or deadline in the same poll both happen: the notice is
claimed and told, and the envelope carries it alongside the settlement or
timeout/check-in outcome. Without the flag the default stays as described
above: exit `5`, `data.outcome: "context-size"`, one notice in
`context_size_notice`. Use the default when the parent wants a notice to wake
it; use the flag when a long wait should continue past notices the parent has
decided not to act on, for example on a cheap large-window worker.

### What an older caller sees

The notice is additive and optional in `run wait`; older callers see exit code
`5`, which is neither `0` completion, `2` timeout, `3` settled failure nor `4`
check-in, and `data.outcome: "context-size"` instead of a known outcome. An old
caller must therefore treat it as non-completion and inspect `data.runs[]` or
`run show`. `--ignore-context-notices`, the stderr JSONL event and the
`context_size_notices` array are opt-in and additive; a caller that does not
pass the flag sees the old shape. `context_size` is an additive field on `run show`/`run list`, and
`kind` is an additive field on the notice; old callers ignore both. State schema 5 gains only optional node fields (`context`,
`claude_transcript`); an older writer that drops them falls back to reporting
the size as unknown and could re-report a threshold, never changing lifecycle
or teardown authority.

## What a parent weighs

Let a nearly finished worker finish; ask a Pi or Claude worker to commit and
close with `run message` and the handoff contract; or replace it with a
successor from its commits and notes (`run create --continue-from`). Two facts
from use matter more than the raw size: token prices differ by up to a
hundredfold between models, so a large context on a cheap worker is no reason by
itself to replace it; and what matters most is the room left in the window when
much work remains.
