---
created: 2026-12-24
updated: 2026-12-24
type: feature
status: untriaged
priority: normal
provenance: chat
source_ref: taskfleet:01mak4zdpfgc1n8ydwx038gn68/resident-one-round-model
originating_run: 01mak4zdpfgc1n8ydwx038gn68
originating_run_kind: spinoff
---

# Choose a Pi resident model for one round

## Description

A resident Pi helper may have reported its round, yet its recorded model is refused for background use. Allow the caller to choose an exact provider/model for the next round, checked before launch, without changing the resident’s usual selection or losing the native session. Keep refusals retryable and fence duplicate delivery on a caller key.

## Decisions

A one-round selection may replace model flags even in a pinned Pi profile: the pin remains the usual choice, not a policy rule; the resolver still decides eligibility. Keep the executable, profile, and native session. Refuse Claude until changing model on resume in that harness is qualified.
