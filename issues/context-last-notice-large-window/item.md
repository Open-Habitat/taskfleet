---
created: 2026-12-25
updated: 2026-12-25
type: bug
status: fixed
priority: normal
related: ['@context-size-notices']
preparation: ready
lane: worker-handoff
lane_seq: 40
closed: 2026-12-25
---

# A worker near the end of a large window gives no last notice

The last notice at 85 % of the window comes only when the window is smaller than the largest threshold. A worker with a one-million window gives its last notice at 700,000 tokens and then grows to compaction in silence. For a cheap model the earlier notices are rightly ignored, so the one that matters, that the room is running out, never comes.

- [x] Every worker whose window is known gives one last notice at 85 % of it, besides the token thresholds below that.
- [x] A notice says which kind it is, a size or the end of the window, so that a parent can tell them apart without arithmetic.
- [x] When several notices are waiting, one wait delivers them together: the highest is reported and the lower ones count as given.

## Resolution

### 2026-12-25T00:51:32Z · @issuectl

Every known window now gets one last notice at 85% besides lower token thresholds; the notice carries kind size or window-end; one wait reports the highest pending notice and marks lower ones given. See result.md.
