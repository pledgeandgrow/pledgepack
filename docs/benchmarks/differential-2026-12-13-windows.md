# Differential test: pledgepack vs esbuild

2026-12-13 · win32 x64 10.0.26300, AMD Ryzen 7 250 w/ Radeon 780M Graphics x16, 31 GB, node v24.10.0

pledgepack 0.6.0 · esbuild 0.28.1 · packages from: pnpm store (packages already installed locally)

Tested 67: 54 same, 0 differ, 8 fail only with pledgepack, 0 fail only with esbuild, 5 fail with both. 145 corpus packages not available locally. Untriaged: 0.

| package | version | result | detail | triage |
|---|---|---|---|---|
| react | 19.2.8 | same |  |  |
| react-dom | 19.2.8 | same |  |  |
| clsx | 2.1.1 | same |  |  |
| nanoid | 6.0.1 | same |  |  |
| ms | 2.1.3 | same |  |  |
| debug | 4.4.3 | same |  |  |
| semver | 7.8.5 | same |  |  |
| lodash.merge | 4.6.2 | same |  |  |
| lodash.startcase | 4.4.0 | same |  |  |
| @babel/runtime | 7.29.7 | both-fail | pledgepack: build: error: Cannot resolve module: @babel/runtime: Cannot resolve '@babel/runtime' from "\\\\?\\C:\\Users\\pledg\\AppData\\Local\\Temp\\pp-differential-157676\\_babel_runtime\\src\\index.js" \| esbuild: build: Build failed with 1 error: |  |
| scheduler | 0.27.0 | same |  |  |
| vue | 3.5.41 | pledgepack-fails | Error: [pledgepack] cannot find module: @vue/reactivity | pledgepack-bug: Runtime: `[pledgepack] cannot find module: @vue/reactivity` — a bare import of a dependency that resolves through the pnpm store is registered under a different id than it is required by. esbuild's bundle runs. |
| @vue/reactivity | 3.5.41 | same |  |  |
| @vue/shared | 3.5.41 | same |  |  |
| svelte | 5.56.8 | pledgepack-fails | Error: [pledgepack] cannot find module: ./dom/elements/attributes.js | pledgepack-bug: Runtime: `cannot find module: ./dom/elements/attributes.js` — a relative import inside the package is not in the registry at the time it is required. esbuild's bundle runs. |
| solid-js | 1.9.14 | same |  |  |
| fast-deep-equal | 3.1.3 | same |  |  |
| fast-json-stable-stringify | 2.1.0 | same |  |  |
| flatted | 3.4.2 | same |  |  |
| devalue | 5.9.2 | same |  |  |
| seroval | 1.5.6 | same |  |  |
| picomatch | 4.0.5 | same |  |  |
| minimatch | 10.2.5 | same |  |  |
| micromatch | 4.0.8 | both-fail | pledgepack: Error: [pledgepack] cannot find module: util \| esbuild: build: Build failed with 5 errors: |  |
| braces | 3.0.3 | both-fail | pledgepack: Error: [pledgepack] cannot find module: util \| esbuild: build: Build failed with 1 error: |  |
| fill-range | 7.1.1 | both-fail | pledgepack: Error: [pledgepack] cannot find module: util \| esbuild: build: Build failed with 1 error: |  |
| to-regex-range | 5.0.1 | same |  |  |
| is-number | 7.0.0 | same |  |  |
| is-glob | 4.0.3 | same |  |  |
| escape-string-regexp | 4.0.0 | same |  |  |
| whatwg-url | 15.1.0 | pledgepack-fails | build: error: Cannot resolve module: punycode/: Cannot resolve 'punycode/' from "\\\\?\\C:\\Users\\pledg\\png\\pledgestack\\pledgejs\\node_modules\\.pnpm\\tr46@6.0.0\\node_modules\\tr46\\index.js" | pledgepack-bug: Build: `Cannot resolve 'punycode/'` from tr46 — a trailing-slash specifier (the userland package, not the builtin) is not resolved. |
| tldts | 7.4.13 | same |  |  |
| punycode | 2.3.1 | same |  |  |
| fast-uri | 4.1.5 | same |  |  |
| uri-js | 4.4.1 | same |  |  |
| entities | 8.1.0 | same |  |  |
| parse5 | 8.0.1 | same |  |  |
| acorn | 8.17.0 | same |  |  |
| esprima | 4.0.1 | same |  |  |
| @babel/parser | 7.29.8 | same |  |  |
| js-tokens | 10.0.0 | same |  |  |
| postcss | 8.5.28 | pledgepack-fails | Error: [pledgepack] cannot find module: path | pledgepack-bug: Runtime: `cannot find module: path` — the package.json `browser` field maps `path`/`fs`/`url` to false for browsers; pledgepack does not apply module-level `browser` mappings, esbuild does. |
| css-tree | 3.2.1 | pledgepack-fails | build: error: Cannot resolve module: module: Cannot resolve 'module' from "\\\\?\\C:\\Users\\pledg\\png\\pledgestack\\pledgejs\\node_modules\\.pnpm\\css-tree@3.2.1\\node_modules\\css-tree\\lib\\version.js" | pledgepack-bug: Build: `Cannot resolve 'module'` from lib/version.js — the `browser` field replaces that file with dist/version.js for browsers; pledgepack ignores file-level `browser` mappings. |
| csstype | 3.2.3 | both-fail | pledgepack: build: error: Cannot resolve module: csstype: Cannot resolve 'csstype' from "\\\\?\\C:\\Users\\pledg\\AppData\\Local\\Temp\\pp-differential-157676\\csstype\\src\\index.js" \| esbuild: build: Build failed with 1 error: |  |
| source-map-js | 1.2.1 | same |  |  |
| magic-string | 0.30.21 | same |  |  |
| estree-walker | 3.0.3 | same |  |  |
| ajv | 8.20.0 | pledgepack-fails | SyntaxError: Unexpected token 'export' | pledgepack-bug: Runtime: `SyntaxError: Unexpected token 'export'` — the emitted bundle contains an `export` statement where the runtime loads it as a non-module; esbuild's bundle runs. |
| js-yaml | 4.3.2 | same |  |  |
| decimal.js | 10.6.0 | same |  |  |
| fraction.js | 5.3.4 | same |  |  |
| color-convert | 2.0.1 | same |  |  |
| color-name | 1.1.4 | same |  |  |
| events | 3.3.0 | pledgepack-fails | Error: [pledgepack] cannot find module: events | pledgepack-bug: Runtime: `cannot find module: events` — the npm package named like the Node builtin is treated as the builtin and left unbundled in a browser build; esbuild bundles the package. |
| p-limit | 3.1.0 | same |  |  |
| yocto-queue | 0.1.0 | same |  |  |
| lru-cache | 11.5.2 | same |  |  |
| sprintf-js | 1.0.3 | same |  |  |
| strip-ansi | 6.0.1 | same |  |  |
| ansi-regex | 5.0.1 | same |  |  |
| picocolors | 1.1.1 | same |  |  |
| kleur | 3.0.3 | same |  |  |
| chalk | 4.1.2 | pledgepack-fails | build: error: Cannot resolve module: chalk: Cannot resolve 'chalk' from "\\\\?\\C:\\Users\\pledg\\AppData\\Local\\Temp\\pp-differential-157676\\chalk\\src\\index.js" | pledgepack-bug: Build: `Cannot resolve 'chalk'` for chalk 4.1.2, whose `main` is a directory (`source`) and which has a `browser` entry; esbuild resolves it. |
| ws | 8.21.3 | same |  |  |
| mri | 1.2.0 | same |  |  |
| bidi-js | 1.1.0 | same |  |  |
| zimmerframe | 1.1.4 | same |  |  |

Not available locally: lodash, axios, tslib, classnames, prop-types, uuid, dayjs, moment, date-fns, zod, immer, redux, @reduxjs/toolkit, react-redux, zustand, rxjs, qs, query-string, lodash-es, lodash.debounce, lodash.throttle, lodash.isequal, core-js, regenerator-runtime, object-assign, react-is, hoist-non-react-statics, react-router, react-router-dom, history, @tanstack/react-query, @tanstack/query-core, swr, react-hook-form, yup, formik, styled-components, @emotion/react, @emotion/styled, @emotion/cache, framer-motion, react-transition-group, @floating-ui/dom, @floating-ui/react, @popperjs/core, tippy.js, react-select, react-dropzone, react-intersection-observer, react-use, chart.js, d3, d3-scale, d3-array, d3-shape, d3-selection, three, gsap, animejs, popmotion, vue-router, pinia, preact, preact-render-to-string, lit, lit-html, @lit/reactive-element, alpinejs, htmx.org, jquery, mobx, mobx-react-lite, valtio, jotai, recoil, xstate, @xstate/fsm, effector, nanostores, deep-equal, dequal, json-stable-stringify, superjson, serialize-javascript, path-to-regexp, url-parse, htmlparser2, dompurify, sanitize-html, marked, markdown-it, remark-parse, unified, mdast-util-from-markdown, micromark, highlight.js, prismjs, shiki, yaml, toml, smol-toml, papaparse, xlsx, jszip, fflate, pako, crypto-js, js-cookie, universal-cookie, big.js, bignumber.js, mathjs, numeral, accounting, i18next, react-i18next, intl-messageformat, @formatjs/intl-localematcher, color, chroma-js, tinycolor2, polished, eventemitter3, mitt, tiny-emitter, nanoevents, p-queue, p-retry, async, quick-lru, printf, string-width, idb, localforage, dexie, socket.io-client, graphql, graphql-tag, @apollo/client, urql, fuse.js, lunr, flexsearch, minimist, yargs-parser
