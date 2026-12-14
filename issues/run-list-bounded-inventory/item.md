---
created: 2026-12-09
updated: 2026-12-14
type: improvement
status: open
priority: normal
provenance: other
source_ref: taskfleet:01m9e8hpr1a4qx6nbwbaggtf8t/follow-up:bounded-run-inventory
originating_run: 01m9e8hpr1a4qx6nbwbaggtf8t
originating_run_kind: spinoff
lane: snapshot-performance
---

# Provide bounded machine queries for large run inventories

## Description

## Description

A long-used account produced about 4.7 MB of pretty JSON for roughly 2,200 runs. Consumers with a 4 MiB subprocess reply budget could no longer read the inventory, including for current worker indicators and checks for surviving worktrees. `--output jsonl` still puts the entire `data.runs` array in one line. The existing status, kind, creator and repository filters narrow the reply, but a selected history can still grow, and filtering in `crates/taskfleet/src/run/list.rs` happens after much of the per-run scan and projection work.

## Proposed direction

Offer an opt-in bounded machine query with useful indexed/early selectors (live statuses, repository/creator, changed since) and stable cursor pagination or truly per-row output with an explicit completion/error signal. Keep the existing envelope compatible. Define deterministic ordering and concurrent-change semantics so a client can distinguish an exhausted inventory from a partial or unreadable one. A client looking for surviving worktrees needs ended runs too; a live-only filter or silent retention cutoff does not answer that query.

## Reproduce / acceptance

Populate a disposable home with several thousand synthetic run records. Compare bytes, time and records opened by the default command and a small selective query. Demonstrate bounded replies, complete enumeration under the declared consistency rules, and explicit failure on an unreadable or incomplete inventory. A page limit alone that repeats the full expensive scan on each page does not solve the latency problem.

## Decisions

### 2026-12-14T09:13:20Z · @maintainer

Investigation and measurements only. No production changes.
