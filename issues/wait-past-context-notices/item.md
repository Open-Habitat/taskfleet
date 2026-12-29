---
created: 2026-12-29
updated: 2026-12-29
type: improvement
reporter: jari
status: in-progress
priority: normal
provenance: agent
provenance_detail: worker brief
source_ref: taskfleet:01mb06cdy8tdq9tk7wgcazyjkj/task
originating_run: 01mb06cdy8tdq9tk7wgcazyjkj
originating_run_kind: spinoff
---

# run wait: let a caller wait past context-size notices

## Description

## Description

`taskfleet run wait` ends with exit `5` at every context-size notice from a live worker. The notice is meant to reach the parent agent (`docs/CONTEXT-SIZE-NOTICES.md`), but on models with a large window a run produces several of them. A parent that does not act on a notice has to wrap `run wait` in a shell loop that starts it again. The wrapper costs more than typing: a host that recognises `taskfleet run wait` by its command no longer knows the process as a wait, reminds the agent that nothing is waiting, and asks the person before stopping it.

Add an option to `run wait` that says in the command itself that context-size notices do not end the wait. The wait continues; every notice is still told on stderr as it arrives, included in the final envelope, and recorded as delivered exactly as today. The default stays as it is.

The option must work with `--any` on several runs, with `--terminal`, and with `--timeout` and `--check-in`. When a notice and a settlement occur together, nothing is lost. A restarted wait must not tell a notice twice.

The help and the bundled skills that explain how to wait say when to use the default and when to use the new option.

## Acceptance Criteria

- [ ] `run wait` has a canonically named option that keeps waiting past context-size notices; without it, exit `5` and `data.outcome: "context-size"` are unchanged.
- [ ] With the option, each notice is claimed durably, written to stderr as it arrives, and collected in the final envelope; the wait ends only on its normal settle condition, timeout, or check-in.
- [ ] `--any` with several runs, `--terminal`, and `--timeout`/`--check-in` are covered, including a notice alongside a settlement in the same poll.
- [ ] Restarting the wait does not deliver an already delivered notice again.
- [ ] Help, `docs/CONTEXT-SIZE-NOTICES.md`, and the bundled waiting guidance explain the two modes.
