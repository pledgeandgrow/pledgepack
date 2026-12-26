# PP-INT-001: A node_modules package does not match its lockfile

**Severity:** per `integrity.node_modules` (`warn` or `error`)

## Cause

With `integrity.node_modules` set to `warn` or `error`, each bundled package is compared with `package-lock.json`: it must be listed there, and its installed version must equal the locked one. The package's files are also hashed and the hash is kept in the cache folder (`integrity.json`) the first time a locked version is seen; a later build that finds other files for the same locked version reports it. A mismatch means the installed code is not what the lockfile pinned: a local edit, a partial install, or tampering.

Only npm's lockfile is read. Projects without `package-lock.json` (pnpm, yarn) are not checked.

## Fix

Reinstall from the lockfile (`npm ci`) and rebuild. If the change is intended, update the lockfile.

## Example

```
node_modules/left-pad: installed version 1.3.0 does not match the locked 1.2.0
```

The diagnostic's `docs` field is `PP-INT-001` (CONTRACT-V3 §3); pledgejs maps it
to its own docs page.
