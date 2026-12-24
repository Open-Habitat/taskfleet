---
created: 2026-12-25
updated: 2026-12-25
type: feature
status: open
priority: normal
related: ['@context-size-notices']
preparation: ready
lane: worker-handoff
lane_seq: 20
---

# Create a worker's successor with one command

## Description

Second step of the handoff agreed in `context-size-notices`. A parent that changes workers today writes the successor's brief by hand: the original brief, the old worker's message, its branch, the place of its session. The first uses showed that the hand work goes wrong (a wrong session path) and that a finished handoff reads as a failure.

## Acceptance Criteria

- [ ] The old worker ends its last task with a report that says it hands over; its status is `handed over` in `run show`, `run list` and `run wait`, not a failure, its branch and worktree are kept, and readers of today's JSON do not break.
- [ ] One command creates the successor of a run. Taskfleet composes its brief from the original brief, the old worker's message when there is one, the branch with its commits and any uncommitted work, and the exact path of the old session with the advice to search it and never read it whole. The parent can add its own text and choose another profile.
- [ ] It works also when the old worker crashed, was cancelled or ran out of allowance and left no message. It refuses while the old worker is alive.
- [ ] A run has at most one live successor; repeating the command returns the same one.
- [ ] The successor's brief says that the facts (branch, tests, its own run id) win over the message.
- [ ] `run show` names predecessor and successor both ways, so a host can draw the chain as one piece of work.
- [ ] When the successor lands, the predecessor's preserved copy can be discarded without force, and the command says so.
- [ ] The bundled skills describe the last task's text and this command, and when a handoff is not worth it.
