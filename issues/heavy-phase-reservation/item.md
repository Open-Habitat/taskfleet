---
created: 2026-12-28
updated: 2026-12-28
type: feature
status: open
priority: high
---

# Reserve room for a heavy phase across launchers, and record what a worker used

## Description

Workers started from different places can together ask for more memory than the machine has. Each is reasonable alone, and nothing knows the sum. `crates/taskfleet/src/run/admission.rs` guards an upgrade; it does not share out memory. After a machine has run out, the peak and the reason of a lost worker are not recorded.

Offer an optional shared reservation for a worker's heavy phase, with the reason it waits and a way to cancel, and tie the real worker (not only the launching command: an old tmux server creates the pane) to a work group of its own.

## Next action

A design together with Open Habitat's `heavy-work-isolated`, so that both use one reservation.

## Acceptance Criteria

- [ ] Two simultaneous reservations never exceed the budget; a restart frees only stale ones.
- [ ] A worker started through an old tmux server is still inside its group; a worker that waits for a child does not hold the room.
- [ ] The supervisor reports the end of a group that was killed, with peak, reason and how complete the measurement is; the unfinished worktree is kept.
- [ ] Where the platform cannot do this, the feature says so.
