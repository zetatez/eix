---
name: sql-performance
description: Speed up a slow query by reading its plan, then indexing or rewriting it.
---

# SQL performance

Use when a query is slow, a page times out, or a table's growth has started to show in latency.

## Read the plan first

`EXPLAIN ANALYZE` (Postgres, with `BUFFERS`), `EXPLAIN ANALYZE` or `FORMAT=JSON` (MySQL 8), the
actual execution plan (SQL Server, `SET STATISTICS IO, TIME ON`). Timing says something is wrong;
the plan says what.

Read it for real cost: a sequential scan over a large table, a join order that materialises an
intermediate result, an estimated row count off by orders of magnitude, a sort or hash spilling to
disk, a filter applied after the rows were fetched. The largest `rows × loops` node is the first
candidate, not the node that looks expensive.

## Then change one thing

Index and rewrite are separate attempts, measured separately. Cheapest first: an index matching the
predicate and the ordering, a rewrite that stops a function wrapping an indexed column, a filter
that runs earlier, a covering index, keyset pagination instead of a deep `OFFSET`.

Index rules that hold across engines: equality columns before the range column in a composite index,
the leftmost prefix decides what a composite index can serve, a low-cardinality column alone is
rarely worth an index, and a partial or filtered index serves a hot subset without indexing the cold
rest.

Every index costs writes and disk. Name the query that pays for it, and do not ship one you have not
seen used in a plan.

## Smells the single query does not show

An N+1 pattern is one query per row and shows up in the request's query count, not in any single
plan. A connection storm comes from short-lived connections without a pooler. Stale statistics make
the planner choose the wrong plan after a bulk load. A table with heavy updates needs vacuuming.
Average latency hides a p99 that users feel.

## Verify

Re-run the same plan on data of a realistic size, not on three fixture rows, and report the change
in rows examined and time. The result set must be identical: a query that got faster by returning
less is a bug. When the cost is outside the database, hand off to `performance-profiling`.
