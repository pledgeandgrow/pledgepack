# PP-SEC-001: A secret marker module is reachable from a client entry

**Severity:** error

## Cause

A module that imports a secret marker (for example `@pledgestack/secret`) is in the static import graph of a client entry, so its code (and the secret it handles) would ship to the browser.

## Fix

Keep the secret-handling module on the server: import it only from route handlers, actions or `*.server.ts` files, and pass the client only the derived, non-secret value.

## Example

```
// app/pay/Widget.client.tsx
import { stripeKey } from '../../lib/keys'; // lib/keys imports @pledgestack/secret
```

The diagnostic's `docs` field is `PP-SEC-001` (CONTRACT-V3 §3); pledgejs maps it
to its own docs page.
