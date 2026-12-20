---
description: Fix lint, format, and type errors without silencing the rules
---

Fix: $ARGUMENTS

Run what the project runs: the script first (`package.json`, `Makefile`, `justfile`), then the tool
it calls (eslint, biome, `tsc`, ruff, mypy, clippy). Record the counts before touching anything, so
the final run can be compared against them.

Let the tool take the mechanical findings: formatting, import order, unused names. Hand-fix the
rest. Fix the type, not the checker: no `any`, `as unknown as`, non-null `!`, `@ts-ignore`,
`# type: ignore`, or `#[allow]` to reach green.

A rule that is genuinely wrong gets a configuration change, in the project's own config file, with
the reason stated in the change. Leave files the tool did not flag alone.

Done means zero errors and zero warnings from the command that started it. Report the baseline
counts, the findings split into mechanical, real bug, and rule mismatch, the fixes with `path:line`,
and the final counts.
