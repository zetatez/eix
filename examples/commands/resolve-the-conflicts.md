---
description: Resolve merge or rebase conflicts by intent, not by side
---

Resolve the conflicts: $ARGUMENTS

Establish what is being merged and why: both sides' commits with `git log --merge`, what each
subject was trying to do, and which change landed first. A conflict is two intentions colliding, and
neither wins until both are understood.

For each hunk, reconstruct both intentions, then write the version that keeps both, or state which
one loses and why. Match the surrounding style rather than the leftovers between the markers.

Never take a whole side with `--ours` or `--theirs` unless the request says that side is correct,
and never delete code to make the markers disappear. Lock files and generated files are regenerated
from their source, never merged by hand.

Then compile and run the tests that cover both sides, not just the files that conflicted. Report
each hunk, both intentions, what you kept, and the test run afterwards.
