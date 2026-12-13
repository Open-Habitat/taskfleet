---
created: 2026-12-13
updated: 2026-12-13
type: improvement
status: untriaged
priority: normal
provenance: ai-review
source_ref: taskfleet:01m9pzmekmqj8xs1sqgavz3jp7/review-finding:sha1:4e8031636a88d2400ffe51a3654fd80e003c96d4
review_source: ai-review
originating_run: 01m9pzmekmqj8xs1sqgavz3jp7
originating_run_kind: spinoff
labels:
- ai-review-model:claude-fable-5-2
- ai-review-model:gpt-6-astra
assessment_classification: CONFIRMED
assessment_outcome: SPIN_OFF
review_confidence: medium
review_severity: medium
review_target: Open Habitat part-b resolver diff against e47c24476; Taskfleet v0.27.0
---

# Bind the model resolver to the worker launch environment

## Description

Taskfleet's pre-launch model resolver runs in the selected checkout, but it does not necessarily see the environment of the worker that will run in that checkout. On Linux Taskfleet reuses a tmux server for the state home, and the server can keep environment from an earlier caller. The wire in `docs/MODEL-RESOLVER.md` accepts only `model` and `args`; changing a profile's Claude `--settings` is not a workaround because Taskfleet owns that option for its hooks.

For example, consider two launches using the same state home after the worker's configured Claude gateway has changed. A policy integration checking `ANTHROPIC_BASE_URL` or the settings named by `CLAUDE_CONFIG_DIR` can observe the current caller's values and approve the launch, while the subsequent pane still uses the earlier values. The user can unintentionally send unattended work to a paid route which the operator's guard intended to exclude. This follows from the server reuse in `crates/taskfleet/src/run/spawn.rs`, the caller environment used by `start_tmux` in `crates/taskfleet/src/linux_lifetime.rs`, and the reply shape in `crates/taskfleet/src/run/model_resolver.rs`.

Provide a versioned way to observe or bind the exact worker launch environment for the small set of variables that affect route selection. Prefer per-launch set/unset semantics without mutating the shared tmux environment. Do not copy credential-bearing environment into reports, logs or public manifest views. Cover fresh launches, children, retries and resident rounds with a synthetic route and a stale server environment. A resolver that cannot complete the check must still fail closed.
