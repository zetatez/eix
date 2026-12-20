---
name: docs-sync
description: Synchronize documentation and examples with verified code, commands, configuration and API changes.
---

# Documentation synchronization

Use when implementation changes may leave README, guides, examples or migration notes stale.
Update the affected documentation, not every document or the implementation to match old prose.

## Establish the source of truth

1. Identify the requested change or paths. Read applicable instructions and the relevant code,
   CLI help definitions, configuration schema, build scripts and tests. Do not infer features
   from comments or marketing claims alone.
2. Search the old names, defaults, commands and links in the relevant docs/examples. Follow
   references to affected pages; exclude vendored/generated material unless its source is in scope.
3. Make a small mismatch list: what changed, the implementation evidence and which pages/examples
   need updates. Distinguish a new default from an optional value and a breaking change from an
   additive one. Ask if the intended contract disagrees with the implementation.

## Update locally

- Preserve the repository's language, structure and terminology. Replace stale instructions and
  remove contradictory duplicates; do not add a tutorial when a corrected sentence suffices.
- Keep commands copyable: working directory, required version, prerequisites, environment variable
  names and placeholders must be explicit. Never include real credentials or local private paths.
- Match exact config keys, types, defaults, precedence and API/error shapes. For breaking changes,
  document the old-to-new migration and ordering requirements, not just the new syntax.
- Update affected example files and cross-links with the prose. Use the documented generator for
  generated documentation; if unavailable, report the gap instead of editing generated output.
- Do not promise unsupported platforms, permissions or behaviour. Do not change unrelated code,
  release versions, publish docs or add speculative roadmap claims.

## Verify

Run existing documentation lint/link checks and real example/config loaders where available.
Validate syntax at the appropriate layer, then test safe documented commands when permitted.
Inspect scripts before execution; installs, services, migrations and publishing are not authorized
by a docs request. Label unexecuted instructions as source-checked, not runtime-verified.

Report changed pages/examples, implementation evidence, checks run and remaining stale or blocked
items. A successful Markdown lint does not prove the documented command or configuration works.
