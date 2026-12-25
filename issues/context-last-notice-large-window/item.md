---
created: 2026-12-25
updated: 2026-12-25
type: bug
status: open
priority: normal
related: ['@context-size-notices']
preparation: ready
lane: worker-handoff
lane_seq: 40
---

# A worker near the end of a large window gives no last notice

The last notice at 85 % of the window comes only when the window is smaller than the largest threshold. A worker with a one-million window gives its last notice at 700,000 tokens and then grows to compaction in silence. For a cheap model the earlier notices are rightly ignored, so the one that matters, that the room is running out, never comes.

- [ ] Every worker whose window is known gives one last notice at 85 % of it, besides the token thresholds below that.
- [ ] A notice says which kind it is, a size or the end of the window, so that a parent can tell them apart without arithmetic.
- [ ] When several notices are waiting, one wait delivers them together: the highest is reported and the lower ones count as given.
