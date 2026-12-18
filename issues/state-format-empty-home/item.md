---
created: 2026-12-18
updated: 2026-12-18
type: feature
reporter: conductor
status: testing
preparation: ready
priority: normal
---

# Start an empty home directly in the isolated layout

## Description


ADR 0006 follow-up found while integrating the 0.29.1 transition into a bundling installer: a home with no legacy run records (first install, a newly bound person, bindings after a later release) cannot be activated today without an authenticated 0.28.x continuation executable. The installer should not have to ship a second, legacy binary for that.

An empty home needs a Taskfleet-owned, Linux-qualified initialization mode that takes the admission lock, proves the canonical logical home has neither legacy run records nor unresolved creation/writer evidence, and atomically selects isolated schema 4 **without a legacy executable or continuation record naming one**. The resulting policy must make new creates use only the isolated store, fail closed on partial publication, support idempotent recovery and report the active policy for Habitat's launcher. If a personal legacy binary later creates in `runs/`, it stays separate: report that legacy work/writer as unqualified, never silently send a native mutation there; explicitly enroll an authenticated continuation writer before managing that work. A nonempty or ambiguous legacy home still needs the ordinary staged gate. This is the small upstream capability needed to make fresh and later bindings serviceable without shipping a second binary.

Keep it small (ADR 0006 owner decision). Lands on maintenance/0.29-state-stores so 0.29.1 carries it, and is ported with the rest to the 0.30 line.
