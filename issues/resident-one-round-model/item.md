---
created: 2026-12-24
updated: 2026-12-24
type: feature
status: done
priority: normal
provenance: chat
source_ref: taskfleet:01mak4zdpfgc1n8ydwx038gn68/resident-one-round-model
originating_run: 01mak4zdpfgc1n8ydwx038gn68
originating_run_kind: spinoff
closed: 2026-12-24
commits:
- hash: e699c275
  summary: one-round-model-override
- hash: 70329d15
  summary: restoration-hardening
---

# Choose a Pi resident model for one round

## Description

A resident Pi helper may have reported its round, yet its recorded model is refused for background use. Allow the caller to choose an exact provider/model for the next round, checked before launch, without changing the resident’s usual selection or losing the native session. Keep refusals retryable and fence duplicate delivery on a caller key.

## Decisions

A one-round selection may replace model flags even in a pinned Pi profile: the pin remains the usual choice, not a policy rule; the resolver still decides eligibility. Keep the executable, profile, and native session. Refuse Claude until changing model on resume in that harness is qualified.

After accepting an override, use the usual recorded selection for unflagged rounds because a Pi round that exits without a reply does not clear the temporary model in the transcript. A launch with no durable outcome blocks another dispatch to that session; a missing receipt does not prove Pi never started.

## Acceptance Criteria

- [x] An exact terminal Pi model choice is policy-checked and opens the same native session without changing its recorded default selection.
- [x] Policy refusals preserve the report and work; ordinary runs, active rounds, and Claude do not accept the override.
- [x] Replay of an accepted key cannot launch again after success or a crash; unflagged rounds do not inherit the temporary model.

## Resolution

### 2026-12-24T04:55:36Z · @issuectl

Implemented for terminal Pi residents with exact resolver approval, preserved session and baseline selection, and durable duplicate protection. Exercised resolver refusal, unpinned approval rejection, same-session launch, ordinary-run and Claude refusals, a usual round with no reply, and replay after successful and interrupted dispatch. Independent review findings on restoration and replay were addressed.
