# Result: wait past context-size notices

`taskfleet run wait --ignore-context-notices` keeps waiting when a live worker
reaches an unreported context-size notice. Each notice is still delivered
exactly once: durably claimed through `node.context_notice`, written to stderr
as one JSONL event (`{"event":"context-size-notice","run_id":...,"context_size_notice":{...}}`)
as it arrives, and collected in `data.runs[].context_size_notices` in the final
envelope in arrival order. The singular `context_size_notice` and exit `5` still
describe the default wait, which ends at the first notice as before.

The flag works with `--any` on several runs (a notice never counts as the
settled run, and every pending notice is still delivered before a settlement
returns the wait), with `--terminal` (which without the flag continues to leave
notices pending), and with `--timeout` and `--check-in` (the deadline still
decides the outcome and the envelope keeps notices already told). A notice and
a settlement arriving in the same poll are both recorded. Help,
`docs/CONTEXT-SIZE-NOTICES.md`, and the bundled waiting guidance in
`taskfleet-run-overview`, `stint-start`, `taskfleet-overview`,
`taskfleet-spawn-spinoff`, `worktree-spinoff`, `worktree-bug-analysis`,
`worktree-research`, `worktree-technical-decision` and `fan-out` say when to
use the default and when to use the flag.

## Proof

- New integration tests in `crates/taskfleet/tests/context_size.rs` cover a
  notice beside a settled `--any` sibling in the same poll, timeout/check-in
  and restart (no repeated notice, a later threshold still delivered once),
  two notices streamed and retained in one wait, and `--terminal` keeping the
  wait open while delivering the notice.
- The existing `context_size`, `run_wait`, `help_json`, `skill`, and
  `skill_examples` suites pass; help and skill example snapshots were
  regenerated and reviewed.

## Changelog

- `taskfleet run wait --ignore-context-notices` waits past context-size notices while still printing each notice to stderr and returning it in `data.runs[].context_size_notices`.
