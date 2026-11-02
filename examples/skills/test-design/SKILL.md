---
name: test-design
description: Decide which tests to write, at which layer, and how to keep them deterministic.
---

# Test design

Use when adding tests to a module, raising coverage on a risky path, or deciding whether a change
needs a test at all.

## Pick the layer

A test belongs at the lowest layer that can still fail for the reason you care about. Pure logic
takes unit tests; a query, a migration, or a serialiser takes one against a real dependency;
the behaviour a user or another service depends on takes one end-to-end test. Pushing everything to
the top gives a slow suite that names no cause, and pushing everything down gives fast tests that
pass while the wiring is broken.

Match the framework, file layout, and naming the repository already uses before proposing a new one.

## Choose the cases

For each behaviour: the happy path, the boundaries (empty, one item, many items, the maximum), the
failure paths, and the ordering or concurrency assumption that would surprise a reader. Assert what
a caller observes. A test that reaches into a private helper breaks the first time the helper is
refactored, and it was testing the implementation rather than the contract.

One behaviour per test. Several assertions proving that one behaviour are fine; two behaviours in
one test mean a failure report has to be debugged before it can be read.

Name the test after the behaviour, so a failing name in CI reads as a sentence about what broke.

## Determinism

The clock, randomness, the network, and the filesystem are faked at the edge, never slept through.
Shared mutable state between tests turns the suite into an order-dependent one, so build fixtures
per test. An async wait is an awaited condition, not a sleep with a guessed duration.

Prefer a fake with the real interface over a mock asserting call order when the contract is more
than one call: the fake survives a refactor, the mock does not.

## Flaky tests

Quantify the failure rate, then find the shared state, the real clock, the unordered map, the port,
or the leaked connection behind it. A retry attribute hides the flake and keeps the bug.
Quarantining a test is acceptable only with a tracking issue and a deadline.

## Do not

Add tests that assert on a mock's calls and nothing else, snapshot unstable output, or reshape
production code to fit a test. Coverage is not the goal: a well-tested risky path beats a fully
covered trivial one.
