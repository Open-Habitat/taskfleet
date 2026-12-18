# Result: run and keyed-request routing

The 0.29.x router reads one `run list`/`run wait` view and resolves run selection across the legacy and schema-4 stores. It checks full run identifiers before routed controls, fails on duplicates, and calls the retained writer by authenticated installation path and recorded digest, never by PATH. Children use their parent's writer. Merely inspecting a run does not replay its events.

Both create modes continue to use the original shared per-key lock. Reservation version 2 means the run belongs to the isolated store. A 0.28.1 retry rejects it before dispatch or reclaim; a newer CLI follows a version-1 reservation through the legacy writer even when it is unpublished. Retries do not translate the old writer's cleanup or lease evidence.

## Decisions for later review

- **No new read DTO or file adapter.** Consumers which currently glob `runs/` must use `run list`, `run show`, `run wait` or `event tail` before qualifying activation. Public commands select the logical home, not a physical store. Process-wide tmux session maintenance stays scoped to the current writer. `doctor` reads both; safe PID-file repair acts only on its native store, while legacy supervisors can be recovered with routed `run reattach`.
- **No new cross-store coordination mechanism.** There is no global resident-name lock; old binaries can still create colliding names, so ambiguous convenience selectors refuse and the caller uses a full ID. Native launchers pin their CLI; preserving already-generated predecessor launchers, compatible configuration and per-home installation policy belongs to admission.
- **Keep the qualification test narrow.** Exercise real 0.28.1 with the two key formats, both create modes, an interrupted caller create, legacy continuation and failed access to isolated records. Do not duplicate the existing same-format resident, merge and supervisor suites into a full predecessor matrix. No retention wrapper, schema-5 work or deployment is included here.
