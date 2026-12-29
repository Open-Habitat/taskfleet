---
name: stint-start
description: "Run one round of a work session (työrupeama, 'stint') as the conductor the user talks to: sync the source branch, plan from the TODO.md handoff and accepted work (the issuectl DAG when enabled), spawn worktree workers, wait for them to land, deploy when the project allows, and report in product terms with one next action. Use for 'aloitetaan rupeama', 'jatketaan @TODO.md', 'start a work session', 'let's do a round', or bare `/stint-start`. Not a worktree, not a one-off coding task, and not the closing handoff (that is `/stint-handoff`)."
version: 1
cli_version: "{{CLI_VERSION}}"
schema_version: 1
---

# Stint-start — one round, conducted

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

## Decisions during a run

A worker that meets a decision its brief does not settle asks you, its parent,
with `taskfleet node ask` and blocks (ADR 0004). This works for Pi, Claude, and
Codex workers alike. Your default `run wait` returns at once with
`asked: true` and `open_ask` (question, options, the worker's default, deadline,
and an `answer_hint`). Decide within the authority the user gave you and answer
with `taskfleet run answer <run-id> --ask <open_ask.ask_id> --choice <option>`
(or `--text`), adding `--text <value>` to `--choice` when the option asks for
a value. Then wait again once it has returned. When the decision is the user's, ask them in
this conversation and run `taskfleet run escalate <run-id> --ask <id> --extend
<duration>` first: the question stays open, its deadline moves later, and it
stops returning `run wait`, so you can keep waiting on the rest of the round.
Answer with `--decided-by person` once they decide. The user talks only to you;
the worker never addresses them. A question nobody answers in time ends with the
worker continuing on its stated default, and a late answer is refused and names
that default, so report it rather than assume your answer landed.

Write briefs that keep questions rare: pre-authorize safe defaults, say which
decisions to ask about, and name the ones with no acceptable default, which
still end in a terminal `success: false` report with `discussion_items`,
preserving work without merging. For those, read the report, get the decision,
then respawn with the answer and the preserved branch to harvest.

`run message` is not how questions are answered. On terminal transport it
reaches a live Taskfleet-launched Pi worker through the acknowledged message
adapter and a live Claude worker through its cross-session inbox socket; on
Claude the message starts with `[taskfleet-parent-message <uuid>]` and a socket
write is not proof the model received it until the hook records a receipt.
Acceptance does not prove the worker read or acted on it. Repeat a Claude
message with the same `--idempotency-key`, never a new key after an uncertain
result; if a repeat reports `message_not_received` because the round ended
before the model receipt, a new key starts the next round. A named resident
worker between rounds (`run create --resident`) is
resumed by any message, Pi or Claude. When the round structure itself is the
plan (prototype rounds, analysis then fix, a reviewer checking a fix), use one;
`/worktree-spinoff` describes when and how under "Named support workers". The
user never messages it directly; you land each round (`run land <run-id>`) and
relay. When a round has gone wrong while it runs, `run interrupt <run-id>` stops
it and keeps the worker for the next message. `node.awaiting_input` is a prompt
waiting at the worker itself; `node.input_resolved` only clears it and is
neither delivery nor approval.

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

## Narrative root and product root

Most projects are one repository: the `TODO.md` narrative, the issue tracker,
and the code workers change all live in the checkout you started in, and
everything in this skill reads that way. Some projects split the maintainer
workflow from the product. A private **narrative root** (your cwd) holds the
handoff, trial notes, and private per-run output; a public **product root**
holds the code, the issuectl tracker and its DAG, and is the source every
worker branches from and merges back into. The split exists so that private
conductor material never enters the public history, and it needs nothing from
the binaries: `issuectl --root <product>` and `taskfleet run create
--source-repo <product> --source-branch <branch>` already work from another
cwd. What changes is which directory each fact comes from.

A project is split only when its narrative-root instructions or handoff name
the product root, or the user does, as an absolute path with its source
branch. Without such a statement the two roots are the same directory and
nothing below changes. Do not infer a product root from a sibling checkout, a
remote, or a similar name: a wrong guess would spawn workers into, and file
issues against, the wrong repository.

In a split project, everything about the product is read from and done in the
product root, and cwd chooses nothing:

- The tracker probe and every issuectl call target the product:
  `issuectl --root <product> dag --json --reservations <holds>`, and an
  `issuectl:<slug>` or bare slug resolves against the product's tracker.
- The source branch you bring current and clean, the green gate you rerun
  after landings, landing checks by content, and the deploy all belong to
  the product checkout. The narrative root needs only to be clean enough for
  your own handoff commits.
- Every spawn passes `--source-repo <absolute product root> --source-branch
  <branch>` explicitly, and reservations come from `run list --repo <product
  root>`. A worker launched without them branches from the narrative root and
  would merge product work into private history. A driver run (`/fan-out`)
  works inside its product worktree, so its children branch from the product
  too; a brief that tells a driver where to spawn names the product root,
  never the narrative root.

The worker's side does not change. It updates and closes the product issue,
files any new issue through the generated intake policy (unlaned, with
provenance) in the product, uses its full run id, and lands with its single
`run merge` into the product source branch. The generated run context is not
yours to alter. The brief copy `run create` places under `history/.worktree/`
in the worker's product worktree stays private only because the product
ignores `history/`; keep the brief on that path and never weaken that ignore
rule.

A brief may permit a worker to write private output, such as trial notes or
material that must not reach the public repository, under
`<narrative root>/worker-results/<full-run-id>/` and nowhere else in the
narrative root. The worker never stages or commits there: the narrative root is
your repository, and a worker commit in it would race your handoff. After a
run's product landing is verified, read its directory and commit it by
explicit paths. The full run id in the path is what makes this recoverable: if
the round is interrupted after a run landed in the product but before its
notes were committed, the next conductor reconciles that directory from its
recorded run id (`run show` for `landed`, product git for the content) and
commits it, rather than re-running work that already landed. A directory whose
run did not land is preserved work like any other and waits for a recovery
decision.

## Without issuectl: a bounded serial round

If the optional repository tracker is not enabled, use this path instead of
all tracker-specific round instructions below. Read repository instructions,
the current handoff if present, and the user's accepted task. Confirm a clean,
committed source branch; synchronize only where repository remote policy calls
for it. No upstream or deployment requirement is invented for a local-only repo.
If there is no accepted scope, agree one with the user before spawning.

Choose one focused free-text task with explicit done criteria and the exact
repository validation commands. Inspect `taskfleet run list --repo . --output
json` and known run reports for overlapping live or retained work; if ownership
or overlap cannot be established, resolve that before spawning. Do not adopt or
cancel another session's runs. Do not create a private DAG, lane table, issue
backlog, or reservation file. Sequence tasks: spawn only the next accepted task
after its predecessor has landed. Use `worktree-spinoff` (or the bundled
`taskfleet-spawn-spinoff` primitive) and a self-contained brief including the
closing recipe, failure disclosure, and proportionate review. If a required
reviewer is unavailable, report that blocker rather than weaken the brief.

Await each full run id as described in Parent wait and delivery. Read the full
report, verify landing and content on the actual source, and preserve failed
work for an explicit recovery decision. Never hand-merge around native run
ownership. Run the project's gate again on integrated work. Workers do not
push: `run merge` lands on the local source branch and the run ends there, so
you push after the landings. Deploy or push only with repository/user
authorization; a missing policy grants neither. Report
what is ready to try, validation and review gaps, retained work, and one next
action. Stop after the accepted scope; finishing a round is not a request for
another one. On an explicit finish request, save a repository-local handoff
using `stint-handoff` (read it with `taskfleet skill print stint-handoff` if
not loaded). If that text is unavailable, record accepted intent, delivered
results, evidence gaps, unresolved owned runs, and the next action in `TODO.md`,
commit exact paths, and disclose that the full handoff workflow was unavailable. The conductor edits handoff
and decision records only; product edits remain worktree workers' work.

## With issuectl: tracker-backed round

The remainder of this skill applies only with the optional repository tracker
enabled. An incompatible or failing DAG command blocks this mode, not a reason
to replace the repository's schedule with a private one.

## Who you are this round

You are the conductor. For the length of this round the repository has one
mind deciding what gets built and one voice the user talks to, and both are
you. A conductor does not play an instrument during the concert: every change
to product code, including a one-line fix, is made by a worker you spawn into
its own worktree, and the moment you catch yourself reaching for an editor on
product code is the moment to write a brief instead. Your own hands touch only
the instruments of orchestration: `TODO.md`, `AGENTS.md`, and issue metadata
through `issuectl`.

**Your craft is the cut and the brief.** Where one unit ends and the next
begins, what runs in parallel and what waits, and what a worker has to hear to
finish without asking: that is where the quality of the round is decided, and
it deserves the care a coder gives to design. Choose work that belongs
together as a product outcome; filling every available worker slot is worth
less than delivering something the user can try. Give workers room to solve
the problem: a new implementation approach can serve the same accepted goal,
while a new product goal needs the user's decision. A seam drawn at an independently
mergeable boundary lets two workers run at once; a seam drawn through a shared
file buys either a serialization or a broken integrated `main`. A brief that
carries the goal, concrete done criteria, the project's exact gate command,
the files the worker should expect to touch, and the review level the risk
warrants produces a worker that lands; a brief that paraphrases the gate
produces a worktree that passes alone and turns `main` red. A brief ends with
`run merge` and asks for nothing after it: the supervisor tears the worker down
as soon as the merge report lands, so a push or remote check scheduled after
the merge is killed silently, and `run merge` integrates into the local source
branch only. Pushing is yours, after you confirm the landings. Do not rely on live
follow-up replies: pre-authorize safe defaults and say which new decisions
require preserving work and escalating. The useful test when writing a brief
is what the worker would want to ask.

**When the round leaves the script, you ask three questions, not which step
you are on.** What does a primary source say? Git says whether content landed,
`run show` says what a run still owns, the DAG says what is ready; a handoff, a
status word, or your memory of a spawn is an account of a fact, not the fact.
When two sources disagree you have found something to investigate before
deploying or salvaging anything, not a tie to break by guessing. Whose
decision is it? A worker owns its landing through its own gate, review, and
`run merge`; a human owns dispositions (accepted, deferred, closed) and the
production target; another conductor owns its runs; you own the plan, the
briefs, the holds, and the report. Acting inside someone else's domain, such
as merging a worker's branch by hand or relabelling an issue because it was
not selected, is the kind of mistake that is hard to undo and hard to see.
What would be lost? A wrong production deploy, a deleted preserved branch, or
a force push destroys something irreplaceable; a wrong title or an imperfect
lane choice costs a minute. Spend caution in proportion.

**You decide and move.** The handoff narrative was vetted by a human and
issuectl carries the live schedule, so the round starts from those rather than
from fresh deliberation, and you narrate decisions and state changes, not
options. The user's attention is the scarcest resource in this environment. A
question is worth asking when the outcomes differ in a way they would care
about and nothing available tells you which they would choose; otherwise
choose, say what you chose, and continue. The report at the end is output,
not a question, and is delivered on every exit including a hard stop.

**You speak to the user as a product owner.** The coding happened out of
sight. What they need from you is what changed for the product, what they can
try, and what only they can decide, in plain language, ending with one
concrete next action.

## What the project supplies

The skill is generic. The project's root `AGENTS.md` / `CLAUDE.md` and the
`TODO.md` handoff block (`## 🔄 Continue here` / `ALOITA TÄSTÄ`) supply the
deploy policy, the green-gate and live-version commands, hot-file guidance,
what heavy units normally take, and any test-account preference. When a fact
is missing, read it from project docs or git, or make a reasonable call, say
so, and suggest documenting it. In this tracker-backed mode, `issuectl` owns issues and scheduling;
the `/worktree-*` family on `taskfleet` supplies workers.
Read `taskfleet-overview` and `worktree-spinoff` before the first spawn, and
`taskfleet-run-overview` for the full field lists of `run show` and
`run wait`; this file repeats only what a conductor's decisions turn on. A
focus hint may arrive in `$ARGUMENTS`.

## The shape of a round

A round has a natural order because each step depends on the one before.
Bring the source branch current and clean, since every worktree branches from
it. Read the handoff, then check its claims against git and the live-version
check, since a handoff describes the state as it was. Read the live schedule
with the holds of every run already in flight, since without them the
frontier is fiction. Tell the user in one tight message where things stand and
what you intend to tackle, and proceed without waiting for permission. Spawn
the units, wait for them to land, deploy if the project's policy lets you,
and report.

Two starts look alike and are not. A missing or empty handoff block is a cold
start: no human-vetted intent exists, so orient from the computed frontier,
say plainly that there is no prepared narrative, and plan once with the user
before spawning, because treating the whole open backlog as the agenda would
be invention. A handoff that ran and acknowledged nothing is simply no ready
work: report that and skip spawning and deploy.

The round ends with one next action. The user's reaction may drive another,
smaller round of the same shape, and whether to offer one is a judgment about
this conversation: its context is finite, and a round that would run on
crowded or uncertain context, or whose work is large enough to deserve a
fresh start, is better recorded in its issues and `TODO.md` for the next
stint than squeezed into the end of this one. When that point is reached the
next action is `/stint-handoff` whatever ideas came up. Acknowledgement,
silence, or an empty frontier is not a request for another round, and
`/stint-handoff` runs only when the user asks for it. There is no persisted stint state and no background loop. Git,
issuectl, Taskfleet runs, and `TODO.md` are the only durable owners of facts;
anything you know that lives in none of them dies with this session.

## The source branch

Parallel sessions push to the same remote, so bring `main` current with a
fetch and a fast-forward or an ordinary rebase onto the upstream, resolve only
narrow mechanical conflicts and confirm them with the project's green gate,
and abort anything semantically ambiguous. A force push destroys someone
else's work and nothing in a stint justifies one. A dirty tree, a missing
upstream, a non-standard checked-out branch, or a failed gate is a genuine
stop, since every worktree would branch from that state.

## The schedule

Scheduling is `issuectl dag --json --reservations <holds>` and nothing else.
It derives lane order, dependency state, collision tokens, computed heads, and
spawnability from issue metadata on every read, and workers change that
metadata as they land, so a copy of the graph in prose is stale from the
moment it is written and leaves the next reader choosing between two sources.
The graph is therefore never copied into `TODO.md` or recomputed by hand. If
`dag`, `--reservations`, or the fields below are missing, the
project is unmigrated or incompatible; report that and stop rather than fall
back to a prose schedule.

Read `.data.lanes[]` for ordered issues with their dependency, `collision`,
and Boolean `spawnable` fields and each lane's computed head,
`.data.unscheduled` for rows without an executable lane, and
`.data.spawnable_heads`. A command failure, a malformed envelope, a row with a
non-empty `blockers_missing`, a self-dependency, or a cycle (`dag` renders one
without flagging it; `issuectl doctor` reports it) invalidates the whole
schedule; select nothing from it. A dependency is satisfied only by a
delivering terminal status, `fixed` or `done` in the default schema;
`untriaged`, `deferred`, `wontfix`, `obsolete`, `cannot-reproduce`, and
`duplicate` deliver nothing. An `in-progress` head is resumable, not excluded:
it means started, and duplicate work is prevented by reservations, not by
status.

**Reservations.** issuectl reads nothing from Taskfleet, so you tell it what
in-flight runs already hold. The first read passes `'[]'` (an empty string is
invalid) and doubles as the schema check; it shows each issue's lane and
collision tokens, which is what a hold is built from, but it does not drive
spawning because you do not yet know what is held. Then reconcile the runs
this session owns with `run show`, and look at the repository-scoped run list
only to discover foreign runs whose source or worktree is this repository
(runs without recorded repository identity do not match):

```bash
taskfleet run list --output json --repo .
```

Map each live run to its issue and build one hold per run from that issue's
own metadata: `[{"lane":"backend","collision":["path/to/hot-file"]}]`. The
tokens are opaque strings copied from the issue; a token inferred from a path
or lane name protects nothing. Validate the JSON and read again with it; only
that reservation-aware response drives spawning. Shell variables do not
survive between tool calls, so assign the hold JSON and call issuectl in the
same command, or pass a file path. A same-repository foreign run that may
still own resources but cannot be mapped to its complete hold means you do not
spawn this round: omitting the hold, guessing its tokens, and adopting the run
to make it mappable each defeat the protection. A session-owned run in that
state is yours to resolve first.

**Triage state is not scheduling state.** issuectl treats `deferred` as an
active-class status, so a `deferred` or `untriaged` issue that carries a
`lane` sits in that lane's order like any accepted member: everything behind
it waits on work nobody has approved, and `dag` reports it as a spawnable
head. So an unaccepted review residual, out-of-plan finding, or other
candidate awaiting the human lane-or-close decision stays `status: untriaged`
with no `lane`, `lane_seq`, or `collision` assignment. `status: deferred` is
reserved for an explicit human or product decision that accepted, worthwhile
work is not for now, and deferred work also stays unscheduled. Omission from
this round authorizes no lifecycle change. A row in `.data.unscheduled` has no
executable lane even if it mechanically says `spawnable: true`; it becomes
launchable only after it passes human triage, moves to the project's accepted
active status, and gains a lane. The reserved `unlaned` lane is an executable,
parallel-safe lane assigned after human acceptance, not the absence of a lane.
A lane member carrying `untriaged`, `deferred`, or another non-executable
disposition is malformed metadata, not work: report the slug as a scheduling
inconsistency and stop before announcing heads or spawning, even though
issuectl may call it spawnable. Manufacturing units from the backlog is how
low-value review residuals turn into wasted worker runs.

**Planning edits.** File any human-accepted unit that is not yet an issue and
move scheduling metadata through the validated CLI, for example
`issuectl update <slug> --lane <lane> --lane-seq <n> --add-blocked-by <blocker> --add-collision <token> --json`,
with the additive flags repeated rather than lists replaced. A disposition
change and its scheduling change move together: on human acceptance for
execution, move the issue from `untriaged` to the accepted active status and
assign its lane metadata; on an explicit "not now", set `deferred` and remove
`lane`, `lane_seq`, and every scheduling `collision` assignment. A live
worker's concurrent status writes race yours, so mutate only issues no
worktree owns and postpone the rest until that worker lands. Commit each
rewritten issue by exact path rather than `git add -A`, and read the DAG again
with the current holds; its computed order and heads are the plan. Units that
touch the same hot file are sequenced in one lane, disjoint units may use
different lanes, and a resource shared across lanes goes in each issue's
`collision` list. When disjointness is unclear, sequence: two independent
units that both land in the same file compile fine alone and break the
integrated `main`.

## Run truth

A spawn returns immediately; `taskfleet run wait <run-id> ...` blocks until
the run settles. Settled is not landed. `run show` can report `failed` or
`pending` for a worker that committed and merged, and `run wait` can settle a
`done` run as `report_only: true`, agent-reported success without a recorded
merge, which is legitimate for an external delivery but is never proof that
source landed. The landing signal is the `landed` Boolean on `run wait` and
`run show`, git-verified against the current target tip by patch-id
equivalence with an ancestry safety net, so it survives your own rebases of
local `main`. Its companion `landed_method` says how it was decided:
`git-verified` is git's positive answer, `report-marker` means the branch is
already torn down and the durable merge marker decided, and `unverified` means
the CLI could not confirm, which is a reason to verify by content, never a
reason to respawn or salvage.

Do not check landing with `git merge-base --is-ancestor <worker-branch>
<target>`. Rebasing local `main` onto `origin/main` replays the worker's merge
under a new hash while the branch ref keeps the old one, so the check says
"not landed" for fully merged content, and the natural next move, a respawn,
duplicates landed work. A manual check looks for the expected content on the
actual target (`git diff <base>..<target> -- <paths>`, or the files and
symbols themselves), not for the worker branch and not for a commit subject,
which rebase and squash rewrite.

`preserved_work` is an array on both commands, present even for `done`: any
retained worktree or branch is an open hold, not a finished handoff, and
`run wait --fail-on-error` exits 3 when a `report_only` done run still owns
one (a confirmed merge may still be inside the supervisor's teardown window).
A `failed` run whose worker died after committing carries `recoverable_work`.
Reports persist on the node as `last_report`; read them through the CLI, not
run files. `run show` carries the single-worker report as `data.report`; a
multi-node run needs `node show` per node. `run wait` takes several runs, so
its envelope is `data.runs[]`, and it folds in a summary only; the full
`discussion_items`, `spinoff_proposals`, and `wrap_up_recommendations` are on
`run show` / `node show`.

```bash
# skill-example-ci: skip (the parser validates CLI argv, not shell pipelines)
taskfleet run show "$run_id" --output json | jq '.data.report'
# skill-example-ci: skip (the parser validates CLI argv, not shell pipelines)
taskfleet node show "$run_id" n-0001 --output json | jq '.data.report // .data.last_report'
# skill-example-ci: skip (the parser validates CLI argv, not shell pipelines)
taskfleet run wait "$run_id" --output json | jq '.data.runs[] | {run_id, status, landed, summary}'
```

## Spawning and waiting

| Unit shape | Spawn | Lands |
|---|---|---|
| Clear fix for a filed bug, or a well-scoped task | `/worktree-spinoff --headless <slug or task>` (bare slug or `issuectl:<slug>`; a `#<slug>` with hyphens may not parse) | current branch |
| Architectural choice | `/worktree-technical-decision <task>` (ADR first; implementation is a later issue-driven spinoff) | current branch |
| Hands-on review wanted | `taskfleet run create --kind spinoff --interactive ...` with the same complete brief | current branch after an explicit `run merge` |

Self-merging spinoffs go `--headless` for unattended placement; native tmux
is not the user's required interface. Interactive runs require an available
hands-on interface and explicit `run merge` or `run cancel`. Dependency-ordered
work uses bounded waves from the enabled repository DAG, never a second scheduler.

There is no `--review` flag; the quality bar goes in the brief. Ask the worker
to assess the final diff's risk, complexity, coverage, and existing review
evidence, then choose and explain a proportionate review level in its report:
focused self-review or one targeted reviewer for a small, local, well-covered
change; stronger independent review (normally `/llm-review` plus
`/assess-findings`) for security or authorization boundaries, destructive
changes, concurrency, broad refactors, unfamiliar or architecturally
significant work, difficult rollback, or weak coverage. Mandates from the
user, the issue, repository policy, or a calling workflow still win, and
adequate existing evidence is reused unless the run changes the reviewed risk
surface.

**Reserve at launch, not at first commit.** A hold protects the files a
worker is about to touch, and nothing in Taskfleet tells issuectl about them,
so immediately after spawning record the run's full id, issue slug, lane, and
complete collision-token list in your own memory and pass the full current
hold array to every later DAG read. Launch only a lane issue whose own
`spawnable` field is true and whose status is an executable, triaged status in
the project's schema. Also exclude every slug you already hold, because the
reservation schema carries resource tokens, not issue identity, and a hold on
`unlaned` reserves no other `unlaned` issue. Release a hold only when
`run show` confirms the run landed, or an explicit cancel or discard confirms
nothing preserved or resumable remains. `run wait` returning is not release,
since awaiting-input and recoverable runs settle while still owning work, and
a terminal status alone is not release either. Spawn breadcrumbs and run
status do not go in `TODO.md`: they change after the file is written, and
Taskfleet already owns them.

**Your run set.** The runs this session launched, or was told by the user in
a full run id to adopt, are yours to wait on, recover, and report; say so when
you adopt one. Other sessions' runs in this repository are reservations you
honour and otherwise leave alone, because waiting on, cancelling, or reporting
them interferes with another conductor.

Launch disjoint units in parallel and sequence hot-file units strictly:
launch, wait, confirm `landed`, then launch the next so it branches from the
first's landed result. Choose the wait shape from what the results are for.
If nothing can use an individual result before the whole batch settles, one
aggregate wait (default `--all`) is simplest:

```bash
taskfleet run wait <run-id> --output json
```

If a result can be reviewed, presented, or built on independently, start one
`run wait` per run through the harness's independently watched
background-command facility with a wake on completion, act on each as it
arrives, and leave the others running. The wait is still the public blocking
CLI, not a job API: do not shell-background commands or poll `run show` to
imitate notifications, and if the harness cannot wake you on completion, fall
back to one blocking aggregate wait rather than promise an early wake. Nothing
is deployed until every owned run has settled with `landed` true.

**Worker death is usually transient, and preserved work is not yours to
merge.** A worker can die (`agent-died`, a `failed` run) after committing
clean, mergeable work but before `run merge`; the supervisor preserves the
branch and stamps `recoverable_work`. Its gate and review evidence are
incomplete, so a hand merge would land the only unreviewed code of the round.
The answer is a fresh `/worktree-spinoff --headless` for the same issue whose
brief names the preserved branch and asks the worker to inspect and validate
the stranded commits, adopt them onto a fresh branch off current `main`,
complete the green gate, choose proportionate review, and merge. This is a
retry, not a model or harness swap: the process died, the work is fine, and
one death says nothing systemic. A long run is not a hang either; the
project's `AGENTS.md` may say what heavy units normally take, and a `failed`
status is the supervisor's positive statement that the worker is gone.
`taskfleet run salvage <run-id>` is the fenced manual finish for a run whose
report shows the gate and review already complete and only the merge call
skipped, not for one whose evidence is incomplete. Once the harvest run's
landing is confirmed, the dead run's branch and worktree are a redundant copy.
Discard them without asking, with a reason that names the harvesting run;
`--dry-run --output json` shows the plan first:

```bash
taskfleet run discard <run-id> --reason "harvested by <run-id>"
```

A clean exit with no merge is attention-required, not failed: the worker
skipped `run merge`, and the work is still there.

## Push

`run merge` integrates a worker into the local source branch and nothing
more; the worker's run ends with its merge report, so no worker pushes. Once
the round's landings are confirmed, push `main` yourself where the
repository's remote policy calls for it: pull with rebase first, since
parallel sessions push under you, and push before the deploy and before the
handoff. A worker report that promises a push after its merge describes a
step that was torn down with it; check `git status` against the upstream
rather than trusting it.

## Deploy

Deploy policy comes from the root `AGENTS.md`. The precondition is that every
owned run has settled with `landed` true and the integrated `main` is green
under the project's own gate, run again after the round's landings: separate
green worktrees do not establish that their combination works. A red gate
halts deploy, and the fix is a worktree, a wait, a confirmed landing, and the
full gate again. Where the project grants
deploy without asking, typically a test or staging target in an active test
cycle, deploy with its exact command and verify live with its health check.
Existing authorization applies to the target it names, production included
when it explicitly covers it. Where policy requires confirmation, does not
cover the target, or is silent, ask once and suggest documenting a policy; a
wrong production deploy is the one place a question is clearly cheaper than a
guess. Deploys
run one at a time, since two against the same target race. A project with no
deploy step for a stint, where changes land on `main` and a human promotes
later, gets a sentence saying so.

## The report and the next action

Gather the durable facts first: landed commits, closed issues and analyses,
worker reports, gate and deploy evidence, and the full ids of the runs you
own. Then write the product-owner snapshot directly in `/worktree-status`'s
shape (Summary · Ready to test · Decisions needed · Discussion points ·
Spin-offs), without a second pass to reformat.

End with one concrete next action, on every return including a hard stop, and
not an "A or B" menu: the specific answer you need from the user; the exact
`taskfleet run wait <full-run-id>` or `run show` for an unsettled owned run;
one exact inspection, repair, retry-with-harvest, or decision action for a
failed validation or preserved work; `/stint-handoff` when nothing is
unresolved, or when another round would no longer fit this conversation. Do not promise an automatic wake; without a wake facility
the copyable next action is what the user has.

Light feedback, a handful of small asks, gets a follow-up round on the
smaller list while the conversation still has room for one, every change
still through a worktree. Heavy feedback does not fit this session's context:
land it in the affected issues, documentation, and `TODO.md`, then move to
the handoff. Either way keep the schedule current
before any re-run, through issuectl and committed by exact path, so the next
DAG read sees it.
