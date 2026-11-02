---
description: Implement a feature end to end, in the shape the codebase already uses
---

Implement: $ARGUMENTS

Restate the request as behaviour first: inputs, outputs, errors, and what must not change. Stop and
ask when the restatement disagrees with the request, or when the request names no observable
outcome.

Copy the nearest existing feature of the same shape: module layout, names, wiring, and test style.
With nothing similar to copy from, ask for the shape before inventing one. A handler nothing routes
to, a config key nothing reads, or a migration with no model behind it is not a feature.

Build in the order a reviewer reads: data, logic, boundary (HTTP, CLI, UI), then tests. Errors are
part of the feature: invalid input gets a typed failure at the boundary, not a crash and not a
silent default.

Run the tests covering the new path and the suite around it. Report the files, how the pieces
connect, the commands you ran with their result, and what you deliberately left out.
