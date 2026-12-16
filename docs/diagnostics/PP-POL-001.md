# PP-POL-001: The build policy is invalid

**Severity:** error

## Cause

`--policy` points at a file that cannot be read, is not JSON, has an unsupported `schema_version`, an unknown top-level key, a prototype key (`__proto__`, `constructor`, `prototype`), an unknown capability, a bad glob or another invalid value. A v1 policy may not use v2 keys (`entries`, `server`, `integrity`, `dev`, `chunk_imports`).

## Fix

Fix the field named in the message. pledgejs writes the policy; if it is generated, update pledgejs or report the mismatch.

## Example

```
{ "schema_version": 2, "modee": "strict" }  // unknown field `modee`
```

The diagnostic's `docs` field is `PP-POL-001` (CONTRACT-V3 §3); pledgejs maps it
to its own docs page.
