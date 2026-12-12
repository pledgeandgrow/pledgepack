# PP-BND-001: A server-only module is reachable from a client entry

**Severity:** error

## Cause

A module matching `server_only.patterns` (for example `**/*.server.ts`) or importing a `server_only.markers` package (`server-only`, `@pledgestack/server`, …) is in a client entry's static import graph.

## Fix

Import server-only code only from server modules. Pass data to the client through props or a loader, not by importing the server module.

## Example

```
// app/orders/Table.client.tsx
import { db } from '../../lib/db.server';
```

The diagnostic's `docs` field is `PP-BND-001` (CONTRACT-V3 §3); pledgejs maps it
to its own docs page.
