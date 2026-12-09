---
created: 2026-12-09
updated: 2026-12-09
type: feature
reporter: conductor
status: done
priority: normal
provenance: chat
source_ref: chat:conductor-0912/answer-choice-needs-value
lane: unlaned
preparation: ready
closed: 2026-12-09
---

# run answer --choice drops the value an option asks for

## Description

A worker offered the option 'Recognize another alias (name it)'. Answering with `taskfleet run answer <run> --ask <id> --choice '<that option>'` recorded the option without any text, and the worker had to ask again; a second `run answer --text` was refused as ask_closed. Expected: `--choice` and `--text` can be combined (the text carries the value), or a choice whose option asks for a value is refused without `--text`.

## Resolution

### 2026-12-09T20:56:55Z · @issuectl

A parent can send --choice and --text in one command. The worker receives a single text answer containing the option and its value, compatible with the existing state schema. The CLI help and bundled skills document the format, and integration tests cover validation, delivery, and replay.
