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

## Handoff to a follow-up worker

Direction from the maintainer: no running memo during the work. The brief already says what is being done. When the parent decides to change workers, the old one gets one last task, and the new one starts from its message.

1. **Handoff task.** The parent asks the worker to stop taking on new work, bring the current piece to a safe point, commit, and write a message to its follow-up: what is done, what comes next, what is unfinished or uncertain. The message has no length limit.
2. **Follow-up worker.** It gets the original brief, that message, the branch, and the location of the previous worker's session, which it searches when something is unclear instead of reading it whole.
3. **When the old worker cannot write** (allowance used up, crashed), the follow-up gets the same without the message and works out the state from the commits and the end of the session.

The last task reaches the worker as a steering message, for Claude workers too. `run message` supports only Pi there today; how to deliver it to Claude reliably, and what happens when the parent itself is handed over at the same moment, is being researched before the design is agreed.

First use by hand, on 24 December: a Claude worker at about 500,000 tokens got its last task as the answer to its own question. In about eight minutes it finished the open piece, wrote a 60-line message and ended. The successor's brief needed only the path to that message, what had changed, and the rule that facts win over the message.
