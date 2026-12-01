---
created: 2026-12-01
updated: 2026-12-01
type: feature
status: wontfix
priority: normal
provenance: other
provenance_detail: Open Habitat conversation-worker-takeover implementation
source_ref: taskfleet:01m8r16z8f0epbxa1csz5exywm/taskfleet-need:responsible-session
originating_run: 01m8r16z8f0epbxa1csz5exywm
originating_run_kind: spinoff
closed: 2026-12-01
---

# Mutable responsible session for a run, so a conductor handoff fences the old conversation's answers

## Description

## Problem

A conductor conversation that hands its workers over to a new conversation
cannot stop answering for them. `created_by_session` is the immutable creator,
and nothing in Taskfleet names the session that is *responsible* for a run
now. `run answer`, `run escalate`, `run message` and `run wait` accept any
caller, so the old conductor (still running) and the new one can both answer
the same worker's `node ask`. This was observed: a new conductor took over
nine runs from a handoff, and the old conversation, still alive, answered one
run's question before the new one saw it.

Open Habitat now records the takeover on its own side
(`open-habitat agent run update --current --run <id>`): the run moves to the
new conversation's worker list, rail and wake catch-up. That is display and
attribution only; it cannot fence a `taskfleet` command the old agent runs
itself.

## Need

A mutable responsible session per run, e.g. `taskfleet run adopt <run>
--to pi:<new> [--from pi:<old>]` (compare-and-swap, recorded, idempotent),
shown in `run show` / `run list` (and filterable like `--creator-session`),
with `run answer` / `run escalate` refusing a caller whose session is not
the responsible one (or at least warning). Child runs (`created_by_run`)
follow their parent. Habitat would then read the responsible session from
Taskfleet instead of its own record, behind the same attribution seam
(`belongsSpinoff`).

## Decisions

### 2026-12-01T06:14:13Z · @jari

(via Open Habitat conductor) Jari 1.12.2026: not doing this. That the previous conversation can still answer a taken-over run is a known property; it relies on the system being used correctly.
