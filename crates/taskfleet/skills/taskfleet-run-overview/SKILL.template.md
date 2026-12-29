---
name: taskfleet-run-overview
description: Read the output of `taskfleet run list`, `taskfleet run show`, and `taskfleet run wait` to learn the true state of orchestrated agent runs (spinoffs, research, technical decisions, fan-outs) and what each state calls for. Use when asked about run status, when triaging an in-flight or stuck run, or before deciding whether to spawn, wait, salvage, cancel, or discard work.
version: 1
cli_version: "{{CLI_VERSION}}"
schema_version: 1
---

# taskfleet-run-overview

`taskfleet` owns the state of agent runs. Its read verbs expose every store
in the logical home, so no client needs to guess a record path or reconstruct
state from git, tmux, or a process table. The point of reading it is to answer honestly
what a run is doing, whether its work has landed in the source branch, and
what, if anything, somebody has to do next.

Three verbs cover it:

- `taskfleet run list` — every run, newest first by `created_at`. `--status`
  and `--kind` filter on exact values. `--repo <path>` (including `--repo .`
  from a subdirectory or a linked worktree) keeps the runs whose recorded
  source repository is the same git repository: main and linked worktrees
  match, an independent repository nested inside a checkout does not, and a
  run with no recorded repository never matches.
- `taskfleet run show <run-id>` — one run in full. Inside a worker worktree,
  `run show --current` resolves the owning run from recorded ownership; the
  run-id fragment in a branch name is not authoritative and can be ambiguous.
- `taskfleet run wait <run-id>…` — block until the listed runs settle, then
  emit one summary. Use it instead of a hand-rolled `run show` poll loop: the
  loop in the binary already handles backoff, the stuck shapes described
  below, and a default `6h` ceiling so a wedged run cannot block you forever.

Use `--output json` for one envelope or `--output jsonl` for one envelope per
line. `--output text` is for a human at a terminal; its wording is not a
contract.

## Parent wait and delivery

Use a plain blocking process:

```bash
taskfleet run wait <run-id> --output json
```

Start it through the parent harness's existing background-command/wake facility
when one exists, requesting a wake on exit, then continue independent work or end
the turn. No notification hook, desktop, or attached terminal is required. Do not
shell-background it, invent a callback transport, or poll `run show` for wakeups.
Without a wake facility, await the same blocking command with `--timeout`
shorter than the harness's foreground-command limit. On `timed-out`, establish
another bounded wait if continued waiting is appropriate; do not treat the
timeout as completion. If the harness kills the process without an envelope,
inspect `run show` once and re-establish the wait. Never promise an automatic
later message or interpret a killed observer as a failed worker. After a parent restart, inspect the
known run and establish a fresh wait if needed, rather than create a duplicate.

For unattended waits, add `--check-in 30m` (or a shorter interval within the
host's command budget). `outcome: check-in`, exit `4`, means the condition is
still unmet: inspect `data.runs[].progress_evidence` and establish a new wait.
Absent telemetry or prompt evidence is unknown, not health. This remains a plain
blocking command and requires no desktop or host-specific wake extension.

Read `data.outcome` and `data.runs[]`: timeout is not completion, and attention,
stall, awaiting-input, a worker's question, or `context-size` (exit `5`, a live
worker reached an unreported size threshold or the last notice at 85% of a known
window; `context_size_notice.kind` is `size` or `window-end`, and it names the
size, window, model, growth, turns and last commit) can settle a wait without a
terminal success. A `context-size` wake does not stop or limit the worker and is
neither completion nor failure: decide whether to let it finish, ask it to
commit and close, or replace it from its commits and notes, then start a new
wait. Pass `--ignore-context-notices` when the wait should continue past
notices: each notice is still written to stderr as a JSONL event when it
arrives, recorded as delivered, and collected in `context_size_notices` of the
final envelope, while the wait ends only on its normal condition, `--timeout`
or `--check-in`. Use the default when the parent wants a notice to wake it, and
the flag on a long wait whose notices are informational or that the parent has
decided not to act on. Weigh the notice rather than reacting to size alone: token prices differ
by up to a hundredfold between models, so a large context on a cheap worker is
no reason by itself to replace it, and what matters most is the room left in the
window when much work remains. Resolve that condition; a question (`asked: true`) is answered
with `taskfleet run answer <run-id> --ask <open_ask.ask_id> --choice <option>`
(or `--text`). If the option asks for a value, add `--text <value>` to the
same `--choice` command. Start the next wait only after `run answer` has
returned, not in the same batch of parallel tool calls: a wait started alongside
it reads the question before the answer lands and returns it again as open.
`--terminal` waits for the eventual terminal result but answers no decision. Then read `taskfleet run show <run-id> --output json` for the full
`data.report`, `landed`, `landed_method`, and `preserved_work`. A settled run,
clean worker exit, visible UI entry, or disappearing window is not merge proof.
Taskfleet's CLI and supervisor retain merge, reporting, and teardown authority.

## Runtime capabilities

Read sibling instructions through this harness's skill loader or file-reading
facility; no particular invocation tool is required. Bundled text is also
available with `taskfleet skill print <name>`. External review, Git-helper,
and session-saving skills mentioned here are optional unless the user or
repository mandates them. If absent, use ordinary Git, evidence-based self-review,
and repository-local handoff notes instead. A missing **required** review or
capability blocks completion and is disclosed, never claimed as run. Do not
install tools, change another user's configuration, or publish artifacts merely
to satisfy a skill reference.

## The envelope

```json
{ "schema_version": 1, "data": { ... }, "warnings": ["..."] }
```

`schema_version` is the envelope version this skill was written for. If you
see another number, the payload shapes below may no longer hold; tell the user
the skill and binary disagree rather than reading fields on faith. `warnings`
carries advisory conditions, such as a telemetry scan that could not complete;
pass them on, they never alter the canonical fields.

Failures print the same envelope shape with an `error` object to stderr and
exit non-zero. Branch on `error.code`, never on the prose message:
`run_not_found` (`run wait` alone says `unknown_run` for a well-formed id that
names no run), `node_not_found`, `invalid_run_id` for a malformed run id,
`invalid_value` for another bad argument,
`corrupt_state` for a state file the binary cannot read (including a state
schema newer than it supports; `expected.supported_schema_versions` lists what
it can read), and `corrupt_run` for a run directory that has been tampered
with.

## What a run row says

`run list` returns `data.runs[]`, and `run show` places the same row flat at
the top of `data`, so `data.status`, `data.supervisor`, and the rest read
identically from both verbs.

```json
{
  "run_id": "01HZ...",
  "kind": "spinoff | research | technical-decision | fan-out",
  "lifecycle": "autonomous | interactive",
  "status": "pending | running | done | handed-over | failed | cancelled",
  "title": "...",
  "created_at": "2026-06-12T10:30:00Z",
  "source_repo": "/path/recorded-at-create | null",
  "source_branch": "main | null",
  "worktree_path": "/path/to/worker/worktree | null",
  "harness": "pi | claude | null",
  "node_count": 1,
  "supervisor": { "pid": 65745, "state": "alive", "alive": true },
  "stalled": false,
  "stillborn": false,
  "attention_required": false,
  "awaiting_input": false,
  "open_discussion_count": 0,
  "startup_blocked": false,
  "no_progress": false,
  "turn_error": false,
  "telemetry_available": true,
  "telemetry_counts": { ... },
  "context_size": {
    "known": true,
    "tokens": 345000,
    "window": 1000000,
    "model": "provider/model",
    "turns": 12,
    "observed_at": "2026-12-24T12:00:00Z",
    "compacted": false,
    "compacted_from": null
  }
}
```

**`status` is the only progress field.** `done`, `handed-over`, `failed`, and
`cancelled` are terminal and frozen; `pending` and `running` are live.
`handed-over` is a completed handover, not a failure: the old worker ended with
a successful handoff report, its branch and worktree are kept for a successor,
and old on-disk readers still see the schema-5 terminal word `done` with the
added fields ignored. `lifecycle` looks like
a progress field and is not. It is recorded once, at `run create`, and says
whether the run is `autonomous` (the supervisor adjudicates the worker's exit
and tears down) or `interactive` (created with `--interactive`; the supervisor
never terminalizes it on its own and waits for an explicit `run merge` or
`run cancel`, so it can sit non-terminal indefinitely by design). An agent
once polled `lifecycle` for `completed` and hung forever. Read `lifecycle` to
know how a run is driven and `status` to know whether it is finished.

**`context_size`** is the default worker's last observed model context for Pi,
Claude and Codex workers: `tokens` is the last model call's input plus cache
read, cache write and output, not a sum over calls. Unknown is explicit
(`known: false`, `tokens: null`), never zero. After a compaction the size drops
and `compacted: true` names the earlier `compacted_from` size. The worker is
never stopped, compacted or told about this.

**`supervisor.state`** is the liveness of the per-run supervisor process.
`alive` is running. `dead` means a pid was recorded and is no longer that
process: the run is orphaned and `run reattach` revives it. `not-recorded`
means the supervisor never launched or was cleanly torn down after the run
finished; on a `pending` run with no nodes it is the stillborn signature, not a
finished run. `unreadable` means the pid file exists but cannot be parsed, so
nothing is proven either way. The boolean `alive` is kept for old consumers
and collapses the last three states, which is exactly the distinction a
recovery decision needs, so read `state`.

**Three ways a live run can be stuck.** Each is a typed verdict the binary
computes so you do not have to infer it from pids, panes, or branches, and
each has a different remedy:

- `stalled` — the supervisor is confirmed dead and nothing can roll the run
  up. `stillborn` additionally means it died before creating any worker node.
  `run show` and `run wait` flag both shapes; `run list` flags only the
  stillborn one, and only once the run is older than the create window, so a
  supervisor that died mid-run does not show as stalled in the listing.
  Remedy: `run reattach <run-id>` to revive the supervisor, or `run cancel`.
- `attention_required` — the worker exited cleanly but skipped `run merge`,
  so its node never went terminal. The supervisor may be perfectly healthy,
  which is why this is not a stall and `run reattach` does nothing for it.
  The `attention` object carries the worktree path, worker pid, pending age,
  and a `resume_hint`. Remedy: `run salvage <run-id>`, which verifies the old
  worker is gone (or fences it when you pass `--fence`) and drives `run merge`
  from the preserved worktree; or `run cancel`. When a run matches both this
  and a stall shape, attention wins and the stall flags are cleared, because
  the manual finish is the right fix.
- `awaiting_input` — a durable human-decision request from the worker or a
  Claude harness permission notification (not proof of process liveness). Bare
  Claude idle notifications are ignored: background work may still be running.
  `awaiting_input_detail.discussion_items[]` holds the questions with their
  options and recommended defaults. This is the one stuck shape whose answer
  belongs to a person, not to a command. New Claude launchers install local
  Notification hooks; they work even with absent ordinary telemetry. Hook-origin
  details have `source: claude-notification-v1`. Progress hooks clear only their
  own unmixed request; manual forks still need explicit resolution. No prompt is
  auto-answered. Existing runs, disabled hooks, auth/trust before session startup,
  and unsupported harness signals can remain unknown; use bounded check-ins.
  See `docs/CLAUDE-PROMPT-SIGNALS.md` for coverage and limitations.
- `startup_blocked` — a live autonomous Pi worker passed its PID handshake but
  has not reached its first turn within the startup grace (two minutes,
  `TASKFLEET_STARTUP_BLOCKED_GRACE_SECS`): its native transcript still holds
  only the header Taskfleet wrote. It is most likely stopped at an
  interactive startup prompt (trust, a session selector, authentication).
  `startup_blocked_detail` carries the attempt start, worker pid, and a
  `resume_hint`. Remedy: `run attach <run-id>` to see and answer the prompt,
  or `run cancel`. It is a read-time hint with the lowest precedence and
  never appears beside the shapes above; Claude workers and resumed resident
  rounds have no such signal, so its absence proves nothing.
- `no_progress` — a live autonomous Pi worker passed its first turn, its
  supervisor is alive and it has not exited, but its native transcript has not
  changed for the no-progress interval (two hours,
  `TASKFLEET_NO_PROGRESS_GRACE_SECS`). It may be hung (a stalled model request,
  a tool command that never returns), or it may be running one long tool call
  such as a multi-hour build, which writes nothing until it ends.
  `no_progress_detail.last_progress_at` says since when no progress has been
  seen, with `silent_secs`, worker pid, and a `resume_hint`. Look first with
  `run attach <run-id>`; if it is hung, steer it with
  `run message <run-id> <text>`, end a resident's round with
  `run interrupt <run-id>`, or lay it to rest with `run cancel` (unmerged work is
  preserved). It only informs: nothing is killed or failed, it clears by itself
  as soon as the transcript is written again, it never appears beside the
  shapes above, `startup_blocked`, or `turn_error`, and Claude workers have no
  such signal.
- `turn_error` — a live autonomous Pi worker's last model turn ended in an
  error (a provider refusal, overload past Pi's own retries, a dropped
  connection, or a rate limit) and no new turn started within a short grace
  (five minutes, `TASKFLEET_TURN_ERROR_GRACE_SECS`). Pi is alive, waiting at
  its prompt, and will not continue by itself. `turn_error_detail` carries
  `kind` (`model_error` or `rate_limit`), `error_message`, `errored_at`, the
  provider's `resets_hint` text for a rate limit when it gave one (display
  text, never parsed), and a `resume_hint`. Remedy: resume it with
  `run message <run-id> <text>` (for a rate limit, only after the limit has
  reset, or the message hits it again), or `run cancel` (unmerged work is
  preserved) and respawn on another profile. A failed tool call inside a
  continuing turn is not a turn error. It only informs, clears as soon as a
  new turn starts, outranks `no_progress`, and never appears beside the
  shapes above or `startup_blocked`; Claude workers have no such signal.
- `open_ask` — the worker asked its parent a blocking question with
  `taskfleet node ask` (ADR 0004) and waits for the answer; present only while
  one is open, and never on a run created with `--no-parent`
  (`manifest.no_parent: true`), where the worker is told nobody answers and
  `node ask` is refused. It carries `ask_id`, `question`, `options`, the worker's
  `default`, `asked_at`, `expires_at`, `remaining_secs`, `state` (`open`,
  `escalated` once the parent passed it to a person, or `expired` when the
  deadline passed and the worker takes its default), and a copyable
  `answer_hint`. The answer belongs to the parent agent, not to the person
  directly: `run answer <run-id> --ask <ask_id> --choice <option>` (or
  `--text` / `--body-file`, with `--decided-by person` when the person decided)
  releases the worker. Use `--choice <option> --text <value>` in one call when
  the option asks for a value: `node ask` returns both in `data.take` and
  `data.answer` as `Choice: <option>`, a blank line, then the supplied text.
  There is no separate `data.choice` for this reply. Use `--body-file` by itself.
  `run escalate <run-id> --ask <ask_id> --extend 4h`
  keeps it open longer while you ask. A question is not `awaiting_input`.
- `last_ask` — how the most recent question ended: `outcome` `answered`,
  `timed_out` (`took_default: true`: the worker continued on its default), or
  `cancelled` (the node ended first), with the answer and `decided_by` when
  answered. A late `run answer` is refused with `ask_closed` and names the
  default taken.

## What `run show` adds

Under the flat row, `data.manifest` carries the recorded facts
(`schema_version`, `updated_at`, `source_repo`, `source_branch`,
`worktree_root`, `harness`, `selection`, `parent_run_id`, `parent_node_id`,
`predecessor_run_id`, `successor_run_id`, and the same `status` as the flat
row; the chain fields are omitted when absent), `data.counts.nodes` the node count,
and `data.telemetry[]` per-node advisory activity that never changes status.
The computed fields are the ones decisions turn on:

- `landed` / `landed_method` — whether the worker's committed content is in
  the source branch. `git-verified` means patch-id equivalence against the
  current source tip, which survives a rebase on the caller's side;
  `report-marker` means only the recorded merge says so; `successor-merged`
  means a successor in the continuation chain landed (the predecessor's
  commits may have been rewritten, so the link decides); `unverified` means
  neither could be established. Trust this over your own `git merge-base`
  reasoning.
- `report` — the terminal worker report, present only for a single-node run
  and only once its worker has reported. A bundled fan-out is a set of
  single-node runs: the driver run's report is the batch verdict with one
  `discussion_items[]` entry per unit that did not complete, and each child
  run carries its own report, read with `node show <child-run-id> n-0001`.
  On any node, `data.report` and `data.last_report` carry the same value. `run wait` folds only a report's
  `summary` in; the full `discussion_items`, `spinoff_proposals`, and
  `wrap_up_recommendations` arrays are on `run show` and `node show`.
- `recoverable_work` — on a `failed` run, the block the supervisor stamps when
  the dead worker's branch has commits ahead of source, so salvageable work is
  visible without running `git log` yourself.
- `false_failed` — present only when the run is `failed`, git verifies its
  content is in source, and no `run merge` is on record: the worker merged
  with raw git and then died. It is a hint, never an auto-success; the run
  stays `failed` until `run salvage <run-id>` records the merge through the
  real merge machinery (idempotent against content already integrated) and
  terminalizes it to `done`. Finishing a run with raw `git merge` is what
  creates this state: it bypasses the recorded merge transaction, so the
  run's own history cannot tell that the work landed.
- `preserved_work[]` — always present; the current inventory of worktrees and
  branches still on disk for terminal nodes, with `cleanliness`,
  `unmerged_commits`, `verification`, and a `reason`. They exist because
  teardown deliberately keeps unmerged, uncommitted, or unverifiable work
  instead of deleting it, so a cancel or a crash never silently loses an
  agent's edits. An empty array means nothing is retained. A non-empty row is
  not a success signal and is not disposable just because the run was
  cancelled.
- `context_size` — the default worker's last observed context size, window when
  known, model, turns, observation time and compaction state; unknown is
  `known: false` with null token count, never zero.
- `evidence` — archived Pi transcript and pane artifacts for a single-node
  run's worker, with an explicit `pending | failed | complete` status.

```bash
# skill-example-ci: skip (the parser validates CLI argv, not shell pipelines)
taskfleet run show "$run_id" --output json | jq '.data.report'
# Node-level projection-compatible probe:
# skill-example-ci: skip (the parser validates CLI argv, not shell pipelines)
taskfleet node show "$run_id" n-0001 --output json |
  jq '.data.report // .data.last_report'
```

## What `run wait` returns

Waiting can cover several ids, so its shape differs from `run show`:
`data.outcome` is `condition-met`, `timed-out`, `check-in`, or `context-size`,
and per-run results are in `data.runs[]` (`run_id`, `status`, `merged`,
`report_only`, `landed`, `landed_method`, `stalled`, `attention_required`,
`awaiting_input`, `startup_blocked`, `turn_error`, `no_progress`,
`context_size_notice`, `context_size_notices`, `preserved_work`, plus
`summary`, `error`, `attention`,
`awaiting_input_detail`, `startup_blocked_detail`, `turn_error_detail`,
`no_progress_detail`, `asked`, `open_ask`, `last_ask`, and `recoverable_work`
when present). There is no `data.status`; read the runs array. Read `outcome`
first: `timed-out` is not completion, and the field is authoritative even when a
pipeline swallowed the exit code. Exit codes are `0` condition met, `1` usage or
unknown run, `2` timeout, `4` explicit check-in (still unmet), `5` context-size
notice (not completion and not an error), and `3` under `--fail-on-error` when
a settled run did not finish `done`, or finished `done` without a recorded
`run merge` (`report_only`) while still holding `preserved_work`.

A `context-size` outcome (exit `5`) means a live worker reached an unreported
token-size threshold (defaults 300,000, 500,000 and 700,000; configurable under
`[context]`) or the one last notice at 85% of a known window. Each notice is
reported once per worker across new waits, other waiters and supervisor restarts;
a notice nobody waited for is delivered to the next wait. When several are
pending, one wait reports the highest and counts the lower ones as given.
`context_size_notice` carries `kind` (`size` or `window-end`), `threshold`,
`tokens`, `window` when known, `model`, `growth_tokens`, `growth_secs`,
`growth_tokens_per_minute`, `turns`, `observed_at`, `last_commit_at`,
`compacted_from` and a `hint`. The worker keeps running untouched. Weigh the
notice rather than reacting to size alone: token prices differ by up to a
hundredfold between models, so a large context on a cheap worker is no reason by
itself to replace it, and what matters most is the room left in the window when
much work remains. Let a nearly finished worker finish; ask a Pi or Claude
worker to commit and close with `run message` and the handoff contract; or
replace it with a successor from its commits and notes (`run create
--continue-from`). Then start a new wait. `--terminal` ignores context-size
notices like other non-terminal attention. With `--ignore-context-notices`, a
context-size notice does not end the wait in either mode: each notice is
claimed as delivered once, written to stderr immediately as one JSONL event
`{"event":"context-size-notice","run_id":"...","context_size_notice":{...}}`,
and collected in the run's `context_size_notices` array in the final envelope
(the singular `context_size_notice` remains the notice that ends a default
wait). The wait ends on its normal condition, timeout or check-in, and works
the same with `--any`, `--terminal`, `--timeout` and `--check-in`; a notice and
a settlement in the same poll are both recorded. Use the default when the
parent wants the first notice to wake it, and the flag when the wait should
continue past notices on a large-window or cheap worker or when the parent has
decided not to act on them.

For bounded overnight visibility, add `--check-in 30m`. This returns once after
that interval with `outcome: check-in`, exit `4`, if the requested condition is
still unmet. It is neither timeout nor completion: inspect the facts and reinvoke
the same wait to continue. A met condition wins; timeout wins an equal deadline.
`data.waited_ms` measures this wait. Each run's `progress_evidence` adds run age,
node projection update time, attempt and advisory telemetry (including absent or
stale). File-change, commit and pane evidence are explicitly unavailable, not
sampled; a projection timestamp is not proof of work. A missing prompt signal is
unknown, not a healthy worker. This needs no tmux client, browser, or wake API in
the parent environment and works with the same host-neutral waiting guidance above.

A run *settles* the wait when it goes terminal or when it can no longer
progress on its own: stalled, attention-required, or awaiting input past a
short grace. A startup-blocked worker settles a default wait once a grace
has passed since the later of the worker's start and the wait's own start,
so waiting again after a wake does not return at once; it grades as an
error under `--fail-on-error`. A `no_progress` worker settles a default wait
the same way, once the interval has passed since the later of its last
transcript write and the wait's own start; a re-wait in the same silence is
woken again only after another full interval. A `turn_error` worker settles
a default wait the same way after its short grace (five minutes), with
`error` naming whether it was a model error or a rate limit. An open worker question settles it at once, with no grace:
`asked: true` and `open_ask` say what to answer. That is not an error and
never trips `--fail-on-error`; answer it (or escalate it) and wait again. An
escalated or expired question does not settle the wait. A named resident run also settles, at once, when its worker
reports a round: `round_reported: true` and the round summary in
`resident.last_round`. That is not an error and never trips
`--fail-on-error`; land the round (`run land <run-id>`) and send the next
message (`run message <run-id>`), or finish it with `run merge`. A round the
parent stopped with `run interrupt` settles the same way with
`round_interrupted: true` as well (`resident.last_round.interrupted`): the
worker did not finish it, so send the next message before landing. A settled run can therefore still be `pending` or `running`; that
is the wait telling you it needs a hand, not a defect. `--any` returns on the
first settled run; `--all` (the default) waits for every one.

If the pre-launch model resolver refuses a Pi resident's next round, the
prior report and work are still available. Once the caller chooses an allowed
pair, resend the message with `--round-model provider/model --idempotency-key <key>`.
A policy refusal does not consume the key. Once accepted for launch, the same
key never launches again; `resident_resume_unknown` means no resume was recorded,
not that nothing was sent. If the original command ended without recording an
outcome, a new key cannot resume this resident. Inspect the launch evidence and
verify the worker is gone before landing preserved work or cancelling the run.
`run show --json` exposes the explicit choice for
the latest started round at `data.resident.round_model`. The next round without
that flag uses the usual selection again.

If you have already received the attention signal and need the eventual
terminal result, use `--terminal`: it ignores non-terminal attention (including
an already-escalated open decision and worker questions) for settling, but still shows current hints
in `data.runs[]`. It does not resolve the decision for the worker. `--any --terminal` returns when the first
run is terminal; `--fail-on-error` grades terminal outcomes, not an unfinished
sibling's attention signal. Timeout still exits `2`.

```bash
taskfleet run wait "$run_id" --output json |
  jq '.data | {outcome, runs: [.runs[] | {run_id, status, summary}]}'
```

## Acting on what you read

Reading is free. The follow-up verbs differ in what they put at risk, and that,
rather than their category, decides how much care each deserves.

- `run cancel <run-id>` stops a run and preserves both committed and
  uncommitted work. Add `--reason "<why>"` (for example a hang you observed)
  so a later reader can tell why it ended: it is recorded as `reason` on each
  cancelled node's report and shown as `cancel_reason` in `run show` and
  `run list`. A stuck unit of a bundled fan-out is its own run and is
  cancelled by its own run id; the driver sees it settle as `cancelled`. The
  `--node <id>` form cancels one live node of a multi-node run, preserving its
  branch, while the run stays live until every sibling settles.
  Re-cancelling a `cancelled` run, or a node that is already terminal, is a
  no-op success; a `done` or `failed` run is refused with
  `run_already_terminal`. Plain cancel also names live child runs in its reply
  without stopping them. Add `--with-children` to stop every live run started
  from it by `created_by_run_id` or `parent_run_id` at any depth: each run is
  closed to new starts before its worker is stopped, and the reply lists each
  run with its title and outcome (`stopped`, `already_ended`, or `not_stopped`).
  It exits non-zero while any run is not stopped, repeating converges, and
  `--dry-run` shows the tree without changing it. Cancel refuses with
  `merge_in_progress` while a merge transaction is pending, including while its
  driver waits for the merge lock; after the merge lands or its dead driver is
  recovered, repeat the cancel. Cancelling costs nothing but the worker's
  remaining time.
- `run reattach` only restarts a supervisor. `run salvage` changes the source
  branch, which is the sanctioned way to land work; `--dry-run` shows what it
  would do first. Never finish a run with raw git in its place.
- `run discard <run-id> --reason "..."` permanently deletes one failed,
  cancelled, handed-over, or done node's retained worktree and branch after
  recording who authorized it and why. It is the only follow-up here that
  destroys work: verified dirty work and a worktree with populated submodules
  need `--force`, more than one retained node needs `--node`, and unverifiable
  ownership or git state is refused outright. A predecessor whose successor
  chain has landed is discarded without `--force` even when its worktree holds
  uncommitted leftovers; the output reports `force_required: false`. Read the `preserved_work` row, run
  `--dry-run --output json`, and decide whether anything should be harvested
  by hand before you commit to it; on a `done` run, first confirm where the
  delivery went. Discard leaves the run's status and `landed` truth
  unchanged, and a repeated `run cancel` is not a discard.

```bash
taskfleet run discard <run-id> --reason "superseded" --dry-run
# For a selected dirty row:
taskfleet run discard <run-id> --node n-0002 --reason "superseded" --force
```

When a run is `handed-over` (or failed/cancelled and a successor is wanted),
create its successor with `taskfleet run create --continue-from <run-id>`. The
brief is composed from the original brief, the handoff message, the old branch
and leftovers, and the old session file; the successor starts at the old
worker's last commit and merges into the original source branch. Repeating the
command returns the same successor, and it refuses while the old worker is
alive.

Before spawning more work, list what is already running: a second fan-out on
the same scope competes with the first for the same files, so resume or wait
instead. When a run is `failed`, its cause is in the event log
(`taskfleet event tail <run-id>`); quote it rather than guessing.

## Install or upgrade `taskfleet`

This skill was installed for `taskfleet {{CLI_VERSION}}`. On the
first invocation in a session, run
`taskfleet version --output json`, compare `.data.version` to
`{{CLI_VERSION}}`, and:

- **Missing**: tell the user to install through a published distribution channel
  outside this repository workflow, then stop.
- **Older**: tell the user the skill expects `{{CLI_VERSION}}` and suggest
  upgrading via the channel they originally used
  (`brew upgrade open-habitat/taskfleet/taskfleet` or the shell installer),
  then stop; the `run list` / `run show` / `run wait` payload shapes may have
  changed.
- **Newer**: tell the user the installed skill is stale and stop. Refreshing
  installed bundled instructions is published-tool maintenance outside
  repository work; never run `skill install` as part of this workflow.
- **Equal**: proceed.
