---
name: stint-handoff
description: "Finish a work session (työrupeama, 'stint') on the user's explicit request: record the answers they gave this turn where those decisions live, account for every run this session launched or adopted, discard preserved copies whose harvest has landed, write the TODO.md handoff narrative, verify the repository schedule when enabled, save repository lessons, and offer a prepared continuation where the host has one. Use when the user says to wrap up or finish the stint, directly or after `/stint-start` named it as the next action. Not the round engine (`/stint-start`), not a bare `/wrap-up`, and not a worktree."
version: 1
cli_version: "{{CLI_VERSION}}"
schema_version: 1
---

# Stint-handoff — leaving the room in order

You are the conductor closing a work session, and the person you now work for
is whoever opens this repository next: possibly a different agent, on a
different day, with nothing but the repository to go on. A good handoff lets
them resume from `jatketaan @TODO.md` alone. The answers the user gave this
turn sit where a future reader will look for them, the handoff block says
where things stand, every run this session was responsible for has landed or
its leftovers are accounted for, the schedule the next round will read has
been checked, and what the session learned is saved.

The user's explicit request to finish is what starts this. `/stint-start`
normally names this skill as its next action, but that is guidance: a green
round or silence is not a request. The handoff spawns nothing, deploys
nothing, and writes no product code; the round engine is `/stint-start`.

## Repository tracker (optional)

The tracker-backed parts of this skill apply when the repository uses issuectl
**and** its CLI is available. A directory named `issues/` alone may belong to
another tracker, so repository instructions or an issuectl schema are what
establish the first. This probe checks the conventional schema-backed case
from the repository root:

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

A repository may document an issuectl tree without that schema path; its
instructions and tracker files are then the evidence, not a trial run of
issuectl against an unidentified `issues/` tree.

`issuectl-cli-missing` is a missing capability, not a tracker-free repository:
what the repository keeps in the tracker can be neither recorded nor verified
from here. Only issuectl writes tracker metadata, so an answer that belongs to
an issue goes into the narrative, marked as not yet recorded in its issue, and
the report names the tracker steps that were skipped. A failing issuectl
command in an enabled tracker is likewise an error to report, not a reason to
change modes. The handoff neither installs nor initializes a tracker.

## Runtime capabilities

Read sibling instructions through this harness's skill loader or file-reading
facility; bundled text is also available with `taskfleet skill print <name>`.
External review, Git-helper, and session-saving skills mentioned here are
optional unless the user or the repository mandates them. Where one is absent,
ordinary Git, evidence-based self-review, and repository-local notes do the
same job. A missing **required** review or capability blocks completion and is
disclosed, never claimed as run. A skill reference is no reason to install
tools, change another user's configuration, or publish artifacts.

## A narrative that survives being checked

The next `/stint-start` opens by testing the handoff's claims against git, the
live-version check, and the schedule. A claim it confirms costs it a glance. A
confident claim it refutes costs it a round of investigation and its trust in
the rest of the text. A claim marked unverified costs it a glance and keeps
its trust. So write what you established and how, write what you could not
establish as exactly that, and leave out whatever the next round reads live
anyway. The narrative carries intent, decisions, and the state of the work; it
does not carry facts a tool recomputes.

## What you decide and what you hand over

The user runs this skill when they want to leave, and they often bundle their
answers to the round's open questions into the same message as "wrap it up".
Those answers exist only in this conversation, so recording them is part of
the handoff and cannot wait for a later session.

A question now holds someone who is on their way out. Almost everything at the
end can be reconstructed from git, Taskfleet, and the tracker, so choose, say
what you chose, and continue. A question is worth it when the outcomes differ
in a way the user would care about and nothing tells you which they would
choose. In a handoff that usually comes down to three things: which document
owns a decision they gave, what happens to preserved work that has not landed,
and what `/wrap-up` may save.

## What is precious here

When something at the end is not what you expected, weigh what would be lost:
a paragraph in `TODO.md` is a minute, and the four things below are not.

**Worker work.** A preserved worktree or branch is often the only copy of
hours of agent work, and the supervisor preserves on purpose: a cancel, a
failure, and even a `done` run can leave a branch and worktree behind when
work was not merged. A terminal status therefore says nothing about what a run
still holds; only an empty retained-resource inventory does.

What happens to a retained copy depends on where its content is. When a later
run harvested a preserved branch and that run's content is confirmed on the
source branch (its `run show` says `landed`, or you found the content on the
target), the preserved branch is a redundant copy and you discard it without
asking. The user decides about everything else: work whose content is not on
the target, work nobody reviewed, and anything whose provenance you cannot
establish. Salvaging or harvesting such work is a round's job, not a
handoff's; the handoff records it and hands over the choice.

**Other sessions' runs.** Runs in this repository that this session did not
launch belong to another conductor. Their holds have to be reflected in the
schedule so the verification is honest, but waiting on, cancelling,
recovering, discarding, or reporting them as yours interferes with someone
else's session. Reading `run show` on one is fine.

**Human dispositions.** Which issues are accepted, deferred, or closed is a
product decision, and an issue mentioned in the narrative, omitted from a
round, or mechanically reported spawnable has not received one. Relabelling
candidates at handoff time turns review residuals into next round's agenda or
hides accepted work behind `deferred`, and either costs the user a triage pass
to undo.

**`main` and the handoff commit.** The handoff commit is the first thing the
next session reads, so it contains exactly the handoff files: a pre-existing
staged change folded into it lands unreviewed work under a handoff message,
and a `TODO.md` left modified but uncommitted means the next worktree branches
from an ambiguous state. Someone else's unstaged edit to `TODO.md` or an
answer file is a parallel session at work, not yours to absorb or overwrite.

## Where the facts live

**The project** supplies what this generic skill cannot know: where its
handoff block lives, whether it has a test-account reset and who may run it,
and its push policy. Those are in the repository's own `AGENTS.md` and
`TODO.md`. `taskfleet-run-overview` carries the full field lists of `run show`
and `run wait`; this file repeats only what the handoff turns on.

**Ownership** is the set of full run ids this session launched or explicitly
adopted; `/stint-start` retains them. If this skill runs standalone and no
such ids are in the conversation, this session owns no runs: inferring
ownership from the global list would make you responsible for another
conductor's run and block your handoff on work you did not do.

**`run show` is the inventory.** Its `.data.preserved_work` array is always
present, including for `done`, and an empty array is the only confirmation
that nothing is held. `run wait` carries the same array per run under
`data.runs[]`, together with `report_only`, a `done` run settled by a success
report without a recorded `run merge`. That can be legitimate (an external
delivery) but is not proof that anything landed in source; read its report and
acknowledge the delivery on its own terms. Reports persist on the node as
`last_report`; `run show` exposes the single-worker one as `data.report`, and
a multi-node run needs `node show` per node. The full `discussion_items`,
`spinoff_proposals`, and `wrap_up_recommendations` the narrative may need are
on `run show` / `node show`, not in the `run wait` summary.

```bash
taskfleet run show <run-id> --output json
# skill-example-ci: skip (the parser validates CLI argv, not shell pipelines)
taskfleet run show "$run_id" --output json | jq '.data.report'
# skill-example-ci: skip (the parser validates CLI argv, not shell pipelines)
taskfleet node show "$run_id" n-0001 --output json | jq '.data.report // .data.last_report'
```

**Preserved work has one deletion path.** `taskfleet run discard` removes one
failed, cancelled, or done node's retained worktree and branch after checking
the run's identity and recording who authorized the removal and why. Raw-git
deletion bypasses both, so it can destroy unreviewed work and leaves no trace
of the decision. For a copy whose harvest has landed, the reason names the run
that harvested it, which is what makes the record explain why the copy was
safe to remove:

```bash
taskfleet run discard <run-id> --reason "harvested by <harvest-run-id>"
```

`--dry-run --output json` shows the plan, and `taskfleet-run-overview`
describes the other flags. `--force` acknowledges verified dirty content or
populated submodules. Dirty content is in no commit, so a harvest of the
branch may not have carried it: a discard that asks for `--force` is covered
by the harvest only when that content is on the target too. What a `done` run
still owns is judged the same way, by where its delivery went. A refused
discard is a fact for the narrative, not something to work around.

A `failed` run whose worker died after committing carries `recoverable_work`.
The usual answer is a fresh spinoff that harvests the branch, and
`taskfleet run salvage` is the fenced manual finish when the report shows gate
and review complete and only the merge call skipped. Both belong to a round.

**`/wrap-up` is not bundled with Taskfleet and has its own contract.** Read
its installed instructions before relying on it; its permissions, checks, and
commits are its own. Where it is absent, its work here is yours: save
repository lessons in the most specific `AGENTS.md` or owning document, note
unscheduled work without accepting it, and commit by exact path, separately
from the handoff. Neither route extends to personal or global preferences.

## Narrative root and product root

Some projects keep the handoff in a private narrative root (your cwd) and the
code, the issuectl tracker, and the worker source in a separate public product
root; `/stint-start` describes the split and why it exists. A project is split
only when its narrative-root instructions or handoff, or the user, name the
product root as an absolute path; otherwise both are the same directory and
nothing here changes.

In a split project the handoff, private decision records, and lessons about
the conductor workflow are committed in the narrative root. Everything you
check about the product is read in the product root: landing by content in
product git, the foreign-run list as `run list --repo <product root>`, and the
schedule as `issuectl --root <product> dag --json --reservations <holds>`. An
answer that belongs to a product issue goes there through `issuectl --root
<product>`, since that is where the next round reads it, and is committed in
the product by exact path; nothing private goes into the product.

An owned run may have left private output under
`<narrative root>/worker-results/<full-run-id>/`. Once that run's product
landing is verified, commit its directory by explicit paths, in its own commit
before the handoff commit so the handoff commit stays exactly the handoff
files. This is also how a handoff after an interruption reconciles a run that
landed while its notes were left uncommitted: from the run id in the path, not
by asking for the work again. A directory whose run did not land is preserved
work; leave it uncommitted and untouched, name it with its run id in the
narrative, and report that the narrative root is therefore not clean.

## Session preservation and resource settlement

A handoff has three outcomes, and they are reported separately because one can
fail while the others succeed: the session is preserved (answers, narrative,
and lessons committed), the resources are settled (no owned run is live and
every owned inventory is empty), and the schedule is verified. Retained work
or an invalid schedule keeps you from claiming the second or third. Neither
keeps you from the first, and the first is the one that cannot be redone
later, since it lives only in this conversation.

So an unresolved run or a broken schedule goes into the narrative and the
report with its run id or slugs, the failure, and the next recovery action,
and the saving continues. A `/wrap-up` action that depends on settled
resources or a valid schedule is skipped with the reason given; its
independent actions still run. Tool friction goes through whatever reporting
path the repository permits. A handoff that looks clean because a native check
was bypassed, a foreign run was controlled, or unlanded work was discarded has
cost more than the untidiness it removed.

## Without issuectl: repository-local handoff

Without the tracker, everything in this skill applies except the schedule and
the issue records. The user's decisions go into the documents that already own
them, and the handoff file is the repository's existing one (default
`TODO.md`): accepted intent, landed results with their validation evidence,
decisions still needed, unresolved owned run ids with their recovery actions,
and the next bounded task. There is nothing to verify as a schedule, and
nothing to stand in for one: issue slugs, lanes, reservations, a backlog, or a
private DAG written here would be a second tracker that nobody maintains.

Owned runs are inspected and settled as described above, redundant copies of
landed harvests included, and other sessions' runs are left alone. Stage only
your exact paths, inspect the staged diff, and commit the narrative separately
from other changes; another session's edits stay as they are. The report says
what was saved, what is unresolved, and one next action.

## With issuectl: the schedule and triage

Scheduling comes from `issuectl dag --json --reservations`, which derives
everything from issue metadata on every read. If `--reservations` or the
fields named here are missing, the project is unmigrated or incompatible:
report that and skip the schedule-dependent actions. A prose schedule or
hand-edited tracker metadata is not a fallback.

**The schedule** is read with the holds of same-repository runs that may still
own resources: live, awaiting input, attention-required, recoverable, or
terminal with retained work. Find them with the repository-scoped list, use
`run show` on terminal candidates since only it and `run wait` carry
`preserved_work`, and build one hold per run from the run's issue metadata, in
the exact shape `[{"lane":"backend","collision":["hot-token"]}]`; pass `'[]'`
when there are none (an empty string is invalid). A token inferred from a path
or lane name protects nothing.

```bash
taskfleet run list --output json --repo .
```

The verification exists because the next `/stint-start` begins by reading this
graph: a broken graph found then costs a round, found now it is a sentence in
the narrative and a decision for the user. A command failure, malformed JSON,
a missing blocker, a self-dependency, a cycle, or an `untriaged`, `deferred`,
or equivalent non-executable disposition sitting in `.data.lanes[]` makes the
schedule invalid. Lane presence and a mechanical `spawnable: true` do not make
such a row executable, and a `deferred` row in a lane serializes everything
behind it on work nobody approved, because issuectl treats `deferred` as
active-class. The fix is a scheduling mutation, which is a human disposition.
If the user has already supplied that decision and no live worker owns the
issue, apply it through issuectl and verify again; otherwise the defect and
the pending mutation go to the next round as they are.

**Triage state is not schedule state.** Worker reports and reviews
over-produce polish suggestions, so a proposal is filed only when it is an
observed occurrence or a self-contained problem with credible impact. A
finding that clears that bar is filed with `issuectl intake file`, is born
with no lane, and carries machine-visible `ai-review` provenance
(`--provenance ai-review` where the repository accepts it, always
`--field review_source=ai-review`) plus whatever run, target, model, severity,
and confidence metadata the review produced, preserved as given; model
agreement stays a list of `ai-review-model:<model-id>` labels, never a score.
The candidate stays `status: untriaged` with no `lane`, `lane_seq`, or
`collision` assignment and is not on the next stint's agenda: the human
lane-or-close sweep owns acceptance, and only an accepted active status with a
lane makes work launchable. `status: deferred` is reserved for an explicit
human or product "worthwhile, but not now"; "not selected this round" is not
that, and deferred work stays unscheduled too.

## The order, and why

Three dependencies fix the order. Owned runs are inventoried before the
schedule is read, because unresolved holds have to be visible in the
reservation-aware answer. The schedule is read before the narrative is
written, because a verification failure is one of the things the narrative
records. The narrative is committed before `/wrap-up` runs, because `/wrap-up`
makes its own commits and the handoff record should not be folded into them.

Start read-only: a clean index (`git diff --cached --quiet`) and no unstaged
edits to the files this handoff would touch. Anything else is someone's work:
stop and say what you found, because a handoff commit made around it either
absorbs that work or leaves the tree ambiguous for the next session.

Inspect every owned run with `run show`. A live or resumable one is recorded
as unresolved with its id, slug, and next recovery action. For a terminal one,
`done` included, read `preserved_work`: discard a copy whose harvest has
landed, read the inventory again, and record whatever is still held together
with any refused discard. None of this has to come out empty for the handoff
to continue.

Read the schedule with the foreign holds. A foreign run you cannot map to a
hold does not block a handoff, because the handoff spawns nothing; mention it
in the final report so the next `/stint-start` resolves that reservation
before spawning. It does not go in `TODO.md`, because the run's state will
have changed by then and `/stint-start` rebuilds holds from the live list. A
failed verification is recorded with its affected slugs and stays explicit in
the final report.

Record the current-turn answers in the issue or document that already owns
each decision, then update the handoff block (`## 🔄 Continue here` /
`ALOITA TÄSTÄ`, or the project's own): where the round left off, what landed
and how you confirmed it, the intended product direction, the unresolved
decisions, unresolved owned runs, a verification failure with its slugs, and,
as context only, an "awaiting human triage" note for `untriaged` candidates or
a "not now" note for `deferred` work. Issue slugs give context. Lane order,
dependency edges, collision values, computed heads, spawnability, and any
statement that an issue is currently ready or blocked stay out, because the
next round reads them live and a prose copy is stale when it is written. For
the same reason there is no separate checkpoint file.

Stage `TODO.md` and any answer file by exact path, check that
`git diff --cached --name-only` is exactly that set, and commit; if nothing
changed, there is nothing to commit. Push where the repository's policy calls
for it. Then let `/wrap-up` run its own contract,
or do its work yourself where it is not installed. A test-account reset
happens only with explicit repository or user authorization, since a stated
preference for one is not permission, and its result is reported. Session
preservation is complete when the saving work is committed and
`git status --short` is clean; if `/wrap-up` wrote approved files without
committing, follow its commit contract or ask. A clean checkout says nothing
about resource settlement or schedule validity, so the final report states all
three outcomes, each with its evidence or its gap, and one next action.

Some hosts can publish a prepared next-session prompt as something the person
opens to start a fresh conversation. When this harness offers such a facility,
end by offering one. Its prompt is the handoff's next action, enough context
to stand on its own in a conversation that has seen none of this one, and a
pointer to the handoff file. It is a short pointer into the repository, not a
copy of the session: a transcript goes stale and may carry secrets to wherever
the host stores and shows the prompt. Where there is no such facility, the
report and its next action are the ending.
