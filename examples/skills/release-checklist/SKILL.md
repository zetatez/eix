---
name: release-checklist
description: Prepare, verify, and roll out a release without surprises.
---

# Release checklist

Use when cutting a versioned release, publishing a package, or rolling out a deploy.

## Before the tag

- The default branch is green in CI on the exact commit you will tag. Re-run the suite locally when
  CI is older than the last merge.
- `git status` is clean; the changelog names every user-visible change, breaking change, migration,
  and security fix since the last release, and links the issues.
- The version is bumped in every place the project declares it (manifest, lock file, package
  metadata, docs, `--version` output). A version string in two files is a bug waiting to happen.
- Breaking changes have a migration note and, when the ecosystem expects it, a deprecation window.
- Dependency and license checks pass; no unintended advisory is newly introduced.

## Build and verify the artifact

Run the same command CI publishes with, then test the artifact itself rather than the source tree:
install it into an empty environment, run `--version`, run the smoke command from the README, and
check that the packaged file list contains no secrets, no local paths, and no test fixtures.

## Roll out

Canary first where the platform allows it: a small traffic slice or a single instance, watched for
error rate, latency, and saturation against the previous version. State the abort criteria before
starting, and the exact rollback command. Roll back on the criteria, not on a hunch, and do not
debug forward during a rollout.

## After

Tag, publish, and confirm the published artifact is the one you verified (checksum or digest). Write
the smoke result, the rollout outcome, and any follow-up into the release notes.
