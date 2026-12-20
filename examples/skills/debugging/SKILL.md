---
name: debugging
description: Find the cause of a bug by reproducing it, isolating it, and proving the fix.
---

# Debugging

Use when behaviour is wrong, when something crashes, or when a failure appears only sometimes.

## Frame the bug before touching code

Write the acceptance line first: "fixed when this command prints X" or "fixed when this test
passes". A bug with no observable failure has no fix, only a theory.

## Reproduce

One command, one test, or one script that fails on demand. Copy the exact invocation from the report
instead of reconstructing it; a missing flag or a different input is the most common reason a
reproduction works for the reporter and not for you.

An intermittent failure gets quantified before it is chased: run it fifty times and count the
failures. The rate tells you whether a candidate fix mattered, and it is the only baseline that
proves the flake is gone.

## Isolate

Shrink the failing case in both directions. Disable halves of the input until the smallest failing
input remains, then disable halves of the code path until the smallest failing path remains. When
"it started at some point" is the only clue, `git bisect run <script>` finds the commit for you,
provided the script exits non-zero on failure.

Read the stack trace from its deepest frame inside this repository, not from the top. The top frame
is whoever finally noticed the problem; the deepest one is usually where the invariant broke.

## Instrument

One log at the boundary where the wrong value enters or leaves, and an assertion on the invariant
that should hold. Ten logs through a loop produce a wall of output and no signal. Remove the
instrumentation before finishing, or promote the assertion into the test.

## Fix and prove it

One change at a time, the smallest that restores the invariant. The regression test comes first,
failing for the reason you named, then the fix. A fix you never watched fail is a guess, even when
the suite goes green afterwards.

Never paper over the failure: no empty `catch`, no `except: pass`, no `@ts-ignore`, no widened type,
no retry, no skipped test. If the cause is in a dependency, check your call site first, and report
the other call sites that share the cause.

Production is broken right now: stabilise first, and follow `incident-response` instead.

## Report

The reproduction, the cause as one sentence naming the mechanism rather than the symptom, the fix
with `path:line`, the test that now guards it, and the other places that share the bug. Name what
you did not rule out.
