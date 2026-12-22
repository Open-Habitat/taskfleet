---
created: 2026-12-22
updated: 2026-12-22
type: feature
status: testing
priority: normal
reporter: conductor
preparation: ready
---

# Versioned manual-Pi browser-consumer contract (readiness, binding, reconciliation)

## Description

Consumer need: Open Habitat's owner-only harness-conversation trial (maintainer decision 21.12.2026) is built and staged behind a closed readiness gate on Taskfleet 0.33.0. Walking the whole trial produced one complete list of what the manual Pi route still lacks for a browser consumer. Deliver it as one versioned contract with fixtures for positive, negative and interrupted paths, so the consumer can open the gate without another one-gap-per-release cycle.

Ask for one versioned manual-Pi browser-consumer contract, with fixtures for positive, negative and interrupted paths:

1. **Capability and atomic readiness.** Advertise support before create. Expose positive `ready_for_input` for the exact Pi epoch and revision, with the current live native owner/child identity, dispatch authorization, checked binding, policy and no unsettled delivery. `idle` and supervisor PID are insufficient; in 0.33.0 the positive field is ACP-only. Revalidate under the native dispatch fence, including owner death between observation and send. Carry coherent readiness or a matching revision in the private history window so a consumer need not infer it from two potentially different observations.
2. **Expected checkout and binding.** Accept an independently expected canonical checkout identity (path, device, inode and birth time, or an equivalent descriptor-backed proof) at create. Compare it to the native captured launch directory before reservation and return the accepted binding via a private read. Passing `cwd` by descriptor narrows the risk but does not let Habitat verify Taskfleet's later pathname capture against the authorized checkout. Expose the same binding during resume and private history, not an ordinary run's nullable worktree path.
3. **Create and startup reconciliation.** Give same-key callers typed reserved/published/starting/ready/refused outcomes and a supported operator resolution for an abandoned unpublished reservation. Preserve the binding; no alternate key, profile, executable or transcript fallback. Report asynchronous owner-start refusal (including pin, policy, sign-in or containment refusal) without a private-looking message string. A publication acknowledgement or replay need not mean its supervisor ever started.
4. **Read-only operation lookup and settlement.** Look up the original send/reply by exact run, caller key and original target when the response carrying the request UUID was lost, without re-running the write. Distinguish conclusively not admitted, pending, accepted, refused, uncertain and retired; expose native turn/decision settlement separately, including sent-without-ack. Keep exact Stop/End retries and expose durable settlement correlated with the original operation, even after parking or generation replacement. Today a missing request UUID holds the slot safely; a Stop that has already passed through a new generation may no longer be provable from the current `last_outcome`.
5. **Supervisor versus native owner.** Give separate, typed positive results for safe supervisor replacement around the same live invocation, contained parked resume and dead or uncertain invocation. Provide a scoped recovery verb or target fence and a way to resolve lost recovery replies by exact epoch/generation. Do not resume a turn by replaying its prompt; a parked resume should reopen only the same bound session. Preserve terminal owner history without teaching consumers to open JSONL.
6. **Private dialog and window invariants.** Keep typed boolean confirmations, exact dialog/attempt/turn/revision correlation, retirement on Stop/End/revocation/replacement and private history replacement. Cover old/null/unqualified capabilities, unsafe or lost source, terminal history, and malformed envelopes. Test without discovery, MCP or process integration. A stale or refused private window must not have a raw-history fallback.


## Acceptance Criteria

- [ ] Each of the six items above is implemented or explicitly refused with a typed reason, documented in docs/RUN-CONVERSATION.md with real JSON envelopes including nulls.
- [ ] Consumer fixtures cover positive, negative and interrupted paths for every item.
- [ ] The tagged standalone Pi / loopback smoke exercises positive readiness, owner death between observation and send, lost-response lookup, and supervisor replacement vs parked resume vs dead invocation.
- [ ] Result lists any remaining consumer gap, all at once.
