# PP-INT-001: A node_modules package does not match its lockfile

**Severity:** per `integrity.node_modules` (`warn` or `error`)

## Cause

With `integrity.node_modules` set to `warn` or `error`, each bundled package's installed version is compared with the lockfile, and when the package manager keeps per-file integrity data the package's files are compared with it. A mismatch means the installed code is not what the lockfile pinned: a local edit, a partial install, or tampering.

## Fix

Reinstall from the lockfile (`pnpm install --frozen-lockfile`, `npm ci`) and rebuild. If the change is intended, update the lockfile.

## Example

```
package left-pad 1.3.0 does not match its lockfile (lockfile pins 1.2.0)
```

The diagnostic's `docs` field is `PP-INT-001` (CONTRACT-V3 §3); pledgejs maps it
to its own docs page.
