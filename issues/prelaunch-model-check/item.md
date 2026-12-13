---
created: 2026-12-13
updated: 2026-12-13
type: feature
reporter: conductor
status: open
priority: normal
provenance: other
provenance_detail: Open Habitat ADR 0046
source_ref: open-habitat:interactive-only-model-routes/part-b
lane: unlaned
preparation: ready
---

# Pre-launch model check through an environment-provided resolver

## Description

Open Habitat's ADR 0046 (model choice limits features) needs a generic pre-launch check for runs started from a Habitat environment: before launching an agent, taskfleet passes the selected harness and model arguments and the launch directory to a same-user resolver command the environment names (for example an environment variable pointing at the Habitat CLI), and either uses its concrete selection or returns its refusal (code `model_interactive_only` and one sentence) on create or resume, retaining it on the run for display. The check covers child launches, retries and every resident round, checks the actually recorded selection, and refuses to launch if the check cannot run. Taskfleet needs no plan list of its own; without a configured resolver nothing changes.
