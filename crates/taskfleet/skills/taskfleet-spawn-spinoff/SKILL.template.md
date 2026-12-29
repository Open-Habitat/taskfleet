---
name: taskfleet-spawn-spinoff
description: Create one autonomous spinoff run directly with `taskfleet run create --kind spinoff`, the minimal spawn primitive for an agent that already has a self-contained brief and wants a focused task done in its own git worktree and merged back with no interactive review. Use when spawning a fire-and-forget sub-task from plain task text. For issue-driven spawns, profile routing, or a driver spawning children, use `worktree-spinoff` instead.
version: 1
cli_version: "{{CLI_VERSION}}"
schema_version: 1
---

# taskfleet-spawn-spinoff

A spinoff is one autonomous agent in its own git worktree, doing one
well-scoped task and merging itself back into the branch it was spawned from
with `taskfleet run merge`. Nobody reviews it while it runs. This skill is the
smallest way to launch one: you already have the task in words, and
`taskfleet run create --kind spinoff` turns it into a supervised run. The brief
you write is the only conversation the worker will ever have with you, and its
terminal report is the only thing you hear back, so most of the work here is
writing that brief well and telling the caller honestly how they will learn
the outcome.

The workflow built on top of this primitive, with issue lookup, the
configured-profile selection, driver mode for `/fan-out`, and the issue-closing
contract, is `worktree-spinoff`. Reading run state afterwards is
`taskfleet-run-overview`, and the closing call in full detail is
`worktree-merge`. If the run / supervisor / node vocabulary is new to you,
read `taskfleet-overview` first. The binary's `--help` describes every flag;
this skill covers what the help text cannot.

## Repository tracker (optional)

Use issuectl only when **both** repository instructions or an issuectl schema
establish that this repository uses it **and** its CLI is available. A directory named `issues/` alone may belong to another tracker;
check the repository policy before treating it as issuectl storage. This probe
checks the conventional schema-backed case from the repository root:

```sh
# issuectl-capability-probe
if [ ! -f issues/.schema.yaml ]; then
  printf 'tracker-not-used\n'
elif command -v issuectl >/dev/null 2>&1; then
  printf 'issuectl-ready\n'
else
  printf 'issuectl-cli-missing\n'
fi
```

For a documented issuectl tree without that schema path, verify configuration
by reading repository instructions or tracker files, not by running issuectl
against an unidentified `issues/` tree. Check CLI availability separately.
Do not install or initialize a tracker. Without both capabilities, use the free-text task and committed
repository artifacts; skip issue lookup, mutation, closure, trailers, and DAG
commands. If an explicit issue-driven request requires unavailable tracker data
or a required mutation, report that prerequisite and stop before spawning;
do not silently reinterpret a slug or hand-edit tracker metadata. A CLI command
failure in an enabled tracker is an error, not permission to switch modes.
`issuectl-cli-missing` is a disclosed missing capability, not proof that the
repository is tracker-free. If repository policy requires tracker scheduling or
writes for this task/stint, stop; only policy-permitted free-text work may use
the no-issuectl path. Record follow-up findings in the native report's
`spinoff_proposals` or `discussion_items` instead of creating tracker files.
State this capability result as a fact in every worker brief; it does not relax
the generated policy on how an issue, if filed, must be created.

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
stall, awaiting-input, or a worker's question can settle a wait without a
terminal success. A `context-size` notice (exit `5`) also settles a default wait
without being completion or failure; pass `--ignore-context-notices` to keep
waiting while each notice is still written to stderr as a JSONL event when it
arrives and collected in `context_size_notices` of the final envelope. Resolve
that condition; a question (`asked: true`) is answered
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

## What is at stake

**The source branch.** `run merge` rebases the worker's branch onto the run's
recorded source branch and merges it there. With `--source-branch` the
worktree forks from that branch and it becomes the recorded merge target.
Without it the worktree forks from whatever is checked out where you run
`run create`, and that branch is recorded from git's own record of the branch
creation; a detached HEAD leaves the source unrecorded, and `run merge` then
falls back to whichever of `main` / `master` it finds. Spawn from a real
branch or name one. `run merge` is also the only success truth taskfleet
accepts: a worker that finishes and skips it has delivered nothing as far as
the caller can tell, and the run sits non-terminal with
`attention_required: true` until an operator salvages or cancels it.

**The worker's work.** Preserving work is the supervisor's job, not the
worker's: a blocked report, a failure, or a cancel leaves the branch and
worktree in place for a human to harvest. The real loss is a run that never
terminalizes at all. It stays alive, the worktree dangles, and anything
waiting on it waits forever. That is why the brief ends with exactly one
terminal path.

**A worktree made by hand.** A branch created with `workmux` or `git worktree`
directly has no supervisor and no run: nothing tears it down, nothing reports
it, and `run wait` / `run show` never see it. Spinoffs go through `taskfleet`
for that reason.

**The user's attention.** The worker cannot ask follow-up questions, and a
brief that misreads the task costs a worktree and a merge cycle. If the goal,
the context, or what "done" means is genuinely missing from the request, one
question before spawning is cheaper than that. Everything else, the title,
the placement, the profile, is a routine call: make it, say what you chose,
and continue.

## Handing over to a successor

When a worker's context is near its window and the whole remaining job is larger
than the handoff (about ten turns for a worker at 500,000 tokens), it can stop
at a safe point with a successful `node report` carrying
`"outcome": "handed-over"` and a `"handoff_message"` (what is done, what comes
next, what is unfinished or uncertain; no length limit). Finish the current
piece if that is about five turns; otherwise commit it unfinished and say so. If
the remaining job is smaller than the handoff, finish and merge normally — a
handoff is not worth it near the end.

The parent creates the successor with
`taskfleet run create --continue-from <old-run-id>` (add `--task` or
`--prompt-file` for its own note, `--profile` for another profile). Taskfleet
composes the brief from the original brief, the handoff message when present,
the old branch and commits, uncommitted leftovers in the old worktree (named,
not copied), and the old session file with cut-line commands; it checks that
file exists and says unknown when the harness or path is unknown. The successor
starts from the old worker's last commit and merges into the original source
branch. The command refuses while the old worker is alive, returns the same
successor when repeated, and works when the old worker crashed or was cancelled
without a message. The brief tells the new worker that facts win over the
message. `run show` links `predecessor_run_id` and `successor_run_id` both ways;
after the successor lands, `run show` reports the predecessor `landed` with
`landed_method: "successor-merged"`, and its preserved copy can be discarded
without `--force`.

## The brief

`run create` prepends generated run context to every worker prompt, whether
it arrived as `--task` or `--prompt-file`: the exact run id, the
`run show --current` ownership resolver, and the issue-filing boundary
(worker-filed issues go through `issuectl intake file` and are born unlaned).
That generated policy is authoritative over later brief text, so do not
restate or weaken it. Everything else the worker needs is yours to supply:

- **Goal.** One sentence on what to deliver.
- **Context.** Files, modules, constraints, with relative paths quoted. The
  worker starts from a fresh worktree of the source branch and knows nothing
  of your conversation.
- **Done criteria**, concrete and verifiable. Copy the repository's exact
  green-gate commands rather than paraphrasing them: a looser build or warning
  policy passes in the worktree and turns the source branch red. A missing
  prerequisite is something the worker reports, not something it installs
  globally.
- **Quality bar.** Unless the request mandates one, the
  worker chooses and explains review depth after the final diff. Primary
  evidence comes first: sources, deterministic tests, the repository gates.
  One focused review of the final diff is the default ceiling for bounded
  work, and a mechanical, well-tested change may need none. A panel, repeated
  reviews, or a broader independent review need a concrete reason recorded in
  the brief or the report: security or privacy, destructive or
  concurrency-sensitive behaviour, architectural breadth, hard rollback, weak
  tests. Adequate existing evidence is reused unless the risk surface changed.
- **The closing recipe and the disclosure contract.** Copy the closing
  commands and copy the disclosure contract below into the brief. The report
  shape is an interface the supervisor and the caller parse, so it has to be
  exact.

A brief longer than about 2 KB, or one with awkward shell quoting, goes in a
temp file passed as `--prompt-file`. The CLI copies it into the run directory,
so the temp file can go once `run create` returns.

### How the worker closes

The worker takes exactly one terminal path. Completed, mergeable work goes
through `run merge`, which rebases and merges the branch and submits the
terminal report stamped `via: "explicit-merge"` in one call; the supervisor
then removes the worktree, tmux window, and branch within a second or two,
and the worker's session ends as its window closes. Work blocked by a
required failure does not merge; it submits a direct `success: false` report
through `node report`, which preserves the branch and worktree for a human.
Taking neither leaves the run alive and the worktree dangling; taking both
confuses the record.

The run id is in the generated run context at the top of the worker's
prompt. If a generic recipe has to recover it, the durable ownership record
is the source, never the branch name, whose short fragment is display
metadata that can repeat:

```bash
run_id="$(taskfleet run show --current --output json | jq -er '.data.run_id')" || {
  echo "failed to resolve exact owning run id" >&2
  exit 1
}
```

Once the work is committed, the worker writes the report and merges:

```bash
cat > /tmp/node-report-${run_id}.json <<'JSON'
{
  "success": true,
  "summary": "<one-line outcome>",
  "discussion_items": [],
  "spinoff_proposals": [],
  "wrap_up_recommendations": []
}
JSON
taskfleet run merge "$run_id" --report-file /tmp/node-report-${run_id}.json
```

`success` is the one required field. `discussion_items[]` carries decisions
that genuinely needed a human (`{"topic": "<non-empty>", "severity":
"discuss|critical|info", "options": ["…"]}`), `spinoff_proposals[]` follow-up
work worth spawning (`{"proposed_title": "<non-empty>", "proposed_kind":
"spinoff|research|technical-decision|fan-out", "rationale": "<why>"}`), and
`wrap_up_recommendations[]` strings for the caller. An unknown key passes
validation and is never read. The per-run path matters because two concurrent
spinoffs writing a shared `/tmp/node-report.json` clobber each other, and the
quoted heredoc keeps a summary containing `$` or backticks literal. A worker
with nothing structured to say may run `taskfleet run merge "$run_id"` alone
and get a minimal `{success, summary}` report. `run merge` defaults to node
`n-0001`, the only node a spinoff has.

Resolve worker-side rebase conflicts before retrying. If `merge_target_dirty`
or Git names foreign target paths that would be overwritten or lost, tell the
parent the paths. Do not edit the target or retry without confirmation the
blocker is gone; otherwise report blocked.
The worker does not run `git worktree remove`, `git branch -d`, or
`tmux kill-window` itself, and does not resubmit because `run show` still
reads `pending` for a moment after the merge.

### Decision forks

Nobody is watching an autonomous worker, so a worker that stops at an
interactive prompt looks exactly like a hung run. A decision the brief does not
settle goes to the parent as a blocking question instead (ADR 0004), with a
default the brief allows:

```bash
taskfleet node ask --current --json \
  --question "<the decision and the context the parent needs>" \
  --option "<choice>" --option "<choice>" \
  --default "<what the worker does if nobody answers>" \
  --timeout 30m --wait 8m --idempotency-key "<stable-key-for-this-question>"
```

Exit `0`: continue on `data.take` (the answer). Exit `4`: still pending; re-run
the identical command (the deadline does not move). Exit `2`: timed out;
continue on the default in `data.take`. Exit `3`: cancelled; stop without
merging. The final report names decisions taken by default. The parent's
default `run wait` returns at once with `asked: true` and `open_ask`; it answers
with `taskfleet run answer <run-id> --ask <open_ask.ask_id> --choice <option>`
(or `--text`), adding `--text <value>` to `--choice` when the option asks for
a value, and waits again.

A run created with `--no-parent` has no such round trip: its generated context
tells the worker not to ask, and `node ask` is refused with `no_parent`.

When no default is acceptable, the worker submits a terminal blocked report
instead (`success: false`, the decision in `discussion_items`) through
`node report`, preserving work without merging.

## Tool and sub-workflow failure disclosure

Before closing, the worker inventories every failed or detectably incomplete
tool, command, external service, review, panel, or delegated workflow, so the
caller learns of a gap from the report rather than from a later surprise.

A step **required** by the brief or the done criteria that remains failed or
incomplete blocks this attempt. Do not call `run merge`; write the report
payload above with top-level `success: false` to
`/tmp/node-report-${run_id}.json` and submit it with `taskfleet node report
"$run_id" n-0001 --from-file /tmp/node-report-${run_id}.json` (`n-0001` is
the sole node in this single-worker run). An **optional/advisory** failure
may continue only when the deliverable is independently complete and safe;
it is then disclosed in the full `success: true` report passed to
`taskfleet run merge "$run_id" --report-file /tmp/node-report-${run_id}.json`,
never hidden behind the minimal auto-report.

Requested completeness is a contract. A requested panel with a missing model
section, a truncation marker, malformed output, or a missing expected
artifact is incomplete, not representative consensus. Retry only within a
finite bound that an existing workflow policy grants; if none does, do not
retry. Record each attempt and its outcome, then take the required or
optional path at exhaustion.

Every distinct failure goes into one aggregate `discussion_items[]` entry
whose `topic` starts `Tool/sub-workflow failure —`, coalescing repeated
attempts of the same one: tool or workflow and its purpose, expected
completeness, observed exit, error, or incompleteness, attempts, affected
step, whether work continued and why that was safe, suggested bug surface,
and a stable artifact/log path when there is one. Actionable
retry/recover/accept/file steps go in the item's `options`. Keep the complete
entry, options included, under 2 KiB, with only a short redacted excerpt and
never secrets, credentials, personal data, environment dumps, or unbounded
logs. Top-level `summary` and `success` say whether the run is blocked or
completed; do not put them inside the discussion item. The existing prose
fields suffice, so do not add a schema or supervisor state.

## Creating the run

```
taskfleet run create \
  --kind spinoff \
  --title "<2–4 word title>" \
  --task "<self-contained brief>" \
  [--source-branch <branch>] \
  [--profile <name>] \
  [--model-fallback <provider/model>] \
  [--pi-trust-default no-approve] \
  [--headless] \
  [--notify <cmd>] \
  [--no-parent] \
  [--idempotency-key <key>] \
  [--dry-run]
```

What the flags do that `--help` does not tell you:

- `--title` names the run, the branch (`wt/<id>-<title>`), and the tmux
  window; keep it short, it is normalized into a slug.
- Exactly one of `--task` and `--prompt-file`; empty or whitespace-only text
  is rejected, so do not strip it silently.
Terminal profiles use native tmux internally, not as a required human interface.
Use `--headless` for an unattended parent; on a terminal profile it still uses
native tmux. An explicit `--tmux-session <name>` or configured default may also
supply terminal placement. A Linux profile with `transport = "structured"`
uses an independent Pi RPC owner instead: `--headless` is optional, explicit
tmux placement is refused, and there is no attach target. Do not pass a model
fallback or blanket Pi approval to a structured profile. Report the run id and source branch, with `run show` for
inspection; window/session details are optional diagnostics, not a requirement
to attach. Missing native runtime prerequisites are setup failures to report,
not permission to start unrelated services or implement another supervisor.

- `--profile <name>` picks a user-owned executable profile from the taskfleet
  home's `config.toml`; the names an installation defines are its own, so an
  installation may lack the one you would pick. Find out before creating
  state: run the complete intended command with `--dry-run`, which checks the
  arguments, the profile, and the tmux placement and materializes nothing. It
  does not prove the named `--source-branch` exists; a missing branch fails
  only the real call, with `base_ref_not_found`. An unknown explicit profile
  stops creation; do not replace it or infer defaults from an empty error list.
  Omitting the flag uses the configured default.
- `--model-fallback <provider/model>` passes a known workspace default to a
  Taskfleet-owned worker. Never derive it from the creating session's active
  model. It applies after candidate selection and does not change the selected
  harness. A profile's `--model` wins (as do Pi's `--provider` or `--models`
  selectors). Pi receives `provider/model` as-is; Claude receives the model
  part for `anthropic` and `claude-bridge` only. If omitted or incompatible,
  native defaults remain in effect when the profile does not select a model.
  `run show --json` exposes the request in `data.manifest.selection.model_fallback`
  and the resolved argv in `data.manifest.selection.selected.command`. Retries
  and resident resumes reuse the recorded command.
- `--pi-trust-default <approve|no-approve>` overrides the environment default
  `TASKFLEET_PI_TRUST_DEFAULT`. Use `approve` only for sources you intend to
  trust with Pi's project-local resources. Taskfleet records the choice for
  unattended Pi launches, including retries and resident rounds. A profile
  trust flag wins, followed by saved trust for the source checkout or, for
  an undecided linked worktree, its main checkout. These launches keep the
  creator's Pi agent directory so they consult the same store across rounds.
  If the store cannot be read or parsed, Taskfleet does not apply the default. In
  `run show --json`, `data.manifest.pi_trust_default` is the recorded request
  and `data.pi_trust` describes the latest recorded launch, not the current store.
- `--idempotency-key` makes the call safe to repeat after a transient error:
  the same key returns the original run with `idempotent_replay: true`
  instead of spawning twice.
- `--notify <cmd>` is an optional operator-supplied shell hook in the
  supervisor's environment, delivered at least once. It must tolerate duplicates;
  it is not required for waiting or delivery to the parent.
- `--no-parent` declares that nobody will answer the worker or push its
  landing: the creator is a program, or an agent that will not wait on the
  run. The generated worker context then says that the brief and repository
  policy decide and that an undecidable security or authority question ends in
  a `success: false` report, and `node ask` refuses at once with `no_parent`
  instead of waiting out its timeout. The fact is recorded as
  `manifest.no_parent`. Without the flag the context tells the worker to ask
  its parent and wait, so pass it whenever no `run answer` will come, and write
  the brief to settle what the worker may do alone.
- `--interactive` is not this skill's path: it makes the supervisor wait for
  an explicit `run merge` or `run cancel` so a human can review hands-on.
- Output defaults to `--output jsonl`, one compact envelope per line.

## What comes back

```json
{
  "schema_version": 1,
  "data": {
    "run_id": "01HZ...",
    "dir": "/absolute/path/to/the/run-record",
    "supervisor": 12345,
    "kind": "spinoff",
    "lifecycle": "autonomous",
    "node_id": "n-0001",
    "tmux_window": "<window-name>",
    "worktree_path": "<repo>__worktrees/wt-<id>-<title>",
    "branch": "wt/<id>-<title>",
    "selection": { "profile": "...", "selected": { "harness": "pi", "command": ["..."] } }
  }
}
```

`data.run_id` is the handle for everything that follows. `data.supervisor` is
the supervisor's pid when one was spawned; a string instead
(`not-spawned-dry-run`, `recorded-on-prior-run`,
`delegated-to-parent-supervisor`) explains why not, and outside those
expected cases means nothing is driving the worker, which the user needs to
hear. `lifecycle` is a fixed category (`autonomous` here) and never changes;
progress lives in `status` on `run show` and `run wait`, and an agent that
once polled `lifecycle` for a terminal value hung forever.

Tell the caller the full run id, source branch, and deliverable path or scope.
The worker merges and reports itself; follow the Parent wait and delivery
section above. Return structured run/node ids and branch to a driver caller.
The full report remains readable after teardown. Inspect the committed result
on the target before presenting it as delivered. Retained work is not disposable.

## Following the run

`taskfleet run wait "$run_id"` blocks until the run settles and already
contains the backoff, the terminal set (`done | failed | cancelled`), and the
stuck shapes (stalled, attention-required, awaiting input), so it replaces
any hand-rolled poll loop. Its envelope is multi-run: read `data.runs[]`, not
`data.status`. Settled is not landed: `run wait` and `run show` carry a
`landed` boolean with a `landed_method`, computed by patch id against the
current source tip, so it survives a rebase on your side that a
`git merge-base --is-ancestor` check would misreport as "not landed";
`unverified` means "could not confirm", not "missing". The terminal report is
`data.report` on `run show`, and everything persists after teardown, so a
late `run show` still answers. `taskfleet-run-overview` covers the rest of
the read surface and what each stuck shape calls for.

## Launch mode

Use the configured default. When the operator opts in for a trusted local
repository, `--worker-launch direct` starts a single worker pane without
Workmux; `[tmux] worker_launch = "direct"` in user `config.toml` makes that
the default. `--worker-launch workmux` overrides it. Direct launch supports
only `window_prefix` and root `post_create` from `.workmux.yaml`, and does not
apply Workmux sandboxing, layouts, or global hooks. Do not silently switch
modes to bypass a launch failure.

## Errors

Failures print `{"schema_version": 1, "error": {"code": "<code>", "message":
"..."}}` on stderr with a non-zero exit. Branch on `error.code`; the message is
prose. Codes you are likely to meet from `run create`:

- `missing_argument` / `invalid_value` / `invalid_arguments` /
  `missing-task-or-prompt-file` — a missing `--title`; an empty or
  whitespace-only `--title` / `--task`; both of `--task` and `--prompt-file`;
  neither of them.
- `prompt_file_not_found` / `prompt_file_not_readable`.
- `no_tmux_session` — not inside tmux and no `--headless` /
  `--tmux-session`.
- `base_ref_not_found` — `--source-branch` does not resolve locally. Fetch or
  correct the name; do not create it.
- `workmux_add_failed` — the materializer refused: a conflicting worktree
  path, or macOS PTY exhaustion mid-batch. Materialization is rolled back.
- `direct_setup_failed` or `direct_creation_retained` — inspect the retained
  attempt identified by `error.details.intent`. Direct launch also reports
  whether a handshake timeout may have delivered the prompt. When
  `retry_safe` is false, preserve the checkout and verify that the original
  worker is gone before asking for a replacement.
- `unknown_profile` / `profile_required` — see the `--dry-run` preflight
  above.
- `supervisor_spawn_failed` — inspect `<dir>/supervisor.stderr.log` and
  `run show <run-id>`. Failed boot normally stops the worker and records a
  failed run without discarding the checkout. If shutdown was not confirmed,
  use `run cancel <run-id>` to retry it. A new attempt needs a new idempotency key.

## Install or upgrade `taskfleet`

This skill was rendered for `taskfleet {{CLI_VERSION}}`, and CI validates
every command in it against exactly that binary, so a matching version means
the invocations here parse. Check once per session: read `.data.version` from
`taskfleet version --output json` and compare it to `{{CLI_VERSION}}`. When
they differ, the `run create --kind spinoff` flag surface or the envelope
fields may have moved, and the installed binary's `--help` outranks this
document; tell the user about the mismatch and stop rather than guess. The
remedy is the user's tool maintenance, not something to do silently inside
another task: an older binary is upgraded through the channel it was installed
from (`brew upgrade open-habitat/taskfleet/taskfleet` or the shell installer),
a newer binary means the installed skills are stale and need refreshing, and a
missing binary is installed through a published distribution channel. Inside
the taskfleet repository itself, never touch the installed binary or skills;
maintained `HEAD` and the installed release are allowed to differ.
