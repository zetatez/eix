---
name: api-contract
description: Change a public API or wire format without breaking existing callers.
---

# API and wire-format changes

Use when adding, changing, or removing a public function, RPC method, HTTP endpoint, event, config
key, or serialized field.

## Classify the change

- **Additive** (new optional field, new method, new enum variant callers can ignore) ships freely,
  provided old clients ignore unknown fields and new clients tolerate their absence.
- **Behavioural** (same shape, different result or error) is breaking even when the signature is
  unchanged. Treat it as such and document it.
- **Breaking** (removed or renamed field, narrower type, new required parameter, changed default)
  needs a version bump, a migration path, and a deprecation window.

## Rules

1. Read every caller before changing a shared signature; migrate them in the same change instead of
   leaving a compatibility shim nobody asked for.
2. Serialized formats are contracts: check the compatibility rules of the format (protobuf field
   numbers, JSON unknown-field handling, TOML strictness) before reusing or removing a field. Never
   reuse a removed protobuf field number; reserve it.
3. Errors are part of the contract. Keep the code and shape callers switch on, and add new codes
   rather than redefining old ones.
4. Version negotiation happens in one place, and the server rejects an unsupported version with a
   clear error instead of guessing.
5. Defaults must be safe for an old client that does not send the new field.

## Verify

Add a test for the old client's payload against the new server and the new client against an old
server payload. Round-trip the format through a serializer and assert the unknown-field and
missing-field behaviour rather than assuming it. Note in the change what breaks and who must upgrade
first.
