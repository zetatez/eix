---
name: git-conflict
description: Resolve merge or rebase conflicts by preserving both sides' intent and verifying the combined result.
---

# Git conflict resolution

Use when a merge, rebase or cherry-pick has conflicts. Resolve the requested paths, not the entire
working tree. Do not start another Git operation, abort, continue, commit or push unless requested.

## Understand before editing

1. Inspect `git status`, `git diff --name-only --diff-filter=U` and `git ls-files -u` to identify
   the operation, unresolved paths and unrelated staged/unstaged work. Preserve all unrelated work.
2. Read applicable instructions, the conflict hunks, common ancestor and both revisions. Index
   stages 1/2/3 represent base/ours/theirs when present; add/delete conflicts may lack a stage.
   During rebase, ours is the rebased destination and theirs is the replayed commit, not necessarily
   what the user means by “my changes.” Confirm intent instead of selecting a side by label.
3. Inspect the changes' callers and tests just far enough to understand competing behaviour. Ask
   when the intended result is incompatible or a binary/delete/rename conflict needs a user choice.

## Resolve minimally

- Combine intended behaviour, not merely adjacent text. Keep API, configuration, imports and tests
  consistent with the chosen semantics; do not blindly take all ours/theirs or union every hunk.
- Resolve dependency manifests first, then regenerate affected lockfiles with the repository's
  package manager and supported version. Review unexpected dependency churn; do not hand-merge
  checksums or update unrelated packages. Ask before required installs or network access.
- Follow the repository's generator for generated files; do not invent generated output or delete
  user files to remove a conflict. Report a blocked generator rather than claiming resolution.
- Never use destructive reset/checkout, stash user work, or rewrite history to get a clean status.
  If files change unexpectedly during resolution, stop and ask.

## Verify and hand off

Check edited paths for conflict markers and whitespace errors, then run focused tests for the
combined behaviour and relevant broader checks. Unrelated pre-existing failures remain separate.
If explicitly asked to stage resolutions, add only named paths and confirm no unmerged entries
remain there. Staging alone does not prove semantic correctness; unmerged index entries mean the
Git operation is still unresolved even if markers are gone.

Report resolved paths, the intent preserved from each side, tests and remaining ambiguities. State
whether edits are unstaged, staged or still conflicted, and leave continuation to the user unless
authorized. Do not claim the merge/rebase finished just because the edited files pass tests.
