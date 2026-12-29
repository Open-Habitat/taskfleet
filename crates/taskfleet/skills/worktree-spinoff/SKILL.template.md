---
name: worktree-spinoff
description: Spawn an autonomous spinoff worktree agent via `taskfleet run create --kind spinoff` — one fire-and-forget agent that takes a focused task, executes it in its own git worktree, and merges itself back to the source branch. Use when the user says `/worktree-spinoff <task>`, when a parallel sub-task can be handled without interactive review, or when a driver (`/fan-out`) needs to spawn one autonomous unit. NOT for hands-on interactive review (add `--interactive` to `run create` so the supervisor waits for an explicit `run merge`/`run cancel`), N identical units (`/fan-out`), or dependency-ordered features (stint waves).
version: 1
cli_version: "{{CLI_VERSION}}"
schema_version: 1
---

# worktree-spinoff

A spinoff is one autonomous agent in its own git worktree, doing one well-scoped
task and merging itself back to the source branch with `taskfleet run merge`.
Nobody reviews it interactively. Write the brief so it can finish alone; a worker
can still ask you a blocking question with `taskfleet node ask`, which you answer
with `taskfleet run answer`, but every question is a round trip through you, so
pre-authorize what you can. Your job is therefore mostly writing: decide that the task is
spinoff-shaped, write a brief the worker can finish alone, create the run through
`taskfleet`, and tell the caller honestly how they will learn the outcome.

`taskfleet` owns the run state; read it with `run show`, not a guessed path. A worktree
made by hand, or by calling `workmux` / `create.sh` directly, has no supervisor:
nothing tears it down, nothing reports it, and `run wait` / `run show` never see
it. If the run / supervisor / node vocabulary is new to you, read
`taskfleet-overview` first.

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
stall, awaiting-input, a worker's question, a `context-size` wake (exit `5`,
notice in `context_size_notice` whose `kind` is `size` for a token threshold or
`window-end` for the last notice at 85% of a known window), or a startup-blocked,
`turn_error`, or `no_progress` worker can settle a wait without a terminal
success. A `context-size` wake does not stop or limit the worker and is neither
completion nor failure: decide whether to let it finish, ask it to commit and
close, or replace it from its commits and notes, then start a new wait. Pass
`--ignore-context-notices` when the wait should continue past notices: each
notice is still written to stderr as a JSONL event when it arrives, recorded as
delivered, and collected in `context_size_notices` of the final envelope, while
the wait ends only on its normal condition, `--timeout` or `--check-in`. Use the
default when the parent wants a notice to wake it, and the flag on a long wait
whose notices are informational or that the parent has decided not to act on.
Weigh the notice rather than reacting to size alone: token prices differ by up to a
hundredfold between models, so a large context on a cheap worker is no reason by
itself to replace it, and what matters most is the room left in the window when
much work remains. `turn_error` means the worker's last model turn ended in an error
and it waits at its prompt; `turn_error_detail` carries the error message.
Resume it with `run message <run-id> <text>`, or cancel it and respawn on
another profile. When `turn_error_detail.kind` is `rate_limit`, a message
before `resets_hint` hits the same limit: resume it with `run message` once
the limit has reset, or respawn it on a profile that has quota.
`no_progress` means the live worker has written nothing to its transcript
since `no_progress_detail.last_progress_at`: look with `run attach`, then
steer it with `run message`, end a resident's round with `run interrupt`, or
`run cancel --reason "<what you saw>"` it; a long tool call can look the same, so look before acting. Resolve that condition; a question (`asked: true`) is answered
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

## Is this a spinoff?

It is when the user says `/worktree-spinoff <task>`, asks for a "background" or
"fire-and-forget" worktree for a focused task, or a driver such as `/fan-out`
needs one autonomous unit with `--parent-run-id` + `--parent-node-id`. A bug fix
is a spinoff driven by its existing issue slug; there is no separate bugfix kind.

It is not a spinoff when the user wants to review the work hands-on: create the
run with `--interactive` instead, and the supervisor then never auto-terminalizes
but waits for an explicit `run merge` or `run cancel`. Five or more similar
independent units are `/fan-out`. Several features that depend on each other are
scheduled as bounded waves through `/stint-start` (using the issuectl DAG only
when the repository tracker is enabled); taskfleet
has no integration orchestrator. Research and architectural decisions have their
own kinds (`/worktree-research`, `/worktree-technical-decision`). A worker you
will send follow-up rounds the same day is a spinoff created `--resident`; see
"Named support workers" below.

## Named support workers

A named (resident) worker is a worktree run that works in rounds. It finishes
a round, reports, and its process exits while its worktree, branch, and native
session stay; the next message resumes the same session in the same worktree.
Its value is continuity, what it tried and rejected and why, not speed or
quota: a fresh worker re-reads the files in a few minutes for about the same
cost.

Create one when you expect a follow-up within the same day that depends on
what the worker learned rather than on what it wrote down: prototype rounds
while the user answers, a bug analysis whose fix comes next, a reviewer who
will check the fix against its own findings, a researcher you will ask
follow-up questions. Name it after its job:

```bash
taskfleet run create --kind spinoff --resident --name proto-login --headless \
  --title "Login prototype rounds" --prompt-file <brief> --output json
```

Do not create one for independent or parallel units, for a next step that
needs a different profile or model, for work whose next round is days away,
for a large implementation that lands once, or to supervise releases (those
are programs that call back).

The worker's context is a cache, not a record. Every round still ends with the
result in the issue's `result.md` (or the brief's named artifact) and in
commits, written as if the next round started fresh. Taskfleet adds the round
protocol to the worker's prompt (commit, `taskfleet node round-report <run-id>
--summary-file <file>`, stop); the brief says where each round's result goes.

The person never messages a worker directly. They talk to you, and you relay.
`taskfleet run wait <name>` settles as soon as the round is reported
(`round_reported: true`, the summary in `resident.last_round`). Use the full
run ID from the create reply or `taskfleet run show <name> --json` for
commands that change the run. Then:

1. Land the round with `taskfleet run land <run-id> --output json`, so every
   round's work reaches the source branch when the round ends. A
   `land_conflict` lands nothing and changes nothing; the next message hands
   the conflict to the worker.
2. Relay the next instruction with `taskfleet run message <run-id> --body-file
   <file>`: the user's decision, the fix to verify, the follow-up question,
   and what changed since its last round. Taskfleet first rebases the
   worker's branch onto the source tip, so decisions and other landings are
   in its tree (conflicts become the round's first task), then resumes the
   same Pi or Claude session.
3. Wait again.

Interrupting a round is your tool, the way Esc is for your own turn. Use it
when the round has become wrong while it runs: the user changed their mind or
answered the question the worker is working around, the worker is visibly
heading down a path you already know is rejected, or the round would take far
longer than its result is worth. Do not interrupt a round just because it is
slow; long rounds are normal, and the round report is a better result than a
half-finished tree. `taskfleet run interrupt <run-id> --output json` records the
round as interrupted, stops the worker's process (Claude and Pi alike) and
waits for it to exit; the worktree, branch, uncommitted changes and native
session stay. `run wait <name>` then reports `round_interrupted: true`, and
`resident.last_round.interrupted` is `true` on `run show`. Then message it
with the new instruction, saying what to keep and what to drop from the
interrupted work; Taskfleet tells the worker its round was interrupted. Land
only after a round the worker itself reported, since an interrupted round's
commits may be half-finished. `outcome: round-reported` means the worker had
already ended its round on its own; read its report instead.

Stop it when the line of work is done, when the next step needs another
profile, when its context is near full (ask it for a final `result.md`, then
continue with a fresh worker), or when it would otherwise idle for days.
Stopping is `taskfleet run merge <run-id>`, which lands the last round and ends
the run, or `taskfleet run cancel <run-id>` with nothing left to land. A worker
idle past its expiry (default 24 h, `--idle-expiry`) with everything landed
goes dormant: its worktree is removed and the next message recreates it and
resumes. With unlanded work it is preserved and raises attention; land it,
message it, or finish it.

A name belongs to the repository and to your conversation: Taskfleet scopes it
by the creator session it records at `run create` (`TASKFLEET_CREATOR_SESSION`),
so another conversation in the same repository may have its own `reviewer`,
and your `run show reviewer` resolves yours. If another session holds a name
and you have none, the name is refused with `resident_name_other_session` and
the other run ids; leave that run alone and pick your own name. List your own
workers with `taskfleet run list --repo . --creator-session current --output
json`. Outside the repository, or for another session's run, use the full run
id.

## Handing over to a successor

Only when a worker's context is near its window and the remaining job is clearly
larger than the handoff is a handoff worth it — roughly ten turns for a worker
at 500,000 tokens. Check `run show` `data.context_size` (tokens, window, model,
compacted state; unknown is explicit) or the `context-size_notice` fields
(`kind` `size` or `window-end`, tokens, window, model) before deciding. Token prices differ by up to a hundredfold between models, so a large
context on a cheap worker is no reason by itself to replace it, and what matters
most is the room left in the window when much work remains. If the whole
remaining job is smaller, the worker finishes and merges normally and gets no
successor; that is cheaper and leaves one builder for the same work. When the estimate is clear, the worker finishes the
current piece if that takes about five turns; otherwise it commits that piece
unfinished (leaving anything it could not commit in the worktree) and says so in
its message. If the estimate turns out wrong, it stops at a safe point instead
of pushing on.

The old worker's last task ends with a direct `node report`, never `run merge`:
`success: true`, `outcome: "handed-over"`, and a `handoff_message` saying what
is done, what comes next, and what is unfinished or uncertain. The message has
no length limit; write it for the next worker, not as a proof of state. For
example:

```json
{
  "success": true,
  "outcome": "handed-over",
  "summary": "half the change is committed; tests remain",
  "handoff_message": "Done: ... Next: ... Unfinished/uncertain: ..."
}
```

Submit it with `taskfleet node report <run-id> n-0001 --from-file <file>`. The
run becomes `handed-over` (not a failure), its branch and worktree are kept, and
the worker exits. A crashed or cancelled worker can hand over without this
report; the successor then gets the state without a message.

Create the successor with one command:

```bash
taskfleet run create --continue-from <old-run-id> --headless --output json
```

The parent may add its own text with `--task`/`--prompt-file` and choose another
profile with `--profile`; kind, title, source repository and source branch are
inherited. Taskfleet starts a new worktree branch from the old worker's last
commit that will merge into the old run's source branch, and composes the brief
from the original brief as it was, the handoff message when present, the old
branch and its commits, any uncommitted leftovers in the old worktree (named,
never copied), and the old session file with two commands that cut every line:
one for the end of the file and one for a word search. It checks that the
session file exists and says unknown when the harness or path is unknown.

The command refuses while the old worker is alive, returns the same successor
when repeated, and says the facts — branch, commits, tests, the successor's own
run id — win over the handoff message. `run show` links the chain both ways
(`predecessor_run_id` / `successor_run_id`). When the successor lands,
`run show <old-run-id>` reports `landed: true` with `landed_method:
"successor-merged"` because the successor may have rewritten the old commits;
the predecessor's preserved copy can then be discarded without `--force`:
`taskfleet run discard <old-run-id> --reason "successor landed"`.

## What is at stake

**The source branch.** `run merge` rebases the worker's branch onto the run's
recorded source branch and merges it there. Whatever branch you spawn from is the
branch that gets modified; the default is the branch checked out when you run
`run create`. `run merge` is also the only success truth: a worker that finishes
and skips it has delivered nothing as far as the caller can tell.

**The worker's work.** Preserving work is the supervisor's job, not the worker's:
a blocked report, a failure, or a cancel leaves the branch and worktree in place
so a human can harvest them. The real loss is a run that never terminalizes at
all. It stays alive, the worktree dangles, and a driver waiting on it waits
forever. That is why the brief has to end with exactly one terminal path.

**The user's installed taskfleet.** Inside the taskfleet repository a worker may
`cargo build --release` and run `./target/release/taskfleet …` from its worktree,
but it never installs, replaces, or removes the user's installed binary or
bundled skills, by `cargo install`, Homebrew, a manual copy, or any
`skill install` variant. The installed release is the user's production tool; it
legitimately differs from source `HEAD`, and upgrading it is a separate
distribution-channel step, never part of a worker's task.

**The user's attention.** A brief that misreads the task costs a worktree and
a merge cycle; live follow-up replies are not guaranteed. If the goal, the
context, or what "done" means is genuinely missing from the request, one question
before spawning is cheaper than that. Everything else, the title, the profile,
the placement, is a routine call: make it, say what you chose, and continue.

## Before you spawn

You need a git repository (the spinoff needs a source branch) and a compatible
binary: run `taskfleet version --output json` once per session and compare
`.data.version` with `{{CLI_VERSION}}` as described under "Install or upgrade"
below. Capture the current branch with `git rev-parse --abbrev-ref HEAD`; it is
the default source and merge target, and the caller should hear which branch that
was.

Taskfleet uses native tmux internally, not as a required human interface.
Terminal profiles use native tmux even with `--headless`. An explicitly selected
Linux `transport = "structured"` Pi profile uses no tmux: omit `--tmux-session`,
Workmux layouts, model fallback and blanket Pi approval. There is no attach
command for that worker. For a terminal profile, an explicit `--tmux-session
<name>` or configured default may
also supply placement. Report the run id and source branch, with `run show` for
inspection; window/session details are optional diagnostics, not a requirement
to attach. Missing native runtime prerequisites are setup failures to report,
not permission to start unrelated services or implement another supervisor.

Drivers (`/stint-start`, `/fan-out`, `/worktree-bug-analysis`) may prefix the
request with `--headless`, `--tmux-session <name>`, `--worker-launch direct|workmux`,
or `--profile <name>`. Strip them from the task text and forward the explicit
placement, launch mode and profile selections to `run create`. A leading `--review` token is not a
`run create` flag (it would be rejected); it expresses the quality bar, so fold it
into the brief.

The task comes from one of two places. When the optional repository tracker is enabled, an issue reference (`#NN`, `issuectl:slug`,
or a bare slug that `issuectl show --json` recognises) means the issue's title and
body are the brief; prefer the bare slug or `issuectl:<slug>` for hyphenated
slugs, which are not guaranteed to parse behind `#`. Otherwise the user's prompt
is the brief, and you distil a 2–4 word `--title` from it. When both parent flags
are set you are in driver mode: skip issue detection and the issue-closing
contract below, because a driver fanning out N children from one issue would
otherwise have that issue updated and closed N times.

### A caller in a separate narrative root

A conductor (`/stint-start`) may work from a private narrative root while the
code, the issuectl tracker, and the worker source live in a separate product
root named by the project's instructions or the user. Then cwd must not choose
anything about the run. Resolve the issue against the product
(`issuectl --root <product> show <slug> --json`), run the capability probe
against the product's `issues/`, take the source branch from the product
checkout, and create the run with `--source-repo <absolute product root>
--source-branch <branch>`, which places the worker and its merge in the
product. The worker's issue lifecycle, filing policy, full run id, and single
`run merge` are exactly as below; it works in a product worktree, so its
`issuectl` calls need no `--root`. If the caller permits private output, the
brief names the one place for it, `<narrative root>/worker-results/` plus the
worker's own full run id from its generated run context (the id does not exist
yet when you write the brief), says the worker writes there but never stages or
commits, and leaves reconciliation to the caller after the product landing.
The brief's copy in the worker's `history/.worktree/` stays out of product
history only through the product's ignore rule, so do not move it or weaken
that rule. Without a named product root, the checkout you are in is the product
and nothing here applies.

## The brief

`run create` prepends generated run context to every worker prompt, including a
custom `--prompt-file`: the exact run id, the `run show --current` ownership
resolver, and the issue-filing boundary (worker-filed issues go through
`issuectl intake file`, are born unlaned, and review findings carry
machine-visible `ai-review` provenance). This AI-review provenance includes
the stable review source field even when the repository rejects `ai-review` as
a provenance value. That generated policy is authoritative over later brief text, so do not restate it, weaken it, or tell the worker to
execute an `/assess-findings`-staged `issuectl create` command verbatim.
Everything else the worker needs is yours to supply:

- **Goal.** One sentence on what to deliver.
- **Context.** Files, modules, constraints, relative paths.
- **Decision authority.** Pre-authorize safe defaults. Say which decisions the
  worker should ask you about with `node ask` (it states a default the brief
  allows and blocks until you answer or the deadline passes) and which have no
  acceptable default and so end in preserved-work escalation. This works the
  same for Pi, Claude, and Codex workers.
- **Done criteria**, concrete and verifiable. Copy the repository's exact
  green-gate commands from its `AGENTS.md` rather than paraphrasing: a debug build
  or a looser warning policy passes in the worktree and turns `main` red. A
  missing prerequisite such as `cargo-nextest` is something the worker reports,
  not something it installs globally. A developer machine is not a bare CI
  runner, so tool-sensitive tests are exercised with a stripped `PATH`, not
  trusted because the fully equipped host passed them.
- **Repository-local build safety**, the installed-taskfleet rule above, when the
  target repository is taskfleet.
- **Quality bar.** Primary evidence comes first: sources, source-grounded
  scenarios, deterministic tests, the repository gates, and where relevant the
  behaviour of a local bundle. For bounded implementation from an accepted
  design, allow at most one focused final-diff review by default, covering every
  relevant concern; mechanical, well-tested refactors and documentation usually
  need no model review at all. Panels, repeated reviews, or a broader
  independent review are justified by a concrete reason recorded in the brief or
  the report: security or privacy, destructive or concurrency-sensitive
  behaviour, architectural breadth, hard rollback, weak tests, or an unresolved
  trade-off. Adequate existing evidence is reused unless the risk surface
  changed, and model review never substitutes for deterministic validation.
- **The failure-disclosure contract and the closing recipe** from the two
  sections below: copy the disclosure contract below into the spawning brief
  together with the closing recipe. The supervisor and caller parse the report
  shape as an exact interface.

A brief longer than about 2 KB, or one with awkward shell quoting, goes in a
temp file (`mktemp -t spinoff-prompt-XXXXXX.md`) passed as `--prompt-file`;
remove the file once `run create` returns, since the CLI copies it into the run
directory.

### How the worker closes

The worker takes exactly one terminal path. Completed, mergeable work goes
through `run merge`, which rebases and merges the branch and submits the terminal
report stamped `via: "explicit-merge"` in the same call. Work blocked by a
required failure does not merge; it submits a direct `success: false` report.
Taking neither leaves the run alive and the worktree dangling; taking both
confuses the record.

For the completed path, once the work is committed:

1. Resolve the owning run id from the durable ownership record, never from the
   branch name, whose short fragment is display metadata that can repeat:

   ```bash
   run_id="$(taskfleet run show --current --output json | jq -er '.data.run_id')" || {
     echo "failed to resolve exact owning run id" >&2
     exit 1
   }
   ```

   This fails closed on missing, duplicate, stale, or malformed evidence. If it
   fails, report the error rather than guess.

2. Write the report. These field names are what the supervisor and the caller
   read; an unknown key such as `discuss` or `wrap_up` passes validation and is
   never read, and `run merge` drops a malformed element with a warning while
   `node report` rejects the whole file:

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
   ```

   `success` is the one required field. `discussion_items[]` carries decisions
   that genuinely needed a human (`{"topic": "<non-empty>", "severity":
   "discuss|critical|info", "options": ["…"]}`); `spinoff_proposals[]` carries
   follow-up work worth spawning (`{"proposed_title": "<non-empty>",
   "proposed_kind": "spinoff|research|technical-decision|fan-out", "rationale":
   "<why>"}`, and only those four kinds exist); `wrap_up_recommendations[]` is
   an array of strings for the caller. The per-run path matters: a shared
   `/tmp/node-report.json` lets two concurrent spinoffs clobber each other.

3. Merge and report in one call:

   ```bash
   taskfleet run merge "$run_id" --report-file /tmp/node-report-${run_id}.json
   ```

   The file is validated before the merge runs. `run merge` defaults to node
   `n-0001`, the only node a spinoff has. A worker with nothing structured to say
   may skip the file and run `taskfleet run merge "$run_id"`, which submits a
   minimal `{success, summary}` report; a worker disclosing an optional failure
   uses the full report.

   The supervisor then tears down the worktree, tmux window, and branch within a
   second or two and the worker's session ends as the window closes. The worker
   does not run `tmux kill-window`, `git worktree remove`, or `git branch -d`
   itself, and does not resubmit because `run show` still reads `pending` for a
   moment. On `merge_target_dirty` (or a Git error naming local target paths
   that would be overwritten or lost), tell the parent the blocking paths. Do not
   change the target checkout or retry on a timer. Retry only after the parent
   confirms the blocker is gone; otherwise report blocked and preserve work.
   For a worker-side rebase conflict, resolve it (or use `/complex-rebase` for
   a deeply diverged branch) before retrying.

   `run merge` is the worker's last command, and the run ends with its report.
   Teardown kills anything scheduled after it in the same shell, so a brief
   never asks the worker to push, verify the remote, or do any other step after
   the merge. `run merge` integrates into the local source branch only; the
   caller pushes after confirming the landing, where repository policy calls
   for it.

A worker that hits a decision its brief does not settle asks its parent and
blocks on the answer (ADR 0004). It is a plain shell command, so it works the
same for Pi, Claude, and Codex workers:

```bash
taskfleet node ask --current --json \
  --question "<the decision and the context the parent needs>" \
  --option "<choice>" --option "<choice>" \
  --default "<what the worker does if nobody answers; something the brief allows>" \
  --timeout 30m --wait 8m --idempotency-key "<stable-key-for-this-question>"
```

Exit `0` (`answered`): continue on `data.take`. Exit `4` (`pending`): `--wait`
elapsed; run the identical command again, which re-attaches by key and never
moves the deadline. Exit `2` (`timed_out`): nobody answered in time; continue on
the default, repeated in `data.take`. Exit `3` (`cancelled`): the run or node
ended; stop, preserve work, do not merge. One question is open at a time; a
second is refused and names the open one. `--option` is optional, and "stop and
report the decision" is a valid default. The final report names each decision
taken by default and each one the parent made (`data.decided_by` says whether
the parent stated that a person decided).

The parent is whoever waits on the run. Its default `run wait` returns at once
for a new question with `asked: true` and `open_ask` (id, question, options,
default, deadline, and a copyable `answer_hint`). Answer with
`taskfleet run answer <run-id> --ask <open_ask.ask_id> --choice <option>` (or
`--text` / `--body-file`), then wait again once it has returned. For an option
that asks for a value, pass `--choice` and `--text` together. Add
`--decided-by person` when the person you work with made the call. When you
need time to take the question to the person, `taskfleet run escalate <run-id>
--ask <id> --extend 4h` keeps it open, moves its deadline later, and stops it from
returning `run wait`. The person never talks to the worker; you relay. An answer
after the deadline is refused and names the default the worker took.

All of this assumes you wait on the run. `run create --no-parent` is the
declaration that nobody does (a program created the run, or you will not be
there to answer): the generated worker context then drops the ask recipe, says
that the brief and repository policy decide and that nobody pushes the landing,
and `node ask` refuses at once with `no_parent`. Do not pass it for a spinoff
you intend to wait on.

A decision with no acceptable default still ends the run: the worker preserves
work and submits a terminal `success: false` report with the decision in
`discussion_items` through `taskfleet node report`, without merging. The caller
can decide and respawn with that answer and the preserved branch in the new
brief.

On terminal transport, `run message` delivers to live Taskfleet-launched Pi
workers with the message adapter, to live Claude workers through their recorded
cross-session inbox socket, and to named residents between rounds. On Claude the
delivered text starts with `[taskfleet-parent-message <uuid>]` and the socket
write is not a receipt: the run records a receipt only when the `UserPromptSubmit`
hook sees that exact text. Pass `--idempotency-key <stable-key>` and reuse it
when repeating a Claude message, including after an uncertain result; a new key
is another message, and a repeat that reports `message_not_received` because the
round ended before the model receipt needs a new key for the next round. On
structured transport, send with
`run message --idempotency-key <stable-key>` and inspect uncertain or delayed
delivery with `run receipt <run-id> <request-id>`; do not repost under a new key
just because an acknowledgement was lost. An accepted message is not proof it
was read or acted on. For a structured
`pending_dialog`, inspect it privately with `run dialog <run-id> <dialog-id>`
and pipe the typed JSON answer to `run reply <run-id> <dialog-id>
--idempotency-key <stable-key>`. This is not `node ask`; use `run answer` for
an `open_ask`. `node.awaiting_input` remains the signal for a prompt that waits at
the worker itself (such as a Claude permission prompt): `run wait` reports it
after a three-minute grace, and `node.input_resolved` only clears it. Neither
carries an answer back.

### Tool and sub-workflow failure disclosure

Before closing, the worker inventories every failed or detectably incomplete
tool, command, external service, review, panel, or delegated workflow.

A **required** step in the brief or done criteria that remains failed or
incomplete blocks this attempt. Do not call `run merge`; write a `success: false`
report to `/tmp/node-report-${run_id}.json` and submit it with
`taskfleet node report "$run_id" n-0001 --from-file /tmp/node-report-${run_id}.json`.
An
**optional/advisory** failure may continue only when the deliverable is
independently complete and safe. Disclose it in the full `success: true` report
passed to `run merge` with `--report-file`, never the minimal auto-report.

Requested completeness is a contract: a panel with a missing model section, a
truncation marker, malformed output, or a missing artifact is incomplete, not representative consensus.
Retry only within a finite bound granted by existing workflow policy;
record each attempt and take the required or optional path at exhaustion.

Every distinct failure goes into one aggregate `discussion_items[]` entry whose
`topic` starts `Tool/sub-workflow failure —`, coalescing repeated attempts of the
same one: tool and purpose, expected completeness, observed error, attempts,
affected step, whether work continued and why that was safe, suggested bug
surface, and a stable artifact/log path when there is one. Actionable
retry/recover/accept/file steps go in the item's `options`. The whole entry stays
under 2 KiB with only a short redacted excerpt, never secrets, credentials,
personal data, environment dumps, or unbounded logs. Top-level `summary` and
`success` say whether the run is blocked or completed; do not put them inside the
item, and do not add a schema or supervisor state.

## Choosing a profile and creating the run

Profile names are installation-owned, not universal capability tiers. Use the
configured default by omitting `--profile`, unless the caller or repository
explicitly selects an available name. Describe the required capability and risk
in the brief, not a presumed local model or launcher. Preflight the complete
intended create with `--dry-run`; an unknown explicit profile or any other
preflight error stops creation, without silently substituting a profile. The
real call uses the selector whose preflight passed. For child creates, preflight
without both parent flags (child dry-run is unsupported), then restore them on
the real call with an idempotency key. On `profile_required`, surface the
configured choices and ask for a selection; do not invent or silently choose
one. Profile selection is not review evidence.

```
# First issue this command with --dry-run; remove only --dry-run after it passes.
# skill-example-ci: skip
taskfleet run create \
  --kind spinoff \
  --title "<2–4 word title>" \
  --task "<self-contained brief>" \
  [--profile <resolved-profile>] \
  [--source-branch <branch>] \
  [--headless | --tmux-session <name>] \
  [--worker-launch direct|workmux] \
  [--notify <cmd>] \
  [--parent-run-id <id> --parent-node-id <id>] \
  [--idempotency-key <key>] \
  [--dry-run]
```

What the flags do that `--help` does not tell you:

- Exactly one of `--task` and `--prompt-file`; empty or whitespace-only text is
  rejected, so do not strip it silently. `--parent-run-id` and
  `--parent-node-id` come together or not at all.
- `--idempotency-key` makes the call safe to repeat after a transient error: the
  same key returns the original run, with `idempotent_replay: true` in the
  envelope, instead of spawning twice.
- `--notify <cmd>` is the push signal: the supervisor runs it via `sh -c` on the
  terminal transition, before teardown, with `TASKFLEET_RUN_ID`,
  `TASKFLEET_STATUS`, `TASKFLEET_SUMMARY`, `TASKFLEET_RUN_KIND`, and
  `TASKFLEET_RUN_TITLE` in the environment, and again for an unresolved
  `node.awaiting_input` after the grace window with
  `TASKFLEET_STATUS=awaiting-input`, `TASKFLEET_AWAITING_INPUT=1`, and the
  discussion array in `TASKFLEET_AWAITING_INPUT_JSON`. Delivery is at least
  once: a supervisor crash between firing and recording its marker re-fires on
  restart, because a missed completion is worse than a duplicate, so the command
  should tolerate running twice. This is an optional operator-supplied hook,
  not a required parent wake mechanism; use the plain wait process above.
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
    "tmux_window": "<recorded-window-name>",
    "worktree_path": "$HOME/repos/<repo>/worktrees/<title>",
    "branch": "wt/<id>-<title>"
  }
}
```

`data.run_id` is the handle for everything that follows. `data.supervisor` is
the supervisor's pid when one was spawned; a string instead
(`not-spawned-dry-run`, `recorded-on-prior-run`, `delegated-to-parent-supervisor`)
explains why not, and outside those expected cases means nothing is driving the
worker, which the user needs to hear.

Tell the caller the full run id, source branch, and deliverable path or scope.
The worker merges and reports itself; follow the Parent wait and delivery
section above. Return structured run/node ids and branch to a driver caller.
The full report remains readable after teardown. Inspect the committed result
on the target before presenting it as delivered. Retained work is not disposable.

## Following the run and reading the outcome

To wait, use `taskfleet run wait "$run_id"` rather than a hand-rolled poll loop:
the backoff, the terminal set (`done | handed-over | failed | cancelled`), and the rule to
branch on `manifest.status` rather than `lifecycle` (which is a fixed category
and never matches a terminal value) all live inside it. It exits `0` when the
run settles, `2` on `--timeout`, and `3` under `--fail-on-error` when the settled
run failed, was cancelled, stalled, or needs attention. If it returned
with `asked: true`, answer `open_ask` with `run answer` (or `run escalate` it)
and wait again. If it has already returned for awaiting input and you need the
eventual terminal result, call it again with `--terminal` instead of sleeping
and retrying the default wait. Resolve the open decision separately;
`--terminal` does not answer it.
Several ids block until all settle, `--any` until the first. Its envelope is multi-run, so read `data.runs[]` (for example
`jq '.data.runs[] | {run_id, status, summary}'`), not `data.status`.

A harness-watched plain `taskfleet run wait` delivers results to the parent as
described above; `--notify` is an optional operator hook, not a general session
wake. A run you never waited on has no watcher. Everything persists after
teardown, so a late `run show` still answers.

Settled is not landed. `run wait` and `run show` both carry a `landed` boolean
with a `landed_method` (`git-verified` | `report-marker` | `successor-merged` | `unverified`), and
that flag is the landing signal. Do not verify with
`git merge-base --is-ancestor <worker-branch> <target>`: if you rebased local
`main` meanwhile, routine on a busy repo, the merge was replayed under a new hash
while the branch ref stayed put and the ancestry check reports a false "not
landed". The CLI's check is patch-id based against the current target tip and
survives that; when git cannot run because the branch is gone it falls back to
the durable `run merge` marker. `landed: false` with method `unverified` means
"could not confirm", so verify by content on the actual target before concluding
the work is missing. A landing is local: the source branch moved in this
checkout, and pushing it is the caller's step once `landed` is confirmed, under
the repository's remote policy. `run show` also lists `preserved_work` (retained worktrees or
branches, including on a `done` run) and, on a failed run, `recoverable_work`
from the report.

The terminal report persists on the node as `last_report`. For a single-worker
spinoff `run show` exposes it as `data.report`; `node show` exposes both names:

```bash
# skill-example-ci: skip (the parser validates CLI argv, not shell pipelines)
taskfleet run show "$run_id" --output json | jq '.data.report'
# Node-level projection-compatible probe:
# skill-example-ci: skip (the parser validates CLI argv, not shell pipelines)
taskfleet node show "$run_id" n-0001 --output json |
  jq '.data.report // .data.last_report'
```

`run wait` folds in only the `summary`; the full `discussion_items`,
`spinoff_proposals`, and `wrap_up_recommendations` come from `run show` or
`node show`.

## Issue-driven runs: closing the issue

Only with the optional repository tracker enabled, for an issue-driven run outside driver mode the worker owns the issue lifecycle;
you resolve the closing contract while building the brief and write the concrete
slug, status, and agent identity into it rather than metavariables. For status,
a bug closes as `fixed`; a feature/task/improvement/chore closes as `done`.
If the repository
customises types or delivery statuses and no single valid status follows from its
schema, the brief says to stop before implementation rather than guess.

The worker marks work begun with `issuectl update <slug> --status in-progress --json`,
commits only that metadata path, and starts implementation from a clean
tree. After the final validated implementation commit and before `run merge`, it
runs `issuectl close <slug> --status <fixed-or-done> --stamp --as <agent> --json`.
The stamp rewrites the implementation commit's message with a
`Fixes-Issue: @<slug>` trailer, which is what the trailer-driven changelog reads,
without touching its tree; `.data.stamp.status` has to be `stamped` or `already_present`, since `skipped` (detached HEAD, merge commit, signed, or mid
rebase) or a missing stamp means the landing commit would be invisible to the
changelog, and that blocks the merge. The closure metadata path issuectl returns
needs its own commit: commit that metadata in a separate commit, leaving the tree
clean before `run merge`. Do not add a `Fixes-Issue` trailer or close an issue for a freeform run;
in driver mode the driver owns the issue and
the spawning skill never races the worker on it.

## Errors

Failures print a JSON envelope to stderr with a non-zero exit:

```json
{"schema_version": 1, "error": {"code": "<code>", "message": "..."}}
```

Branch on `error.code`; the message is prose. Codes you are likely to meet:

- `invalid_arguments` — missing or empty `--title` / `--task`, both `--task` and
  `--prompt-file`, or mismatched parent flags.
- `prompt_file_not_found` / `prompt_file_not_readable`.
- `no_tmux_session` — not inside tmux and no `--headless` / `--tmux-session`.
- `base_ref_not_found` — `--source-branch` does not resolve locally. Fetch or
  correct the name; do not create it.
- `direct_setup_failed` / `direct_creation_retained` — inspect the exact
  staging intent and checkout from `error.details`; never retry uncertain
  delivery by changing the key. `run create --worker-launch direct` is an
  explicit opt-in (or the operator's `[tmux] worker_launch` setting), not an
  automatic fallback for Workmux failures.
- `workmux_add_failed` — workmux refused (uncommitted changes on the source
  branch, a conflicting worktree path, or macOS PTY exhaustion mid-batch, which
  headless placement avoids). Materialization is rolled back.
- `unknown_profile` / `profile_required` — see the preflight above.
- `dry_run_unsupported` — `--dry-run` on a child create.
- `parent_not_found` — the driver's run id does not name a run.
- `supervisor_spawn_failed` — inspect `<dir>/supervisor.stderr.log` and
  `run show <run-id>`. Failed boot normally stops the worker and records a
  failed run without discarding the checkout. If shutdown was not confirmed,
  use `run cancel <run-id>` to retry it. A new attempt needs a new idempotency key.

`--dry-run` validates inputs and emits a `dry_run: true` envelope without
materializing anything.

## Install or upgrade `taskfleet`

This skill was installed for `taskfleet {{CLI_VERSION}}`. On the
first invocation in a session, run
`taskfleet version --output json`, parse the JSON, and read
`.data.version`. Compare it to `{{CLI_VERSION}}`:

- **Missing**: tell the user to install through a published distribution channel
  outside this repository workflow, then stop.

- **Older than `{{CLI_VERSION}}`**: tell the user the skill expects
  `{{CLI_VERSION}}` and suggest upgrading via the same channel they
  originally used (`brew upgrade open-habitat/taskfleet/taskfleet` or
  re-run the shell installer). Stop and wait — the `run create --kind spinoff` flag
  surface may have changed.
- **Newer than `{{CLI_VERSION}}`**: tell the user the installed skill is
  stale and stop. Refreshing installed bundled instructions is published-tool
  maintenance outside repository work; never run `skill install` as part of
  this workflow.
- **Equal**: proceed normally.

## Examples

```
# Freeform spinoff
/worktree-spinoff Process receipts batch 2026-05 with vision OCR

# Issue-driven (skill reads the issue, builds the task brief from it)
/worktree-spinoff extremely-quiet-otter

# Driver mode — /fan-out passes these
taskfleet run create --kind spinoff \
  --title "u-003-receipts" \
  --task "..." \
  --source-branch fan-out/2026-05 \
  --parent-run-id 01HZ... \
  --parent-node-id n-0001
```
