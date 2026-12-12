# PP-BUD-001: A route's JavaScript is over its budget

**Severity:** warning (error in strict mode)

## Cause

The JavaScript a route loads (with a v2 policy: every chunk in `routes[].preload`) is larger than `js_budgets.routes[path]` or `js_budgets.default`, measured as `js_budgets.measure` (`raw`, `gzip` or `brotli`). The message also reports the raw, gzip and brotli sizes.

## Fix

Move rarely used code behind `import()`, turn interactive parts into islands, drop heavy dependencies, or raise the route's budget deliberately.

## Example

```
route /orders ships 131000 bytes of JS (brotli; raw 410000, gzip 150000, brotli 131000), over its budget of 130000
```

The diagnostic's `docs` field is `PP-BUD-001` (CONTRACT-V3 §3); pledgejs maps it
to its own docs page.
