# PP-CSP-001: An inline script was emitted while the policy forbids them

**Severity:** warning (error in strict mode)

## Cause

Generated HTML contains an inline `<script>` while `csp.inline_scripts` is `forbid`. Under a strict CSP the browser refuses to run it.

## Fix

Move the code into a module script, or set `csp.inline_scripts` to `hash` so its hash is listed in the route manifest's `csp.script_hashes`.

## Example

```
<script>window.__DATA__ = {…}</script>
```

The diagnostic's `docs` field is `PP-CSP-001` (CONTRACT-V3 §3); pledgejs maps it
to its own docs page.
