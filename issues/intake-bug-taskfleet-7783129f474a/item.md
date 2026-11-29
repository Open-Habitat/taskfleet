---
created: 2026-11-29
updated: 2026-11-29
type: bug
reporter: jari
status: untriaged
priority: normal
provenance: agent:homebase-wrapup
source_ref: agent:homebase-wrapup/reporter:jari/id:wrapup-20261129-stale-ask
---

# run wait shows an already-answered ask as open right after run answer

## Description

run wait shows an already-answered ask as open right after run answer

Observed with Taskfleet 0.21.1/0.22.0 on a Linux host: a worker asked a blocking question (`node ask`, ask_id 4). The parent answered it with `taskfleet run answer <run> --ask 4 --text ...` (accepted, no error) and immediately started `taskfleet run wait <run> --check-in 30m --output json`. The wait returned at once (outcome condition-met) with `asked: true` and the same `open_ask` (`state: "open"`, same question). `run show` at that moment had no open ask, and a repeat `run answer --ask 4` returned `ask_closed` (answered, took_default false). Waiting ~20 s before `run wait` avoided it.

Expected: `run wait` started after a successful `run answer` does not settle on the answered ask; the envelope reflects the closed ask (or the wait keeps waiting for the next condition).

Reported by jari via agent:homebase-wrapup.
