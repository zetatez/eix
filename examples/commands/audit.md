---
description: Audit a path, service, or diff for exploitable security issues
---

Audit: $ARGUMENTS

Scope it to a path, a service, or a diff. "Audit the app" produces a list of everything and a fix
for nothing.

Walk the trust boundaries: every point untrusted input enters (query string, body, headers, uploads,
webhooks, message payloads) and every point it reaches something dangerous (SQL, shell, filesystem
paths, templates, deserialisers, redirects, outbound requests). Then authentication and
authorisation, where a missing ownership check is the usual bug, then secrets in code, config, and
logs, then dependency and crypto choices, then what the error paths leak.

Report, do not fix, until asked. Every finding carries `path:line`, the attack with a concrete
input, a severity, and the smallest correct fix. An unexploitable suspicion is labelled speculation
and kept off the confirmed list, and nothing is reported without an exploit path or a rule the
repository documents.

Report the scope, the confirmed findings by severity with their exploit paths, the open suspicions,
and what you would audit next.
