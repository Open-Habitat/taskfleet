---
created: 2026-12-21
updated: 2026-12-21
type: feature
status: testing
priority: normal
preparation: ready
lane: conversation-consumers
---

# Profile capabilities attest the probed harness and native store

## Description

`run capabilities --profile` reports `native_sign_in` per profile but identifies only the profile name and model. A consumer showing "signed in / sign-in required" in its settings cannot prove which harness and which native credential store the probe looked at, so it cannot link to the matching sign-in flow safely.

Expected: the capability result names the harness (pi, codex, claude, acp), the native store or agent directory the probe read (path relative to the logical home or an opaque stable identifier plus the owning Unix user), and the probe's own qualification state; unknown or unqualified probes say so instead of reporting absent. Add a Claude sign-in probe if the Claude Agent SDK route can provide one without reading credentials. Consumer evidence: Open Habitat `issues/harness-owner-actions/result.md`.
