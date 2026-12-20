---
name: project-onboarding
description: Map an unfamiliar project: entry points, verified commands, module boundaries and change constraints.
---

# Project onboarding

Use when joining an unfamiliar repository or asking how to build, test and safely change it.
Produce a concise project map, not an exhaustive architecture report or an automatic setup.

## Inspect with a scope

1. Identify the workspace/package in question and read applicable `AGENTS.md` instructions before
   entering deeper trees. Preserve existing work; do not generate instructions or change config.
2. Read the relevant README, manifests, lockfiles and build/CI scripts. Use a bounded tracked-file
   listing to locate entry points and tests; exclude dependencies, generated output and unrelated
   packages. Follow references instead of reading every source file.
3. Trace one representative path: entry point to core logic to persistence/external boundary.
   Name the few modules owning those steps, public contracts and existing test locations.
4. Extract build, run, focused-test, full-test and format/lint commands from actual scripts/CI.
   Record required versions, services, ports and environment variable names, never secret values.
   Distinguish mandatory prerequisites from optional integrations and placeholders from defaults.

## Verify selectively

- Label commands `verified`, `documented` or `blocked`; do not call a command verified just because
  it appears in a README. Prefer one narrow existing check for the requested package.
- Read a script before executing it. Ask before installs, network/service startup, migrations or
  commands that publish, deploy, rewrite files or mutate data. No automatic dependency upgrade.
- Do not invent a missing command or entry point. State the gap after a targeted search, and
  distinguish repository evidence from inferred behaviour.
- If a check fails, report the exact sanitized command and cause without fixing unrelated bugs.
  Missing runtime access is a blocker to verification, not proof the project is broken.

## Deliver

Keep the result to a short overview plus:

- Entry point and 3–5 module responsibilities with `path:line` evidence.
- Command table: purpose, exact invocation, working directory, prerequisites and verification state.
- Change constraints: relevant instructions, generated files, shared contracts and risky boundaries.
- A suggested first narrow task/test and any unresolved setup blockers.

Use a small ASCII flow only if it clarifies the traced path. Do not repeat file listings, dump
source or create an onboarding document unless requested. Hand off actual repairs to the relevant
skill; mapping a project is not authorization to refactor it.
