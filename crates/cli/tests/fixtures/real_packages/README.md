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
temporary project's `node_modules`.
