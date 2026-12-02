---
created: 2026-12-02
updated: 2026-12-02
type: bug
status: fixed
priority: normal
provenance: agent
source_ref: taskfleet:01m8tgeazxcec80x9ve2vg5ytp/finding:parentless-run-context
originating_run: 01m8tgeazxcec80x9ve2vg5ytp
originating_run_kind: spinoff
lane: parentless-context
lane_seq: 1
preparation: ready
closed: 2026-12-02
---

# Run context tells a parentless run to ask and wait for a parent that does not exist

## Description

## Problem

The generated run context (`crates/taskfleet/src/harness/prompt.rs`) tells every worker: "When you meet a decision your brief does not settle, ask your parent with a plain shell command and wait for the answer", "your parent pushes after confirming the landing", and "Continue only on an actually received, authorized decision or a safe default". It also states that it takes precedence over the task text. The text is the same whether or not the run has a parent.

A run created by a program with `taskfleet run create --kind spinoff --headless` and no parent (`parent_run_id: null`) has nobody to answer: `taskfleet node ask` waits out its timeout and falls back to the default, and nothing pushes after the merge.

## Observed occurrence

Homebase's Open Habitat upgrade program hands a stopped target to such a run. In the v0.1.11 installation the hand-off agent, working on a host that was closed to its users, asked a parent that did not exist, timed out on a "stop" default, and left the host down. The brief has since been changed to say that nobody answers, but the generated context still claims precedence over the brief, so the two texts contradict each other in every parentless run.

## Direction

Generate the "Decisions and live replies" and "your parent pushes" passages from what the run actually has. For a run without a parent: say that nobody answers questions, that the brief and repository policy are the authority for decisions, that undecidable security or authority questions end in a `success: false` report, and that the merge lands locally and is not pushed by anyone unless the creator does it. Alternatively let the creator declare who decides (`--decider none|parent`), and print that.

## Resolution

### 2026-12-02T07:43:22Z · @issuectl

Fixed by an explicit create-time declaration, 'run create --no-parent', rather than by inferring a missing parent: a conductor that answers questions may record no parent run, creating run, or creator session, so those nulls cannot tell. With the flag the generated context says nobody answers, the brief and repository policy decide, an undecidable security or authority question ends in a success:false report, and the merge lands locally with nobody pushing; 'node ask' refuses at once with error.code no_parent and records nothing. The fact is manifest.no_parent. Without the flag the context is unchanged. A program that creates unattended runs must pass --no-parent to get this.
