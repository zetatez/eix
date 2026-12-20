---
description: Refactor one target behind a test net, without changing behaviour
---

Refactor without changing observable behaviour: $ARGUMENTS

1. Find the tests that pin the current behaviour. If coverage is missing, add characterisation tests
   first and run them; commit them separately if the repository's workflow expects it.
2. Make one mechanical step at a time: extract, rename, move, inline. Re-run the focused tests after
   each step instead of batching a large rewrite.
3. Keep the public API and the serialized formats stable unless the task explicitly asks otherwise.
   Do not mix formatting churn, dependency bumps, or unrelated fixes into the change.
4. Finish by running the broader suite and reporting what changed structurally and what provably did
   not change behaviourally.
