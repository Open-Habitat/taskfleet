---
created: 2026-12-22
updated: 2026-12-22
type: bug
status: untriaged
priority: normal
provenance: other
provenance_detail: seen in a conductor session
source_ref: conductor-session:2026-12-22:headless-create-after-merge
---

# run create fails with 'tmux is not running' right after the last headless run is merged

## Description

## Problem

`taskfleet run create --kind spinoff --headless` failed at once, right after another headless run had been merged:

    workmux_add_failed: workmux add exited Some(1): Error: Failed to create worktree environment for branch 'wt/…'
    Caused by: tmux is not running. Please start a tmux session first.

The preceding command in the same shell script was `taskfleet run merge` of a resident headless run, whose supervisor was still alive when the merge returned. The same `run create` succeeded when repeated by hand. No run was published by the failed call. Taskfleet 0.32.0, workmux 0.1.290, tmux 3.4, Linux.

## Likely cause (not reproduced)

Merging closes the worker's window. If it was the last window on Taskfleet's headless tmux server, the server exits. A `run create` that starts during that moment can find the server running in its readiness check and gone when `workmux add` connects.

## Expected

Creating a run directly after merging the last headless one works. Either the headless server outlives its last window, or `run create` starts the server again when it has gone away before anything was created. If it cannot, the error says that nothing was left behind and that the same request can be repeated.
