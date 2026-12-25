# Result: one last notice near the end of any known window

Every worker whose window is known now gets one last notice at 85% of that
window, besides the configured token thresholds below it. `context_size_notice`
carries `kind` (`size` for a configured token threshold, `window-end` for the
last notice), so a parent can tell the two apart without arithmetic. When
several notices are pending, one wait reports the highest and marks every lower
pending threshold as given in the same durable claim. The exit code (`5`),
`data.outcome: "context-size"`, and the `node.context_notice` claim per
threshold are unchanged.

This supersedes the `context-size-notices` result decisions "One wait delivers
one threshold" and "A small window gets configured thresholds below 85% plus
the 85% notice": the last notice now applies to every known window, not only a
small one, and one wait reports the highest pending notice.

## Proof

- Unit tests in `src/run/context.rs` cover the effective notice list for a
  one-million-token window (`300,000`, `500,000`, `700,000` sizes plus
  `850,000` window-end), a 500,000 window (`300,000` size plus `425,000`
  window-end), a 200,000 window (only `170,000` window-end), a configured
  threshold at or above 85% being replaced by the window-end notice, and an
  unknown window keeping only the configured size thresholds.
- `tests/context_size.rs` covers a large known window at 9000/10000 tokens
  returning the `8500` `window-end` notice while lower pending thresholds count
  as given (the next wait times out), two pending size thresholds returning
  only the highest `2000` notice with `kind: "size"` and a silent next wait, the
  small-window notice kinds, and the scripted Pi and Claude workers crossing
  both configured thresholds through a real supervisor with deterministic
  gates.
- Focused commands passed: `cargo test -p taskfleet --lib run::context` (8
  tests) and `cargo test -p taskfleet --test context_size` (6 tests). The
  repository local release gate (`scripts/validate-local-release.sh`) is run on
  the final commit before merge.

## Limits

- A worker with an unknown window still receives only the configured token
  thresholds; the 85% notice exists only when the window is known.
- The claim event payload is unchanged (one `node.context_notice` per
  threshold), so the existing crash window still applies: a crash after claims
  are appended and before the envelope is printed can lose that wait's notice
  in exchange for never reporting a threshold twice.
- A configured threshold exactly at 85% is reported once as `window-end`, not
  twice.

## Decisions for later review

- **Field name and values.** The notice gains `kind` with
  `"size" | "window-end"`, matching the issue's "a size or the end of the
  window" rather than adding separate booleans or fields.
- **Lower pending notices are claimed as separate unchanged events.** The
  wait claims each pending threshold with the existing idempotency key and
  `node.context_notice` payload under the same exclusive lock, then reports
  only the highest. This keeps the reducer and older-writer safety unchanged.
- **Configured thresholds at or above 85% are dropped when the window is
  known.** The window-end notice replaces them, as it did for a small window
  before; otherwise the last notice and a later size threshold would both fire
  near the end of the same window.
