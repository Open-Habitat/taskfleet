---
created: 2026-12-13
updated: 2026-12-14
type: improvement
status: done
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
lane: model-resolver
closed: 2026-12-14
commits:
- hash: b139f5a1f1a866b1ec4a51ed6c5ddeb64110a3a8
  summary: bind the checked inputs to the worker environment
---

# Bind the model resolver to the worker launch environment

## Description

Taskfleet's pre-launch model resolver runs in the selected checkout, but it does not necessarily see the environment of the worker that will run in that checkout. On Linux Taskfleet reuses a tmux server for the state home, and the server can keep environment from an earlier caller. The wire in `docs/MODEL-RESOLVER.md` accepts only `model` and `args`; changing a profile's Claude `--settings` is not a workaround because Taskfleet owns that option for its hooks.

For example, consider two launches using the same state home after the worker's configured Claude gateway has changed. A policy integration checking `ANTHROPIC_BASE_URL` or the settings named by `CLAUDE_CONFIG_DIR` can observe the current caller's values and approve the launch, while the subsequent pane still uses the earlier values. The user can unintentionally send unattended work to a paid route which the operator's guard intended to exclude. This follows from the server reuse in `crates/taskfleet/src/run/spawn.rs`, the caller environment used by `start_tmux` in `crates/taskfleet/src/linux_lifetime.rs`, and the reply shape in `crates/taskfleet/src/run/model_resolver.rs`.

Provide a versioned way to observe or bind the exact worker launch environment for the small set of variables that affect route selection. Prefer per-launch set/unset semantics without mutating the shared tmux environment. Do not copy credential-bearing environment into reports, logs or public manifest views. Cover fresh launches, children, retries and resident rounds with a synthetic route and a stale server environment. A resolver that cannot complete the check must still fail closed.

## Triage analysis

**Verdict: confirmed. Severity: medium.** On Linux, reusing Taskfleet's tmux server can let a policy check approve one Claude route while the worker starts with another. This requires a route-sensitive resolver and a difference between the launch caller's environment and the pane's. A matching environment or a route fully pinned independently of these variables avoids this example. The concrete risk is unattended work going through a gateway the operator meant to exclude, with possible charges to the wrong account. The test did not send traffic or establish an actual charge.

**Affected area and cause.** `crates/taskfleet/src/run/model_resolver.rs` starts the resolver as a child of the launching Taskfleet process (the CLI for create, child create and resident resume; the supervisor for automatic retry). `spawn.rs` reuses a live tmux server for the state home, and `linux_lifetime.rs` supplies the caller's environment when starting a new service, not on reuse. A pane starts from tmux's global/session environment. The create/retry gate makes the resolver's working directory match the pane's checkout; it does not make their environments match. The resident launcher has the same gap whether it opens a window or respawns a pane. Resolver v1's selection replaces argv, not the environment; Claude's `--settings` is reserved for Taskfleet's hooks. This matters to a real consumer: Open Habitat's Claude resolver reads `ANTHROPIC_BASE_URL` and uses `CLAUDE_CONFIG_DIR` to locate user settings. It cannot check a stale gateway or config directory it never sees. Taskfleet 0.28.0's structured refusal change (`da94e7f6`) records refusals but does not bind successful launches; the retryability and resident rollback fixes (`26fded15`, `42fbbc7b`) likewise do not change this boundary. The launch source at triage is unchanged from 0.28.0.

**Repro status: reproduced on installed Taskfleet 0.28.0.** Used real tmux 3.4 and workmux in a disposable Linux repo, home and socket, pre-seeding the socket as an already-running server; only the supervisor's systemd manager and the Claude executable were fixtures. The resolver ran in each worker checkout and allowed `https://approved.example.invalid` with `CLAUDE_CONFIG_DIR` unset. The stub worker received the pinned `--model` but saw `https://old.example.invalid` (which the fixture policy would reject) and a stale config directory. Observed this on top-level create, explicit child create, automatic retry and a resumed resident round. With the server seeded with the same environment as the caller, both sides agreed; an explicit resolver refusal also prevented worker execution. The mismatch is therefore in process placement and environment inheritance, not the resolver's fail-closed handling or an artifact of a fake tmux.

**Minimum remedy.** Define the supported route inputs, starting with Claude's `ANTHROPIC_BASE_URL` and `CLAUDE_CONFIG_DIR`. For a resolver-checked launch, capture their values or absence once and apply the same snapshot to the resolver and the actual worker exec through a private, attempt-scoped handoff. Unset means unset in the worker, not “inherit from tmux.” If the snapshot cannot be applied, do not start the harness. Keep resolver v1 compatible if no wire change is needed; version any change that exposes new inputs. Don't mutate the shared tmux environment or serialize arbitrary environment, endpoints or credentials into public run state, argv, reports or logs. Add regression coverage with real tmux for set and unset on create, children, retry and resident resume, including both pane reuse and new-window placement, while preserving refusal-before-exec and refusal-before-resident-rebase behavior.

## Resolution

### 2026-12-14T09:44:39Z · @issuectl

Release-mode nextest passed the resolver tests and the resident refusal-before-rebase regression. A disposable Linux smoke with real tmux and workmux, stub Claude and stub user manager verified create, explicit child, automatic retry, resident pane reuse and resident new-window placement against a stale server. Set and unset values matched the resolver, the server environment did not change, and no route value appeared in published run files. No provider traffic.
