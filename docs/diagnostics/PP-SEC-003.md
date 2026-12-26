# PP-SEC-003: A secret-looking token is in an emitted client file

**Severity:** error; warning for high-entropy strings in standard mode

## Cause

After emit, every file under `client/` is scanned for known key formats (AWS, Stripe, GitHub, Slack, private keys …), inlined non-public `.env` values and, with `secrets.scan_output: true`, high-entropy string literals. `file`, `line` and `column` point into the emitted file; the token itself is never repeated in the diagnostic.

## Fix

Remove the credential from client code (move the call to the server), rotate the key if it was ever deployed, and keep server-only variables without the public prefix. An entropy-only finding that is not a secret can be split or moved out of a string literal.

## Example

```
export const key = 'sk_live_…'; // PP-SEC-003 in client/route-pay.1a2b3c.js
```

The diagnostic's `docs` field is `PP-SEC-003` (CONTRACT-V3 §3); pledgejs maps it
to its own docs page.
