# Real-package fixtures (ROADMAP-2 goal 159)

Unmodified runtime files and `package.json` of published npm packages, used
to check `browser`-field and `sideEffects` handling on real metadata:

| Package | Version | License | Exercises |
|---|---|---|---|
| nanoid | see package.json | MIT | `browser` object map (`./index.js` → `./index.browser.js`), `sideEffects: false`, ESM |
| picocolors | see package.json | ISC | `browser` object map, `sideEffects: false`, CommonJS |
| debug | see package.json | MIT | `browser` string field replacing `main` |
| ms | see package.json | MIT | dependency of `debug` |

Each directory keeps the package's own license file. Tests copy them into a
temporary project's `node_modules` (`install_real_packages` in
`crates/cli/tests/build_output_e2e.rs`):

- `browser_field_and_side_effects_hold_on_real_packages`: the `browser`
  mappings are applied and unused `sideEffects: false` packages leave nothing.
- `real_packages_run_the_same_with_scope_hoisting`: with `build.scopeHoist`,
  an app using nanoid (ESM), picocolors and debug (CommonJS) prints the
  expected output in Node, and its local module is folded (ROADMAP goal 61).
