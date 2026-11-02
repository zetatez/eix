---
description: Stage and commit the current change with a message
---

Commit the working tree change.

1. Run `git status`, then `git diff` and `git diff --cached` to see exactly what would be committed.
2. If unrelated files are modified, stage only the paths that belong to this change with
   `git add <paths>`; never `git add -A`, never `git commit -a`, never stage secrets or generated
   artifacts.
3. Write a message in the repository's existing style (`git log -5 --oneline`): a concise
   imperative subject under 72 characters, and a body explaining why the change is needed when the
   subject cannot carry it.
4. Commit, then show `git log -1 --stat`.

If the tests relevant to the change have not been run, run them before committing. Stop and report
instead of committing when the change looks incomplete, contains debugging leftovers, or mixes
unrelated work. Arguments, if any: $ARGUMENTS
