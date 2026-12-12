# PP-BND-002: A client entry reaches a server-only entry module

**Severity:** error

## Cause

A client entry (`entries[]` in a v2 policy) statically imports a file listed in `server.entries` that is not a route page (`server:api:*`, `server:main`, actions …). Its code, and everything it imports, would be bundled for the browser. `server:route:*` page modules are allowed: route hydration imports the page component.

## Fix

Call the API route over HTTP (or through a server action) instead of importing it, and move shared types or helpers into a module that both sides import.

## Example

```
// .pledge/gen/client/islands/OrdersTable.tsx
import { GET } from '../../../../app/api/orders/route';
```

The diagnostic's `docs` field is `PP-BND-002` (CONTRACT-V3 §3); pledgejs maps it
to its own docs page.
