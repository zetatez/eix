---
description: Delete code after proving nothing reaches it
---

Remove dead code: $ARGUMENTS

Record the baseline first: the test, lint, and build results before the first deletion, so a failure
afterwards points at the deletion rather than at the repository.

Then prove it dead. A symbol no `rg` call finds still lives in strings, macros, reflection,
dependency injection, route tables, serialisers, plugin registries, config keys, entry points, and
published API. Look there before believing the search.

Delete in small steps and run the checks after each, so one broken reference names one deletion.
Dynamic use you cannot rule out: stop and name what blocks it.

Never delete public API, a feature flag that still gates a rollout, or a compatibility shim with
live callers. Report the baseline, each removal with the evidence behind it, and what you left in
place and why.
