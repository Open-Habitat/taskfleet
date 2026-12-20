---
created: 2026-12-20
updated: 2026-12-20
type: bug
reporter: conductor
status: testing
priority: normal
preparation: ready
---

# Worker cannot create a child run: worker_model_required

## Description

A Pi worker running inside a Taskfleet run cannot spawn a child run: `taskfleet run create --kind spinoff --profile sol ...` from the worker refuses with `worker_model_required`, also when the worker passes an explicit `--model-fallback PROVIDER/MODEL`. The same command from the parent conversation in the same repository succeeds. Observed three times on 20.12.2026 from release-driver workers (Pi, profile `sol`, Linux), which then had to ask the parent to staff the child.

Expected: a worker can create a child run with an explicit profile (and, where needed, an explicit model fallback) the same way its parent can, or the refusal names exactly what is missing and how to supply it.

Investigate which environment or selection input the nested create lacks (inherited trust default, profile resolution, creator-session attribution) and fix it; add a regression that creates a child from inside a worker environment.
