# PP-SEC-002: Client code references a non-public environment variable

**Severity:** error

## Cause

Client code reads `process.env.X` or `import.meta.env.X` where `X` does not start with the policy's `secrets.public_env_prefix` (default `PUBLIC_`), or reads the environment with a computed key. The value would be inlined into a public file.

## Fix

Rename the variable with the public prefix if it is meant to be public, or read it on the server and send only what the page needs.

## Example

```
console.log(process.env.DATABASE_URL); // in a client module
```

The diagnostic's `docs` field is `PP-SEC-002` (CONTRACT-V3 §3); pledgejs maps it
to its own docs page.
