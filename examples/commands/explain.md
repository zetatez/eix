---
description: Explain how a subsystem works, with file references
---

Explain how this works: $ARGUMENTS

Trace the real code path instead of describing what the names suggest. Start from the entry point,
follow calls and data through each layer, and note where state is stored and who mutates it. Read
the tests to confirm the intended behaviour.

Answer in this shape: a two-sentence summary, then the path as an ordered list of
`path:line` steps, then the invariants and failure modes a maintainer must respect, then the parts
you could not verify. Keep code and identifiers verbatim.
