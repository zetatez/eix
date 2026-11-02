---
description: Draft a pull-request description from the branch diff
---

Write a pull-request description for the current branch.

Gather the change with `git log --oneline <base>..HEAD` and `git diff <base>...HEAD`, where base is
the repository's default branch (`git symbolic-ref refs/remotes/origin/HEAD` or `main`/`master`).
Read the tests that changed to understand the intended behaviour.

Produce Markdown with these sections and nothing else:

```
## What
One paragraph: the problem and the change, in reviewer terms.

## Why
The failure, requirement, or measurement that motivated it.

## How
The approach, key decisions, and alternatives rejected. Note migrations, breaking changes, and
rollback steps.

## Verification
Exact commands run and their result. List what was not tested.
```

Do not invent benchmarks, issue numbers, or reviewer names. Keep it under 400 words. Arguments, if
any: $ARGUMENTS
