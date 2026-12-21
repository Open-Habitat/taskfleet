---
created: 2026-12-21
updated: 2026-12-21
type: feature
status: testing
priority: normal
preparation: ready
lane: conversation-consumers
---

# Manual Pi conversations can load a consumer's reviewed approval and process extensions

## Description

Open Habitat runs its own Pi conversations with its reviewed `.mjs` extensions: one enforces tool-call approvals (for example, asking before a Microsoft send), another owns process handling. A manual Pi conversation started through `run conversation` launches standalone Pi with discovered extensions and MCP disabled and only one digest-pinned extension, so a consumer that moves its conversations onto Taskfleet would lose its approval boundary.

Expected: a pinned manual Pi profile can name the consumer's extension files by absolute path and digest (and their launch identity/environment as needed), Taskfleet verifies them before launch and refuses on mismatch, the extensions' dialogs reach the parent as typed dialogs, and the run record shows which extensions were loaded. Discovery stays off; nothing unpinned loads. Qualify with a fixture extension that asks for a permission and with the real smoke. Consumer evidence: Open Habitat `issues/harness-owner-actions/result.md` (21.12.2026).
