# Result: initialize an empty Linux home without a predecessor

`taskfleet run init-isolated --json` proves the legacy run, staging, idempotency, and abandonment namespaces have no records or unresolved writer evidence under the logical admission lock. An empty home selects isolated schema 4 by a durable rename. No legacy executable is invoked or recorded. A repeat is safe before and after the rename, including after native runs exist; missing or invalid policy within a published `formats/` is not recovered as empty.

Installers can read `data.state_transition.empty_home_init_platforms` for capability and `data.state_transition.active_policy` for the selected policy. Require successful initialization before selecting the router; `version` reports the layout but is not an admission readiness probe.

Late legacy runs stay in `runs/` and are visible as unqualified in `run list` and `run show`. Their mutations and keyed retries refuse until the existing staged gate enrolls an authenticated 0.28.x continuation. A same-policy activation with no legacy work can use the normal gate and recovery without enrolling a legacy writer. No runs are moved or rewritten.

Coverage is in `crates/taskfleet/tests/run_stores.rs`: empty and already initialized homes, legacy/ambiguous state, lock exclusion, interruption on either side of publication, malformed policy and recovery evidence, native-only upgrade recovery, and a real predecessor creating later and becoming routable only after explicit enrollment. A telemetry client already waiting for input before initialization is also tested against a subsequently created legacy run.
