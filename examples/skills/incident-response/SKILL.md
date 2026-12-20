---
name: incident-response
description: Triage a production incident, find the cause, and write the timeline.
---

# Incident response

Use when something in production is broken, slow, or returning errors.

## Order of work

1. **Stabilise before diagnosing.** If users are affected, the first action is the cheapest
   reversible mitigation: roll back the last deploy, shift traffic, disable the feature flag, raise a
   limit, or shed load. Record the time and what you did.
2. **Establish the blast radius.** Which requests, tenants, regions, and versions are affected, and
   since when? Compare a failing and a healthy instance rather than reading code first.
3. **Bisect in time.** Diff the last known-good deploy, config change, migration, certificate, and
   dependency bump against the first bad timestamp. Most incidents start with a change; find it.
4. **Check the four resources.** Saturation of CPU, memory, disk, or file descriptors; connection
   pool exhaustion; a dependency's latency or error rate; DNS and TLS expiry.
5. **Confirm with a measurement.** A dashboard spike, a log line with counts, or a trace that shows
   where time is spent. Do not declare a root cause from a plausible story alone.

## Do not

- Restart or scale out as the only response: it destroys evidence and recurs on the next deploy.
- Change several things at once during mitigation; you will not know what fixed it.
- Guess at the root cause. Say what is ruled out and what remains unverified.

## After the incident

Write the timeline first (timestamps, action, result, in UTC), then contributing factors, then the
detection gap (why we learned from users rather than alerts), then actions with an owner and a
verification step for each. Separate the trigger from the underlying weakness.
