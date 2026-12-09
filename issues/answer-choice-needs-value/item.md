---
created: 2026-12-09
updated: 2026-12-09
type: feature
reporter: conductor
status: open
priority: normal
provenance: chat
source_ref: chat:conductor-0912/answer-choice-needs-value
lane: unlaned
preparation: ready
---

# run answer --choice drops the value an option asks for

## Description

A worker offered the option 'Recognize another alias (name it)'. Answering with `taskfleet run answer <run> --ask <id> --choice '<that option>'` recorded the option without any text, and the worker had to ask again; a second `run answer --text` was refused as ask_closed. Expected: `--choice` and `--text` can be combined (the text carries the value), or a choice whose option asks for a value is refused without `--text`.
