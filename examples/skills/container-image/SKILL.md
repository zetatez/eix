---
name: container-image
description: Write a production image: small runtime, cached layers, no secrets in history.
---

# Container images

Use when adding a Dockerfile, shrinking an image, or fixing a build that is slow or leaks
credentials.

## Structure

Multi-stage by default: a build stage with the toolchain, a runtime stage with only the artefacts.
Order the layers least-changing first (system packages, then dependency manifests, then source) so a
code edit does not reinstall dependencies. Copy the lock file with the manifest; a lock file left out
of the `COPY` is the usual reason a reproducible build is not reproducible.

Mount caches instead of committing into a layer: `RUN --mount=type=cache,target=/root/.cache/pip`
and its npm, cargo, and go equivalents, with BuildKit enabled.

## Runtime

Run as a non-root user, declared after the files are copied so ownership is right. Pin the base image
by tag with a digest, never `:latest`, and choose the smallest base that keeps the app's native
dependencies working: alpine for static binaries, slim when glibc or manylinux wheels are needed,
distroless where a shell is not wanted.

Secrets never enter an `ARG` or `ENV`, because both persist in the image history. Pass them with a
BuildKit secret mount, `RUN --mount=type=secret,id=npmrc,target=/root/.npmrc`, supplied at build time
by `docker build --secret id=npmrc,src=$HOME/.npmrc`, or fetch them at runtime.

`EXPOSE` documents the port and does not publish it. A `HEALTHCHECK` belongs in the image only when
the orchestrator does not already probe the app.

## `.dockerignore`

Exclude `.git`, dependency directories, build output, virtual environments, `.env` files, tests, and
local caches. A missing ignore file sends the whole repository, secrets included, to the daemon on
every build.

## Verify

Build the image and run it with the environment it needs, not just `docker build` succeeding. Check
the entrypoint actually starts the app, the port answers, the process does not run as root
(`docker run --rm <image> id`), and `docker history` shows no secret. Report the final size and what
you could not test without a registry.
