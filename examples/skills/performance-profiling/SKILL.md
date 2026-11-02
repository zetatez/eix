---
name: performance-profiling
description: Measure before optimising, find the real bottleneck, and prove the gain.
---

# Performance profiling

Use when something is slow, allocates too much, or cannot hold its latency target.

## Measure first

- Reproduce the slowness with a command, benchmark, or trace that anyone can re-run. Record the
  input size, hardware, build profile, and the metric you are moving (p50/p99 latency, throughput,
  peak RSS, allocations per request).
- Never accept a microbenchmark as proof for a system-level claim, and never optimise a path that is
  not on the measured hot path. A profile that names no caller is not evidence.
- For Rust, use `perf record` / `cargo flamegraph` for CPU and `heaptrack` or a counting allocator
  for memory; for JS/TS, the inspector CPU profile and heap snapshots; for Python, `py-spy` and
  `cProfile`; for SQL, `EXPLAIN (ANALYZE, BUFFERS)`.

## Find the cause

Rank hypotheses by how much time or memory they can explain, then eliminate them with one
measurement each. Common real causes, in order of frequency: an N+1 query or a missing index; a
synchronous call on the request path; unbounded concurrency or queueing; re-parsing or re-encoding
the same data per request; a lock or contention point; allocation churn in a tight loop; a cold
cache treated as hot.

## Change one thing

Make the smallest change that addresses the measured cause, then re-run the same measurement. Report
the before and after numbers, the variance across runs, and the relative gain at the sizes that
matter. If the gain is inside the noise, discard the change.

## Guard the result

Add a benchmark or a test that fails when the regression returns, and note the threshold. State
explicitly what you did not measure, and do not trade correctness (overflow, precision, ordering) for
speed without saying so.
