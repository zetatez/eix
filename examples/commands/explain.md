---
description: Explain a subsystem or an unfamiliar repository, with file references
---

Explain: $ARGUMENTS

Named a subsystem, file, or symbol: trace the real code path instead of describing what the names
suggest. Start from the entry point, follow calls and data through each layer, and note where state
is stored and who mutates it. Read the tests to confirm the intended behaviour.

Named nothing, or given a whole repository: start where execution starts instead, at the manifest,
the scripts, the entry point, the container definition, never at the top of the directory tree.
Read the shape rather than every file: which directories carry the work, where the module
boundaries sit, which pattern repeats everywhere. Name the convention a newcomer would break by
accident.

Either way: a two-sentence summary, then one flow end to end, a request, a job, or a command, as an
ordered list of `path:line` steps, then the invariants and failure modes a maintainer must respect,
then the facts a first change needs, how it is built, run, and tested, where state lives, which
environment variables and generated files matter. Call configuration and generated code out early;
they are what breaks that first change.

Read-only, with no fixes offered. Keep code and identifiers verbatim, label what you could not
verify, and let the length follow the subject: a small service gets one page.
