# PP-ENT-001: An entry in `entries` or `server.entries` is invalid or missing

**Severity:** error

## Cause

A v2 policy entry has an empty or duplicate id, an unknown `kind`, a path that is absolute, uses `\\` or `..`, a `route` entry without `routes`, a route that does not start with `/`, an invalid `server.target`, or its `file` does not exist when the build starts.

## Fix

pledgejs generates the entry files before calling pledgepack; make sure generation ran and that the policy and the generated files come from the same run.

## Example

```
{ "id": "island:Chart", "kind": "island", "file": ".pledge/gen/client/islands/Chart.tsx" }  // file missing
```

The diagnostic's `docs` field is `PP-ENT-001` (CONTRACT-V3 §3); pledgejs maps it
to its own docs page.
