---
description: Add unit tests for existing code without reshaping it
---

Write tests for: $ARGUMENTS

Match the project before inventing: a neighbouring test file, then the test script, then the
configuration. With no test setup at all, ask before adding a framework.

Every case earns its place: happy path, boundary (empty, one, many, maximum), and failure. Test what
a caller observes; a test that reaches into a private helper is rewritten on the next refactor.
Name each case after the behaviour it pins down.

Determinism is part of the test: fake the clock, the network, and the database at the edge rather
than sleeping through them. A fixture mutated in place becomes a test-order dependency, so build the
state per test.

Do not reshape the source to make it testable. When a seam is genuinely missing, name it and say
what adding it would cost. Report the files, the cases grouped by behaviour, the command that runs
them, and the counts you actually saw.
