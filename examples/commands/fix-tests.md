---
description: Reproduce a failing test, fix the cause, and prove it with the suite
---

Fix the failing test: $ARGUMENTS

Run it first and read the failure exactly, including the assertion and the value it saw. Then find
the cause: read the code under test and the test setup, and check whether the test or the production
code is wrong. Prefer fixing the production code; change a test only when the test encodes the wrong
behaviour, and never weaken an assertion just to make it pass.

Make the smallest change that addresses the cause. Then run the failing test, the module's suite,
and the broader suite if the change touches shared code. Report the commands, the before/after
result, and the root cause in one paragraph.
