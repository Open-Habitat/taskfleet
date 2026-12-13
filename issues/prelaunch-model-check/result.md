## Result

`TASKFLEET_MODEL_RESOLVER` checks the selected model before Taskfleet starts
an agent in its actual worktree. Create and child launches check the profile
candidate; retries and resident rounds check the last recorded candidate. A
resident resume also gives the resolver the exact native session it will
reopen. The [resolver contract](../../docs/MODEL-RESOLVER.md) covers the JSON
exchange, `run show` and `run list` fields, and error semantics.

A refusal records no live child or resident attempt. The resident's previous
report can still be landed. When refusal follows a dormant checkout's temporary
recreation, Taskfleet removes only a clean checkout still on the recorded
branch. A failed cleanup preserves the checkout. The tests cover model and
argument handoff, child inheritance, auto-retry, refusal and same-key
recovery after resolver failures, resumed sessions, dormant checkout
preservation, and operation without a resolver. Envelope and projection
snapshots cover the optional read fields and state schema 2.

Independent review confirmed two issues and the implementation addresses both:
operational failures must not bind the create key, and a refused dormant round
must not leave a clean temporary worktree registered. The verifier refuted the
remaining candidate: Taskfleet-owned session and hook flags are rejected in the
reply before a resident can rebase. No follow-up issue was needed.

## Decisions for later review

- Use a single absolute executable path, not shell text or repository config.
  Record it with the run and carry it to explicit children, retries and later
  rounds. This requires state schema 2; schema 1 remains readable.
- The resolver owns model choice, not harness, executable or session identity.
  It returns the whole candidate argument vector and a display identifier so
  downstream callers do not have to infer the model from arguments.
- Give the resolver the actual worktree rather than the source checkout. On
  a resident restart, check before Git rebase so refusal cannot introduce a
  conflict into the preceding round. On a fresh checkout, park the launcher
  until the check succeeds.
- Retain failed creates in run history with no node or supervisor. An explicit
  policy refusal replays with its idempotency key; an execution or protocol
  failure leaves the key free for a safe retry. Model checks are bounded to 10
  seconds and 64 KiB of reply.
- The contract covers launches Taskfleet owns, not caller-owned harness
  starts, no-op dry runs, or in-place messages.
