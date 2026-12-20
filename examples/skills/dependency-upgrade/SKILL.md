---
name: dependency-upgrade
description: Upgrade scoped dependencies, migrate breaking changes and verify lockfile and runtime compatibility.
---

# Dependency upgrades

Use for a requested dependency/version upgrade or a fix for a dependency advisory. Upgrade only
the agreed package set; do not interpret one upgrade as permission to refresh the whole graph.

## Establish the target

1. Read manifests, lockfiles, workspace overrides and CI toolchain versions. Identify installed
   versus declared versions, direct/transitive ownership, feature flags and supported runtimes.
2. Confirm the target version or policy. If unspecified, choose the smallest compatible version
   meeting the request; explain and ask before a major release, toolchain change or wider scope.
3. Read authoritative release/migration notes and relevant advisories. Identify API, default,
   serialization, platform, license and native-library changes affecting actual call sites.
   A vulnerable package in the graph is not proof of exploitability; report evidence and uncertainty.

## Upgrade with the existing tools

- Use the repository's package manager and lockfile workflow. Scope the update command, preserve
  registry configuration and credentials, and do not hand-edit lockfile hashes or switch managers.
- Respect offline/network and install-script permissions; inspect lifecycle risks before execution.
  Missing download access is a blocker, not a reason to remove integrity checks.
- Migrate affected calls, tests and user-visible docs together. Preserve existing behaviour unless
  the user approves a change; do not hide incompatibilities with broad ignores or skipped tests.
- Inspect manifest/lockfile changes for duplicate versions, unexpected transitive churn, new
  features and platform/runtime requirements. Explain unavoidable graph changes; leave unrelated
  user edits untouched. Do not downgrade another dependency silently to make resolution succeed.
- For an advisory, verify the resolved graph reaches the fixed version/range. Do not treat an
  audit exception, ignored advisory or disappearance from one platform's build as remediation.

## Verify and report

Run focused tests on the dependency's integration, then relevant broader build/type/test checks
using the supported toolchain. Test exposed serialization/default changes and native/platform
behaviour where applicable; clearly mark unavailable matrix checks. Use existing audit/license
checks when relevant, keeping unrelated advisories and pre-existing failures separate.

Report before/after declared and resolved versions, breaking-change adaptations, graph/toolchain
impact, checks and remaining risks. A successful install or lockfile resolution is not proof the
application works. No commit, release or publication unless requested.
