# PP-CAP-001: A module or package uses a capability its grant does not include

**Severity:** error

## Cause

A module reaches `node:fs`, `net`/`fetch`, `child_process`, `process.env`, `eval`/`new Function`/`import(<variable>)` or `@pledgestack/db` (directly or through its imports), and the build policy's `capabilities` grant for that module (or package) does not list the capability. `import_chain` shows the path from the route module to the capability; `package` names the npm package when the package itself uses it.

## Fix

Grant the capability in the policy (`capabilities.modules["app/orders/**"]`, `capabilities.packages["name"]`), or move the code that needs it behind a module that has the grant. Host- and path-qualified grants (`net:api.stripe.com`, `fs:read:./uploads`) are enforced by pledgejs at run time.

## Example

```
import fs from 'node:fs';           // app/report/page.tsx
export const r = fs.readFileSync;  // PP-CAP-001: fs is not granted
```

The diagnostic's `docs` field is `PP-CAP-001` (CONTRACT-V3 §3); pledgejs maps it
to its own docs page.
