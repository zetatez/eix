---
description: Review the current change for bugs and missing tests
---

Review the change in this workspace. Start with `git status` and `git diff` (use `git diff --cached`
for staged work, or a range if I named one).

Read enough surrounding code to judge each hunk, then report findings first, ordered by severity,
each with `path:line` and the conditions that trigger it. Cover correctness, error handling,
security, performance, and missing tests on new branches. Do not report style nits or pre-existing
problems the change does not worsen, and do not edit files.

Finish with `No findings` plus residual risks when nothing survives verification, and name any
check you did not run.
