---
created: 2026-12-24
updated: 2026-12-24
type: feature
reporter: jari
status: open
priority: normal
---

# Tell the parent agent when a worker's context passes a size threshold

## Description

A worker on a model with a very large context window grows without anyone noticing. In one week of one maintainer's Claude workers, 19 of 230 sessions passed 500,000 tokens and the largest reached 967,000, because automatic compaction comes only close to the window's end. Every further turn reads the whole context again, so a large part of the usage allowance goes to re-reading. Nothing tells the parent agent, although the skills ask it to replace a helper whose context is nearly full.

## Agreed direction

The parent agent gets a notice at certain sizes and decides itself what to do. The worker is not stopped, compacted or limited.

## Proposal, to be agreed in detail

- `run wait` returns with an outcome of its own when a worker first passes a threshold, as it does for a worker's question. The parent then starts a new wait. Each threshold is reported once per worker.
- Thresholds are token counts, not shares of the window: a share would be far too late on a one-million window. Suggested defaults: 300,000, 500,000 and 700,000, configurable. For a smaller window, a last notice before it is full.
- The notice has the current size, the model, how fast the size grows, and when the worker last committed, so that the parent can judge without reading the worker's session.
- `run show` and `run list` carry the size for Pi, Claude and Codex workers alike, so that a host interface can show it too. Where a harness gives no size, it is reported as unknown.
- The skills say what the parent can do: let a nearly finished worker finish; ask a Pi worker to commit and close; or cancel the worker and start a fresh one from its commits and notes.

## Open

- A running Claude worker cannot be sent a message today, so only letting it go on or replacing it is available there.

## Proposal: a short handoff the worker keeps as it goes

A fresh worker continues from commits, but commits do not say what is unfinished. A running Claude worker cannot be asked for a summary when it is replaced, and one stopped by a usage limit cannot write one, so the note has to exist already.

- Each worker keeps one short handoff in its run, outside the repository, and rewrites it at every commit and before a long wait. Five parts: the goal and what is done (with commits); what remains, next step first; which checks passed on which commit and which did not finish; what was tried and rejected, and why; open review findings and questions.
- Decisions and proof stay in the issue's `result.md`; the handoff only points to them.
- `run create` can start a worker from an earlier run: it gets the original brief, the handoff and the branch, so the parent writes only what has changed.
- The size notice says how old the handoff is.

To be agreed before implementation.
