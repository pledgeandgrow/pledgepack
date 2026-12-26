# Pledge Architecture

> Design reference only. What works today, with proofs, is in
> [../ROADMAP.md](../ROADMAP.md) and [STATUS.md](STATUS.md); this file makes
> no "Done" claims (ROADMAP goal 16). Production emit lowers modules into
> `__pp.def`/`__pp.req` records wrapped in the `__pp` runtime
> (`crates/core/src/bundle.rs`); with `build.scopeHoist` (on by default) ES
> modules that only one tree of the chunk imports are first folded into
> their importer's record (`crates/core/src/hoist.rs`). Chunks are
> content-hashed and keyed in
> `manifest.json`. The PledgeJS contract (`--framework pledgestack`,
> `--policy`, manifest v2) is [CONTRACT.md](CONTRACT.md).

## Overview

Pledge is a hybrid Rust + Zig bundler that uses:
- **Zig** for hot paths (file I/O, module graph, SIMD scanning, hashing) via C ABI
- **Rust** for orchestration (build engine, resolver, cache, dev server, optimizer, plugin host)
- **Oxc** for JavaScript/TypeScript/JSX transformation (replacing SWC/esbuild)
- **QuickJS** (rquickjs 0.15.0) for JS plugin execution (Vite-compatible plugin API, ES2020 compliant)

## Data Flow

```
User source files (src/*.tsx, *.ts)
        │
        ▼
   BuildEngine
   ├── Resolver ──► resolves import specifiers to file paths
   ├── Zig I/O ────► pledge_io_read_file() via C ABI
   ├── Transform ──► Oxc: parse → semantic → transform → codegen
   ├── Cache ──────► task graph: memory → pack files on disk → remote (feature `remote-cache`)
   └── Graph ──────► Zig arena-allocated module graph
        │
        ▼
   Optimizer
   ├── Tree shaking (reachability + export-demand shake → stub registry)
   ├── Chunk splitting (entry / vendor / shared)
   └── Manual chunks (async chunks come from `BuildEngine::async_chunks`)
        │
        ▼
   Emitter
   ├── Scope hoisting (hoist.rs: fold ES modules into one record per tree)
   ├── Lowering (bundle.rs: ESM → `__pp.def`/`__pp.req` records)
   └── out_dir (`__pp` runtime chunks, manifest.json, index.html)
```

## Crate Dependency Graph

```
pledgepack-cli (binary `pledge`)
├── pledgepack-core (a11y, advanced, analyzer, asset_emit, asset_pipeline, ast_pool, bench, budgets, bundle, bundle_report, client_v3, compression, config, config_validate, css_advanced, css_features, css_in_js, css_urls, dep_bundler, detect, diagnostics, doctor, ecosystem, edge, encrypt, engine, env, estree, export_check, fonts, hoist, html, html_doc, html_files, i18n, image_pipeline, import_scan, integrity, js_config, migrate, mime, module, module_graph, performance, pipeline, plugin_docs, plugin_hooks, plugin_lock, plugin_registry, plugin_system, plugin_template, policy, policy_graph, polyfills, postcss, profile, refresh, router, rtl, runtime_helpers/*, security, service_worker, sourcemap_compose, svg, syntax_level, tailwind_v4, task_transform, term, transform/*, transparency, type_check, webhooks; `image_pipeline` only with the core feature `images`, and `i18n` is the stub `i18n_off.rs` without the feature `i18n`)
│   ├── pledgepack-cache (function-level cache, memory + disk)
│   ├── pledgepack-native-sys (FFI to Zig)
│   ├── pledgepack-resolver (tsconfig, exports, node_modules; single resolution implementation — engine delegates to it)
│   ├── pledgepack-task-system (task graph behind task_transform.rs)
│   ├── oxc (parser, semantic, transformer, codegen)
│   ├── lightningcss (CSS minification, CSS Modules)
│   ├── blake3 (content hashing for CSS Modules + cache keys)
│   ├── flate2 (gzip compression)
│   ├── brotli (Brotli compression)
│   ├── rayon (parallel transforms, parallel plugin execution)
│   └── dashmap (concurrent cache, concurrent plugin registry)
├── pledgepack-dev-server (axum, notify, tokio-tungstenite, reqwest, rustls; dev_cache, fs_guard, hmr_diff, imports, js_plugins_off, lazy_pipeline, middleware, origin_guard, plugin_hooks, shell_generator, watcher)
│   ├── pledgepack-core
│   ├── pledgepack-resolver
│   ├── pledgepack-js-plugin-host (optional, dev-server feature `js-plugins`)
│   └── pledgepack-native-sys
├── pledgepack-cache (function-level cache, memory + disk; remote.rs S3/GCS/HTTP backends and remote_tls.rs behind the cache feature `remote` / CLI feature `remote-cache`; git_cache.rs, legacy engine only)
├── pledgepack-optimizer (tree shaking, chunk splitting)
│   └── pledgepack-core
├── pledgepack-js-plugin-host (optional, CLI feature `js-plugins`; QuickJS/rquickjs JS runtime, Vite-compatible plugin API; test runner behind the `test-runner` feature)
├── pledgepack-adapter-pledgestack (React frontend route discovery + manifest)
├── pledgepack-extras (optional, CLI feature `extras`: playground, visual regression)
├── axum + tower-http (serve/analyze commands)
└── tokio (async runtime)

pledgepack-task-system ── pledgepack-task-system-macros (#[task]), pledgepack-cache, pledgepack-native-sys (feature `zig-graph`)
pledgepack-wasm-plugin-host ── pledgepack-core, wasmtime 48 (no other workspace crate depends on it)
```

There is no React, Solid, Next.js or TanStack adapter crate; those were
removed (ROADMAP goals 21–23).

The default CLI build is slim (`default = []` in `crates/cli/Cargo.toml`).
Optional features: `images` (image pipeline, favicons), `sass` (`grass`),
`js-plugins` (QuickJS plugin host), `remote-cache`; `full` enables all four.
`extras` adds the playground, visual regression, i18n and the test runner.
Without `images`, `sass` or `i18n` the config or file that needs it is
refused with a message naming the feature; without `remote-cache` an
enabled `cache.remote` is reported and skipped; without `js-plugins`
`pledgepack build` with configured `plugins` fails
(`js_plugins_off::not_built()` in `pledgepack-dev-server`) and the dev
server skips `plugins/` with a warning.

## External Dependencies

### Workspace Dependencies (`[workspace.dependencies]` in `Cargo.toml`)

| # | Crate | Version | Features | Used By |
|---|-------|---------|----------|---------|
| 1 | `serde` | 1 | derive | adapter-pledgestack, cache, cli, core, dev-server, extras, js-plugin-host, resolver, task-system, wasm-plugin-host |
| 2 | `serde_json` | 1 |  | adapter-pledgestack, cache, cli, core, dev-server, js-plugin-host, optimizer, resolver, task-system, wasm-plugin-host |
| 3 | `bincode` | 2 | serde | cache, core, task-system |
| 4 | `tokio` | 1 | rt-multi-thread, macros, fs, net, sync, signal | cache, cli, core, dev-server, task-system |
| 5 | `futures` | 0.3 |  | task-system |
| 6 | `axum` | 0.8 |  | cli, dev-server |
| 7 | `tower-http` | 0.6 | fs, cors | cli, dev-server |
| 8 | `tokio-tungstenite` | 0.29 |  | dev-server (cli tests) |
| 9 | `oxc` | 0.141 | transformer, codegen, minifier, semantic, ast_visit | core, js-plugin-host, optimizer |
| 10 | `lightningcss` | 1.0.0-alpha.72 | default features off | core |
| 11 | `blake3` | 1 |  | cache, core, dev-server, js-plugin-host, task-system, wasm-plugin-host |
| 12 | `sha2` | 0.11 |  | cache, cli, core |
| 13 | `hmac` | 0.13 |  | core |
| 14 | `hex` | 0.4 |  | cache, core |
| 15 | `base64` | 0.22 |  | cache, cli, core, dev-server |
| 16 | `image` | 0.25 | default features off; jpeg, png, webp, gif, bmp, ico | core (optional, feature `images`), extras |
| 17 | `tracing` | 0.1 |  | cache, cli, core, dev-server, js-plugin-host, optimizer, resolver, task-system, wasm-plugin-host |
| 18 | `tracing-subscriber` | 0.3 | env-filter | cli |
| 19 | `anyhow` | 1 |  | adapter-pledgestack, cache, cli, core, dev-server, extras, js-plugin-host, optimizer, resolver, task-system, wasm-plugin-host, native-sys |
| 20 | `thiserror` | 2 |  | core, task-system |
| 21 | `clap` | 4 | derive, env | cli |
| 22 | `clap_complete` | 4 |  | cli |
| 23 | `indicatif` | 0.18 |  | cli |
| 24 | `inquire` | 0.9 |  | cli |
| 25 | `notify` | 8 |  | cli, core, dev-server |
| 26 | `notify-debouncer-full` | 0.7 |  | core, dev-server |
| 27 | `libc` | 0.2 |  | cli (unix), dev-server (unix) |
| 28 | `windows-sys` | 0.61 | Win32_Foundation, Win32_Storage_FileSystem, Win32_System_IO, Win32_System_Threading, Win32_Security | cli (Windows), dev-server (Windows) |
| 29 | `rayon` | 1 |  | core, optimizer |
| 30 | `dashmap` | 6 |  | cache, core, resolver, task-system |
| 31 | `mimalloc` | 0.1 |  | cli |
| 32 | `tikv-jemallocator` | 0.7 |  | cli (non-Windows) (optional) |
| 33 | `camino` | 1 |  | cli |
| 34 | `globset` | 0.4 |  | cli, core, optimizer |
| 35 | `regex` | 1 |  | cli, core |
| 36 | `memmap2` | 0.9 |  | cache, core, task-system |
| 37 | `comfy-table` | 7 |  | cli, core |
| 38 | `serde-saphyr` | 1.3 |  | core |
| 39 | `miette` | 7 | fancy | cli |
| 40 | `clap_mangen` | 0.3 |  | cli |
| 41 | `humansize` | 2 |  | core |
| 42 | `similar` | 2 | text | dev-server |
| 43 | `opener` | 0.8 |  | dev-server |
| 44 | `local-ip-address` | 0.6 |  | dev-server |
| 45 | `schemars` | 1 |  | core |
| 46 | `grass` | 0.13 |  | core (optional, feature `sass`) |
| 47 | `toml` | 1.1 |  | core |
| 48 | `ureq` | 3 | json | core |
| 49 | `scraper` | 0.22 |  | cli, core |
| 50 | `reqwest` | 0.13 | default features off; rustls-no-provider (cache adds blocking; dev-server adds json, stream) | cache (optional, feature `remote`), dev-server |
| 51 | `tempfile` | 3 |  | dev-dependencies only |
| 52 | `criterion` | 0.5 |  | dev-dependencies only |
| 53 | `zstd` | 0.13 |  | cache, task-system |
| 54 | `ed25519-dalek` | 3 |  | cache, core |
| 55 | `subtle` | 2 |  | core |
| 56 | `zeroize` | 1 |  | cache, core |
| 57 | `wasmtime` | 48 |  | wasm-plugin-host |
| 58 | `wasmtime-wasi` | 48 |  | wasm-plugin-host |
| 59 | `wasmtime-wasi-io` | 48 |  | wasm-plugin-host |
| 60 | `parking_lot` | 0.12 |  | wasm-plugin-host |

### Sub-crate Local Dependencies (not in workspace)

| # | Crate | Version | Features | Used By |
|---|-------|---------|----------|---------|
| 61 | `brotli` | 8 |  | core |
| 62 | `flate2` | 1 |  | core |
| 63 | `futures-util` | 0.3 |  | dev-server |
| 64 | `hyper` | 1 | http1, http2, server | dev-server |
| 65 | `hyper-util` | 0.1 | server, server-auto, server-graceful, tokio, http1, http2, service | dev-server |
| 66 | `json5` | 0.4 |  | core |
| 67 | `proc-macro2` | 1 |  | task-system-macros |
| 68 | `proptest` | 1 |  | dev-dependencies only |
| 69 | `quote` | 1 |  | task-system-macros |
| 70 | `rand` | 0.8 |  | cache, core |
| 71 | `rcgen` | 0.14 |  | dev-server |
| 72 | `rquickjs` | 0.15 |  | js-plugin-host |
| 73 | `rustls` | 0.23 | ring, logging, std, tls12 | cache (optional), dev-server |
| 74 | `rustls-pki-types` | 1 | alloc | dev-server |
| 75 | `rustls-webpki` (as `webpki`) | 0.103 | std | cache (optional) |
| 76 | `syn` | 2 | full, parsing, visit, extra-traits | task-system-macros |
| 77 | `tokio-rustls` | 0.26 | ring, tls12 | dev-server |
| 78 | `tower` | 0.5 | limit, buffer, util | dev-server |
| 79 | `webpki-roots` | 1 |  | cache (optional) |

`Cargo.toml` and each crate's `Cargo.toml` are the source of truth; this table is a snapshot.

### Build Profile

```toml
[profile.release]
opt-level = 3
lto = "fat"
codegen-units = 1
panic = "unwind"
strip = true

[profile.release-fast]
inherits = "release"
opt-level = 2
lto = "thin"
codegen-units = 16
panic = "unwind"
strip = false

[profile.dev]
opt-level = 0
incremental = true
debug = "line-tables-only"

[profile.dev.package."*"]
debug = false
```

The workspace has 13 member crates (12 under `crates/` plus `native-sys`) and
uses resolver v2.

## Zig Native Layer (`native-sys/` + `native-sys/zig/*.zig`)

### C ABI Exports
All exports are in `native-sys/zig/lib.zig` and declared in `native-sys/src/lib.rs`:
- `pledge_graph_create()`, `pledge_graph_add_module()`, `pledge_graph_add_dependency()`, `pledge_graph_get_dependents()`, `pledge_graph_get_dependencies()` — Arena-allocated module graph
- `pledge_task_graph_*` — Arena-allocated task graph (128-bit task IDs) used by `pledgepack-task-system`
- `pledge_io_read_file()`, `pledge_io_read_files_batch()`, `pledge_io_free()` — File reads into C-heap buffers that the caller frees
- `pledge_simd_find_imports()` — SIMD import scanning
- `pledge_simd_summarize_module()` — One-pass module summary: import offsets, flags, counts and a 128-bit content hash

The Rust side (`native-sys/src/lib.rs`) defines `___chkstk_ms` (Windows x86_64
stack probing) for MSVC builds only (`#[cfg(target_env = "msvc")]`); MinGW's
runtime provides its own.

### Key Design Decisions
- **Arena allocation**: Module graph nodes live in one arena; destroying the graph frees the arena
- **SIMD scanning**: 32-byte vectors on x86_64, 16-byte on other targets (`simd.zig`)
- **io_uring / IOCP**: Batched reads use io_uring on Linux; `io.zig` selects IOCP on Windows and a thread pool elsewhere
- **Stack probing**: `___chkstk_ms` shim for MSVC builds only; MinGW toolchains use the runtime-provided symbol

## Rust Orchestration Layer

### BuildEngine (`crates/core/src/engine.rs`)
- BFS module graph traversal from the entry points, one level at a time: the files of a level are read as one batch, and scanned, resolved and hashed in parallel
- The modules are then transformed as tasks of the task graph (`transform_modules_via_tasks()`); a result whose inputs did not change comes from memory, disk or the remote cache
- `PLEDGE_LEGACY_ENGINE` selects the older engine: memory (`DashMap<u64, CachedOutput>`) → disk (`FunctionCache` with bincode) → remote, a saved `module_graph.bin` and git tree hashes
- Emits content-hashed `__pp` runtime chunks + `manifest.json` + the HTML pages to `config.out_dir` (dev mode serves transformed modules on demand instead)

### Transform Pipeline (`crates/core/src/transform/`)

The transform module is split into focused submodules:
- `mod.rs` — `TransformOutput` struct + `transform()` dispatcher (dispatches by `ModuleKind`)
- `js.rs` — JS/TS/JSX via Oxc, dynamic import detection
- `css.rs` — Lightning CSS, CSS Modules, PostCSS/Tailwind, Sass
- `assets.rs` — JSON, static assets, WASM, shaders
- `dynamic_import_vars.rs`, `import_attrs.rs` — dynamic `import()` with variables, import attributes
- `env.rs` — Environment variables and `define`
- `glob.rs`, `asset_refs.rs` — `import.meta.glob`; `new URL("./file", import.meta.url)`
- `data.rs` — MDX, GraphQL, YAML, CSV, TSV, TOML
- `utils.rs` — Source maps, Web Worker import transforms
```
Source string
    │
    ├── Text passes: import attributes, `import()` with variables,
    │   import.meta.glob, `new URL(…, import.meta.url)`, CSS-in-JS extraction
    │
    ├── Oxc Parser (SourceType from file extension)
    │       → AST (Program)
    │
    ├── Oxc SemanticBuilder
    │       → SymbolTable + ScopeTree
    │
    ├── Oxc Transformer (JSX, TS type stripping, syntax lowering to the target)
    │       → JsxRuntime::Automatic (react/jsx-runtime;
    │         react/jsx-dev-runtime in development)
    │       → Transformed AST
    │
    ├── Constants: `config.define`, then import.meta.env.* and
    │   process.env.NODE_ENV, replaced in the AST
    │
    ├── Oxc Minifier (production only)
    │       → Dead code elimination, variable mangling
    │
    ├── Oxc Codegen
    │       → JavaScript string + source map
    │
    └── Web Worker URLs (Worker + SharedWorker, ?worker/?sharedworker suffixes)
```

React Fast Refresh code is added by the dev server, not here.

### Framework Adapters

PledgeJS is React only. Vue, Svelte and Astro single-file components were
removed in 0.5.0: `transform()` in `transform/mod.rs` fails on `.vue`,
`.svelte` and `.astro` files with an "unsupported" error. The CLI rejects
`framework` values `vue`, `svelte`, `solid`, `next`, `tanstack` and `astro`
(`unsupported_framework()` in `crates/cli/src/main.rs`). The Next.js and
TanStack adapter crates no longer exist.

#### PledgeJS (`crates/adapter-pledgestack/`)
- React framework adapter (Next.js-style App Router)
- Scans `app/` for React `.tsx` pages (file-based routing, dynamic `[slug]` segments)
- Scans `app/**/route.ts` for API routes and root or `app/` `middleware.ts`
- Generates `RouteManifest` (JSON) with frontend + API routes + middleware
- SSR/SSG detection from `getServerSideProps` / `getStaticProps` / `revalidate` exports
- The `server/` Rust backend (`server/api/*.rs` with `#[route]` macros,
  `server/middleware/*.rs`, `server/lib.rs`) and `.psx`/`.ps` files were removed.
  The manifest keeps `backend: []` and `server_entry: null` for compatibility.
  Native `route.rs` / `route.zig` handlers next to `route.ts` are only a
  proposal (CONTRACT-V3 §9); nothing implements them.

### CSS Processing (`transform/css.rs:transform_css` + `process_postcss`)
- Lightning CSS: minification, nesting, autoprefixing
- Sheets without a Tailwind v4 theme or a PostCSS config: `process_postcss` expands `@tailwind` directives and `@apply`
- 80+ Tailwind utility class mappings
- CSS Modules: `*.module.css` (and `.module.scss` / `.module.sass`) class names become `_name_<hash>`, where the hash is blake3 of the file's path in the project

### Resolver (`crates/resolver/src/lib.rs`)
- The single resolution implementation — `pledgepack-core` depends on it and
  `BuildEngine::resolve` delegates to it via `engine::module_resolver`
  (aliases/extensions/conditions/workspace derived from `PledgeConfig`), so
  engine and tooling can no longer diverge
  (`crates/core/tests/resolver_conformance.rs` pins the contract)
- Resolution order: aliases (`resolve.alias`, then tsconfig `paths`) →
  `imports` (`#subpath`) → the importer's package.json `browser` map →
  relative → absolute → workspace packages → node_modules → tsconfig `baseUrl`
- Package.json: `exports` → `browser` (browser builds only) → `module` → `main`
- Conditions: those from the config first, then the runtime (`browser` or
  `node`), `import` and `module` (or `require`), `default`
- Subpath patterns: `./utils/*` → `./utils/*.js`
- DashMap cache per (importer, specifier) pair; results are canonicalized

### Cache (`crates/cache/src/lib.rs`)
- `CacheKey`: struct of (`content_hash: u64`, `function_id`, `params_hash: u64`); the disk layer names entries by a blake3 hash of the bincode-encoded key
- `CacheEntry`: { code, source_map, deps, created_at, version }
- Memory: `DashMap<CacheKey, CacheEntry>` — sharded concurrent map
- Disk: `bincode` entries in pack files under `node_modules/.pledge-cache/`, each with a keyed blake3 MAC; a pack that fails the check is a cache miss
- `FunctionCache::new(dir, persist)` — controls disk persistence (`BuildEngine` uses `FunctionCache::open`). Only the legacy engine keeps transforms here; the default engine keeps them in the task system's `CasBackend` (`crates/task-system/src/backend.rs`), in the same directory

### Optimizer (`crates/optimizer/src/lib.rs`)
- **Reachability**: BFS from entry modules, mark all reachable
- **Side effects**: `package.json` `sideEffects` plus an AST check of each JS module (`side_effects.rs`)
- **Chunk types**: Entry, Vendor (node_modules), Shared (2+ entries), and manual chunks. The chunks behind `import()` are planned by `BuildEngine::async_chunks()`
- **Export-demand shake**: reachable modules whose imports are all dead are recorded in a stub registry (`EmitChunk.stubbed`); emit writes empty `__pp.def` stubs for them so `__pp.req` never throws, then removes each stub record no chunk names any more
- **Module wrapping**: emit lowers each module (or each scope-hoisted tree) into `__pp.def`/`__pp.req` records in the `__pp` runtime — no raw ESM specifiers survive into output

### Scope Hoisting (`crates/core/src/hoist.rs`, `BuildEngine::plan_hoisting` in `engine.rs`)
- On by default: `build.scopeHoist` (`BuildConfig.scope_hoist`, default `true`); `false` gives every module its own record. Production chunk emit only (`render_chunk_with`)
- **Planning** (`plan_hoisting`): per chunk, a JS module folds into its importer when `hoist::analyze` finds no blocker, it is no entry point, no `import()` target and no tree-shaken stub, and every importer is a JS module of the same chunk that imports it only through static `import` / `export … from` under the same Node interop, with all of them in one tree. Entry points, `import()` targets, CommonJS, `export *`, namespace imports, top-level `await` and `eval` keep their own record. A fold that would change ESM evaluation order (a fresh import after a folded body, an async import in the tree) or close an import cycle inside a tree is undone
- **Combining** (`hoist::combine`): each tree becomes one ES module text, which the normal lowering (`bundle::lower_module_with`) turns into one `__pp.def` record. Top-level bindings of folded members get fresh names no member uses (short names `a`, `b`, … in minified production builds unless `optimize.keepNames`; `name$N` otherwise); imports of folded members become direct references to the exporter's binding (same variable, so live bindings hold); other imports are regenerated with encoded specifiers (`\0pp:<key>` / `\0ppx:<spec>`) and deduplicated, so a record many members import is bound once
- **Dead exports**: `Member.keep` (from the optimizer's export demand, `export_demand.keep_set`) lists the exports still read; a folded member drops declarations only dead exports need
- **Pure stubs**: `Member.pure` holds keys of tree-shaken stub records; an import of one that binds nothing still read, or an unread re-export of one, is dropped
- Chunks still link through the `__pp` registry; CommonJS modules stay records. `hoist::segment_maps` keeps per-member source maps accurate
- When `combine` refuses a tree, its modules are emitted as plain records

### Dev Server (`crates/dev-server/src/lib.rs`)
- **Axum** router: `/` → index.html, `/__pledge_hmr` → WebSocket, `/__pledge_hmr_client.js` → HMR client, `/__pledge_error` → error overlay, `/{*path}` → `app_route_handler` (modules and app routes); each `proxy[].path` prefix is its own route
- **On-demand transform**: a module is transformed when the browser asks for it; `dev_cache.rs` keeps results on disk between runs
- **Import rewriting** (`imports.rs`): every specifier becomes the address of the file it resolves to, found by the build's resolver (aliases, tsconfig paths, workspace packages)
- **Extension fallback**: a request for `/src/utils.js` or `/src/utils` finds `utils.ts` on disk
- **Import map**: lists the installed packages, for inline scripts and code a tool adds to the page
- **HTTPS support**: TLS via rustls + tokio-rustls (config: `https: { cert, key }`, or `--https`; a self-signed certificate is made when the files do not exist)
- **HMR**: native watcher (`watcher.rs`, `notify` fallback) → 100 ms debounce → WebSocket push to clients
- **CSS HMR**: a changed stylesheet replaces its `<style>` or `<link>` in place
- **Error overlay**: Transform errors sent via WebSocket with the file, line and column
- **Runtime error overlay**: `window.addEventListener('error')` and `window.addEventListener('unhandledrejection')` catch runtime browser errors and display them in the overlay with stack traces
- **Auto-open browser**: `open: true` config auto-opens default browser on dev server start via `opener` crate (cross-platform, handles WSL/sandboxed macOS)
- **Dev server proxy**: All HTTP methods proxied via reqwest
- **WebSocket proxy**: `ws: true` on proxy config enables bidirectional WS proxying
- **Source maps**: `sourceMappingURL` comments appended to dev server responses
- **React Fast Refresh**: modules that export only components register with `react-refresh/runtime` (served at `/__pledge_refresh_runtime.js`; boundaries from `crates/core/src/refresh.rs`), when the PledgeJS contract asks for it or the project has `react-refresh` and `react-dom` installed
- **Web Workers**: `new Worker(new URL(...))` patterns + `?worker`/`?sharedworker` import suffixes transformed for dev. Browsers refuse workers from another origin, so they do not start when `base` is a CDN address
- **Dynamic imports**: Oxc AST `ImportExpression` visitor for accurate detection
- **Network URL display**: when bound to a non-loopback address, the network IP is shown alongside the localhost URL via `local-ip-address` crate

### WASM Plugin Host (`crates/wasm-plugin-host/src/lib.rs`)
- **Wasmtime 48** engine loads `.wasm` plugin files (WASM Component Model, WIT contract `wit/world.wit` at v0.1.3)
- 10 hooks: `resolve-id`, `load`, `transform`, `transform-index-html`, `render-chunk`, `handle-hot-update`, `build-start`, `build-end`, `generate-bundle`, `configure-server`
- WIT contract: 16 record types; every hook output record except `hot-update-output` carries a `cache-key`
- Sandbox: restricted WASI context (no network, empty env and args, discarded stdio; filesystem only through preopens approved in the plugin's signed sidecar). Defaults: 10M fuel per hook call, 128 MB linear memory (`WasmLimits`)
- `WasmPluginHostBridge` — thread-safe wrapper (one `Mutex`)
- Not wired into `pledgepack build`: no other workspace crate depends on `pledgepack-wasm-plugin-host`. `wire_plugin_transform()` builds a closure for a `BuildEngine::wire_plugin_transform()` that does not exist in `crates/core`
- Plugin ordering: `enforce: "pre"|"post"` for both WASM and JS plugins
- Host imports: `get-config`, `emit-file`, `resolve-import` (STATUS.md: no `resolve-import` resolver is installed, so plugins see "unresolved")
- Plugin signing verification: `PluginSigningVerifier` validates plugin signatures (G12.35)
- Capability audit: `CapabilityAuditor` with approval/denial logic for plugin capabilities (G12.36)

### JS Plugin Host (`crates/js-plugin-host/src/lib.rs`)
- **Vite-compatible hooks**: `resolveId`, `load`, `transform`, `transformIndexHtml`, `renderChunk`, `handleHotUpdate`, `configureServer`, `buildStart`, `buildEnd`, `generateBundle`
- **Embedded JS runtime**: **QuickJS** (rquickjs 0.15.0)
- **Console support**: `console.log()` injected for plugin debugging; the plugin realm exposes only the ECMAScript intrinsics plus `console`
- **Plugin parsing**: Scans JS/TS source for hook definitions, evaluates source in JS context
- **Hook execution**: `transform()` hook calls JS function and parses JSON result
- **Build lifecycle**: `buildStart()` / `buildEnd()` / `generateBundle()` called during build
- **Content-addressed transform caching**: `BuildEngine::plugin_transform_cache: HashMap<[u8; 32], …>` in `crates/core/src/engine.rs`, keyed by blake3 of (plugin fingerprint, module id, code)
- **Build integration**: with the CLI feature `js-plugins` (not in the default build; without it a build with configured `plugins` fails), the CLI creates a `JsPluginHost` and passes it to the engine through the `PluginHooks` trait (`crates/core/src/plugin_hooks.rs`)

### Plugin System Security (`crates/core/src/plugin_system.rs`)
- **Plugin signing** (G12.35): `PluginSignature` + `PluginSigningVerifier` — verifies plugin signatures before execution
- **Capability audit** (G12.36): `PluginCapability` + `CapabilityAuditor` — audits plugin capabilities with approval/denial logic

### Test Runner (`crates/js-plugin-host/src/test_runner.rs`)
Built only with the `test-runner` feature (CLI feature `extras`).
- **Vitest-compatible API**: `describe`, `it`, `test`, `expect` with matchers (`toBe`, `toEqual`, `toBeTruthy`, `toContain`, `toHaveLength`, `toThrow`, `not` inverse matchers)
- **Lifecycle hooks**: `beforeAll`, `beforeEach`, `afterEach`, `afterAll`
- **Embedded JS runtime**: Tests run in **QuickJS** with `console.log` and `require()` shim
- **Test bundling** (`test_bundle.rs`): each test file is bundled with the project modules it imports — imports are resolved through the build resolver (aliases, tsconfig paths, `node_modules`, extensions), transformed by the same Oxc pipeline, and wrapped in a CommonJS-style registry. `vitest`/`@jest/globals` resolve to the harness globals; Node built-ins resolve to an empty object; unresolved imports throw only when executed. `test.setupFiles` are bundled the same way.
- **Mock support**: `vi.fn()` (wraps the implementation; `mock.calls` is not recorded), `vi.stubGlobal()`. `vi.mock()` is a no-op and `vi.spyOn()` returns the original method
- **Snapshot testing**: `toMatchSnapshot()` and `toMatchInlineSnapshot()` with `SnapshotStore` for `.snap` file persistence, auto-update mode, and mismatch error reporting
- **Coverage reporting**: `CoverageReport` has text, JSON, HTML and LCOV formatters, but test code is not instrumented and the CLI only prints a coverage header
- **Test setup files**: `test.setupFiles` config for running setup code before each test file
- **Test environments**: `test.environment` config — `node` (default), `jsdom` (DOM shims: document, window, navigator, location, customElements, MutationObserver, getComputedStyle), `happy-dom` (lighter DOM shims)
- **Globals mode**: `test.globals: true` to run tests with global `describe`, `it`, `test`, `expect` without imports
- **Test isolation**: each test file runs in a new QuickJS runtime. `test.isolation` (`file`/`pool`/`none`) is accepted by the config but the runner does not read it
- **UI mode**: `pledgepack test --ui` generates HTML report with pass/fail/skip summary, per-test status, error details, and serves it at `localhost:5174` with auto-browser-open
- **Config integration**: `run_test_file_with_config()` accepts `TestConfig` for full configuration support

### Environment Variables (`crates/core/src/env.rs`)
- **File loading**: `.env` → `.env.local` → `.env.[mode]` → `.env.[mode].local` → process environment (highest precedence last)
- **Never shipped**: `INTERNAL_ENV_DENYLIST` (signing keys, the dev token, trusted keys) stays out of browser code even with a matching prefix
- **Variable expansion**: `${VAR}` syntax for referencing other env vars
- **Injection**: `import.meta.env.PLEDGE_*` becomes its value in the syntax tree; `import.meta.env` as a whole has every public value; `%PLEDGE_X%` in a page is filled in, escaped
- **Built-in vars**: `PLEDGE_DEV`, `PLEDGE_PROD`, `PLEDGE_MODE`, `MODE`, `DEV`, `PROD`, `SSR`, `BASE_URL`
- **Types**: `pledge-env.d.ts` refers to `pledgepack/client` (`client.d.ts`: assets, `?raw`, CSS Modules, `import.meta.glob`, `import.meta.hot`) when the package is installed
- **Type generation**: `generate_dts()` produces `pledge-env.d.ts` with typed `ImportMetaEnv` interface

### HTML Processing (`crates/core/src/html.rs`, `html_files.rs`, `html_doc.rs`)
- **Pages**: `html::pages()` lists the pages of a build: `htmlEntry`, or the `.html` files next to `index.html` and in `src/`. `unbuilt_pages()` finds pages elsewhere, and the build warns about them
- **Entries**: `adopt_entries()` takes the module scripts of the pages as entry points; a module script written in the page is built like a file
- **Emit** (`BuildEngine`): replaces the entry scripts with the hashed ones, adds CSS `<link>` and `modulepreload` tags, fills in `%NAME%`, and hashes the files the page names
- **Default page**: a build without a page writes one with a `<div id="root">`; `generate_default_html()` in `html.rs` is what `pledgepack init` writes
- The build does not minify HTML

### Source Maps (`crates/core/src/transform/utils.rs`)
- **V3 format**: Source maps with `sourcesContent` for debugging
- **Dev**: inline in each served module
- **Production**: written only when the config sets `sourceMaps`. `build.sourceMapMode` is `external`, `hidden`, `inline` or `nosources`

### Dependency Pre-Bundling (`crates/core/src/dep_bundler.rs`)

> Dev-server only — production builds resolve `node_modules` through the
> normal resolver + optimizer pipeline. `DepBundler::pre_bundle` runs at
> server startup.

- **Scanning**: follows the imports of the entries and pages and collects the bare ones. An import the scan did not see is bundled when it is first asked for (`dependency()`)
- **CJS → ESM**: CommonJS packages are bundled into ES modules that share one registry
- **ES packages**: served from their own files
- **Resolution**: the shared resolver (`exports`, `browser`, `module`, `main`)
- **Output**: `node_modules/.pledge-deps/`

### Parallel Transforms (`crates/core/src/engine.rs`)
- **Rayon**: modules are transformed on a pool of `build.parallel` threads (default: the CPU count, at most 16)
- **Errors**: the first error fails the build

### Compression (`crates/core/src/compression.rs`)
- **Gzip**: gzip via `flate2` — `.gz` files for JS, MJS, CSS, HTML, JSON, SVG, WASM
- **Brotli**: Brotli via the `brotli` crate — `.br` files generated alongside gzip
- **Stats**: File count, original/compressed sizes, compression ratios

### Node.js Built-ins (`crates/core/src/polyfills.rs`)
- `is_node_builtin()` recognises built-in names, with and without `node:`
- In a browser build a built-in resolves through the importer's package.json `browser` map or an installed npm package of that name; otherwise the import stays external
- The file also holds minimal polyfills for 20 modules (`node_polyfills()`), but nothing inserts them: `nodePolyfills` is accepted by the config and not read

### Define / Compile-Time Constants (`crates/core/src/transform/env.rs`)
- **Constant replacement**: Replace identifiers with literal values at build time
- **Type inference**: Automatically wraps strings, preserves numbers/booleans
- **Config**: `define: { 'process.env.NODE_ID': '"production"' }`

### import.meta.glob (`crates/core/src/transform/glob.rs`)
- **Glob-based file imports**: `import.meta.glob('./pages/*.tsx')` expanded at transform time
- **Lazy mode**: Default — returns object mapping paths to `() => import('./pages/Home.tsx')` dynamic import functions
- **Eager mode**: `{ eager: true }` — returns object mapping paths to directly imported modules
- **Query support**: `?raw` query returns file content as string, `import` filter for import-only
- **Recursive wildcards**: `**` for recursive directory matching (e.g., `./components/**/*.tsx`)
- **Path keys**: Object keys are the matched file paths relative to the importing module

### Library Mode (`crates/core/src/config.rs`)
- Not implemented. The config accepts `library` and `outputFormat` (`esm`, `cjs`, `iife`), but the build does not read them

### Build Profiling (`crates/core/src/pipeline.rs`)
- **Per-phase timing**: Parse + Transform, Optimize, Emit phases timed individually
- **Total build time**: End-to-end build duration reported
- **Enable**: `pledgepack build --profile` or `profile: true` in config

### Edge Output (`crates/core/src/edge.rs`)
- **Cloudflare Workers**: module Worker (`export default { fetch }`) + `wrangler.toml`
- **Vercel Edge**: Edge function format with `config.runtime = 'edge'` + `vercel.json`
- **Deno Deploy**: `Deno.serve()` format + `deno.json`

### Build Analyzer (`crates/core/src/analyzer.rs`)
- **Per-module**: Original + transformed sizes, dependencies, module kind
- **Chunks**: Modules grouped by directory with size summaries
- **Duplicates**: Same module name in different paths flagged
- **HTML report**: `pledgepack analyze` serves interactive HTML at `localhost:4200`; `--out` writes a file instead, `--manifest` analyzes an existing build

### CSS Features (`crates/core/src/css_features.rs`)
- **Container queries polyfill**: `polyfill_container_queries()`, development only
- **CSS source maps**: `generate_css_source_map()` maps output to the original `.scss`/`.css`
- `parse_layers()`, `extract_critical_css()` and `inline_critical_css()` exist, but the build does not call them

### CSS-in-JS (`crates/core/src/css_in_js.rs`)
- **Compile-time extraction**: styled-components, emotion, vanilla-extract patterns
- **JS object to CSS**: `js_object_to_css()` converts JS style objects to CSS declarations
- **Template literal extraction**: Parses tagged template literals for CSS content

### Tailwind v4 (`crates/core/src/tailwind_v4.rs`)
- **Directive support**: `process_tailwind_v4()` handles `@theme`, `@utility`, `@variant` in Rust (it does not use Tailwind's Oxide engine)
- **Theme detection**: `TailwindV4Theme::from_css()` reads the `@theme` block of each sheet
- **Limits**: only classes from the sheet's own theme are generated. For Tailwind's own utilities compile the CSS with Tailwind and point `css.precompiledDir` at the result

### Asset Pipeline (`crates/core/src/asset_pipeline.rs`)
- **MDX compilation**: `compile_mdx()` — Markdown + JSX with frontmatter extraction
- **GraphQL loading**: `parse_graphql()` + `graphql_to_module()` with TypeScript type generation
- **YAML/CSV/TSV imports**: Typed named exports from data files
- **Audio/video assets**: URL exports with metadata
- **PDF assets**: Inline base64 support
- `select_image_format()`, `generate_picture_element()` and `AssetManifest` exist, but the build does not use them. Imported and page-named files are hashed and copied by `asset_emit.rs`

### Plugin System (`crates/core/src/plugin_system.rs`)
- **Plugin signing** (G12.35): `PluginSignature` + `PluginSigningVerifier` for signature verification
- **Capability audit** (G12.36): `PluginCapability` + `CapabilityAuditor` with approval/denial logic
- **Not used by the build or dev server**: `PluginHotReloader`, `SandboxedFs`, `PluginDependencyResolver`, `LifecycleHookRegistry`, `execute_parallel_transforms()`, `SourceError`/`SuggestedFix`

### Ecosystem & Extensibility (`crates/core/src/ecosystem.rs`)
- **Plugin presets** (#94): `builtin_presets()` returns 2 built-in presets (react, tailwind); `apply_presets()` merges plugin lists and config defaults; community presets via `pledgepack-preset-*` npm packages
- **Custom transformer pipeline** (#97): `build_pipeline()` constructs ordered transform steps with custom insertion; `TransformStep` tracks built-in vs custom steps; `replaceDefault` flag for full pipeline replacement. The build does not read `transformPipeline`
- **Workspace-aware resolution** (#98): `detect_workspace()` auto-detects npm/pnpm/yarn workspaces from package.json, pnpm-workspace.yaml, or lerna.json; `resolve_workspace_import()` resolves bare specifiers to local packages via exports/module/main fields
- **Cross-package HMR** (#99): `HmrDependencyMap` maps files↔packages; `build_hmr_map()` scans workspace source files; `compute_hmr_set()` computes HMR propagation set including reverse dependencies. The dev server does not use them
- **Shared build cache** (#100): `resolve_shared_cache_dir()` returns workspace root `.pledge/cache/` for cross-package cache sharing

### Service Worker (`crates/core/src/service_worker.rs`)
- **Service worker generation**: Precaching strategies (cache-first, network-first, stale-while-revalidate)
- **Per-route caching** (#113): `sw: { caching: [{ pattern: '/api/*', strategy: 'network-first' }] }` config generates `sw.js`
- `generate_manifest()` (web app manifest) and `generate_pwa_tags()` exist, but the build does not call them

### Advanced Features (`crates/core/src/advanced.rs`)
- **Environment-Specific Builds** (#117): `--env staging` loads `.env.staging`, injects `process.env.*` defines
- **Post-Build Hooks** (#118): Sitemap generation, HTML meta tag injection (viewport, description, charset); PledgeJS framework mode only
- **Conditional Exports** (#119): Custom `package.json` exports conditions via `exports: { conditions: [...] }` config
- **Build Concurrency** (#120): `build: { parallel: N }` config; without it the CPU count, capped at 16

### Migration Tooling (`crates/core/src/migrate.rs`)
- **Config migration**: `migrate_config()` from Vite/webpack/CRA/Next.js to `pledge.config.ts`
- **Static evaluation**: source configs are parsed with Oxc and folded to JSON (`js_config.rs`) — never executed. Values that need a runtime (`path.resolve`, function calls) are kept as `$call`/`$expr` markers and produce explicit warnings in the migration output.
- **Field mapping**: entry, `base`, `define`/`DefinePlugin`, aliases, `server.port`/`open`/`https`/`proxy`, `build.outDir`/`sourcemaps`, `HtmlWebpackPlugin`/`MiniCssExtractPlugin` → html/CSS extraction equivalents; `render_config_ts()` renders the result as `pledge.config.ts`
- **Framework detection**: framework plugins in the source config (e.g. `@vitejs/plugin-react`) set the `framework` field
- **Dry run**: `--dry-run` flag shows what would be migrated without writing files

### Incremental Build Graph (`crates/core/src/module_graph.rs`)
- **Content-hash change detection**: Only rebuild changed modules and transitive dependents
- **Persistent serialization**: `SerializableModuleGraph` saves/loads via bincode to `module_graph.bin` (legacy engine only, `PLEDGE_LEGACY_ENGINE`)

### Remote Cache (`crates/cache/src/remote.rs`)
- **S3/GCS/HTTP backends**: `RemoteCache` with automatic fallback
- **3-tier cache**: Memory → disk → remote, attached to the task engine and to the legacy engine
- Entries are signed with Ed25519 (`PLEDGE_CACHE_SIGN_KEY`), and unsigned or untrusted ones are refused by default
- Compiled only with the cache feature `remote` (CLI feature `remote-cache`)

### Git Cache Invalidation (`crates/cache/src/git_cache.rs`)
- **Git tree hashes**: `GitCacheInvalidator` uses `git ls-files` and `git rev-parse HEAD^{tree}`
- Used only by the legacy engine (`PLEDGE_LEGACY_ENGINE`)

### Dev Server Optimizations (`crates/dev-server/src/`)
- **Native file watcher** (`watcher.rs`): Platform-specific inotify/FSEvents/ReadDirectoryChangesW
- **Persistent transform cache** (`dev_cache.rs`): transforms are reused by the next `pledgepack dev`
- **HMR diffs** (`hmr_diff.rs`): line diff of small changes via the `similar` crate, sent with the update; the client does not use it
- **Middleware chain** (`middleware.rs`): fixed response headers from `devServer.middleware`
- **fs_guard / origin_guard**: dev-server file-serving security — deny-lists, symlink and 8.3-shortname tricks, and Origin header checks against DNS-rebinding

### Observability & Monitoring (#101–#105)
- **Bundle size budget CI** (`crates/core/src/budgets.rs`): `pledgepack build --check-budgets` flag verifies total bundle size, per-chunk size, chunk count, and per-entry budgets. Exits non-zero on violations. Emits GitHub Actions `::error` annotations when `GITHUB_ACTIONS` env is set.
- **Performance regression detection** (`crates/core/src/bench.rs`): `pledgepack bench --baseline <ref>` compares the median of 5 production builds against the stored result for `<ref>` and prints a regression report. `--threshold` sets the regression percentage (default 10%). Every run records its median in `.pledge/bench.json` under the current short git commit hash.
- **Module dependency graph** (`crates/core/src/analyzer.rs`): `pledgepack analyze --graph` generates force-directed graph HTML drawn on a canvas. Circular dependencies detected via DFS and highlighted in red. Legend distinguishes entry, CSS, module, and circular nodes.
- **Build event webhooks** (`crates/core/src/webhooks.rs`): `webhooks: { onBuild: URL, onError: URL }` config sends a POST request to `onBuild` after a successful build (`onError` is accepted, but nothing sends to it). Auto-detects Slack and Discord webhook URL formats and generates appropriate message payloads. Custom headers supported via `webhooks.headers`.

### Internationalization & Accessibility (#106–#109)
- **i18n-aware bundling** (`crates/core/src/i18n.rs`, core feature `i18n`, enabled by the CLI feature `extras`): `i18n: { locales: [...], defaultLocale: 'en', messagePattern: './messages.${locale}.json' }` config enables locale-based bundle splitting. Transforms `${locale}` import patterns into runtime locale detection shims (`navigator.language`, falling back to `defaultLocale`).
- **RTL CSS** (`crates/core/src/rtl.rs`): `generate_rtl_css()` rewrites physical properties (`margin-left`) to logical ones (`margin-inline-start`), scoped with `[dir="rtl"]`. The build does not call it, so `css: { rtl: 'auto' }` is accepted and writes nothing.
- **Accessibility linting** (`crates/core/src/a11y.rs`): `a11y: { enabled: true, failOnError: true }` config checks HTML output for missing `alt` attributes on images, missing ARIA labels on interactive elements, insufficient color contrast, missing `<html lang>`, missing `<title>`, and form inputs without labels. Exits non-zero when `failOnError` is true and errors are found.
- **Build-time string obfuscation** (`crates/core/src/encrypt.rs`): `encrypt: { keys: ['API_KEY'], key: '<hex>' }` config XOR-obfuscates the configured string values and base64-encodes them. Injects a runtime `__pledge_decrypt()` shim. The key ships in the same bundle, so this is obfuscation, not encryption: it does not keep secrets.

### Advanced CSS, Security & Performance (#66–#84)
- **Advanced CSS** (`crates/core/src/css_advanced.rs`): CSS Modules `composes` is handled by Lightning CSS in `transform/css.rs` (#66). Automatic dark mode CSS generation from `prefers-color-scheme` or custom property inversion (#67). CSS custom property optimization — inline static vars, remove unused, minify names in production, with `css.optimizeCustomProperties` (#68). Scoped CSS for React with `data-v-xxxxx` attribute selectors (#69). CSS nesting polyfill, development only (#70). At emit, duplicate rules are dropped, and `css.removeUnusedSelectors` removes selectors the output does not use.
- **Performance** (`crates/core/src/performance.rs`): `detect_routes()` and the optimizer's `split_by_routes()` (#71) and `generate_prefetch_tags()` (#72) exist, but the build does not call them; `<link rel="modulepreload">` tags come from the emitter (`build.modulePreload`, `build.preloadStrategy`). CSS-in-JS runtime tree shaking — `strip_css_in_js_runtime()` removes styled-components/emotion/vanilla-extract runtime imports after static extraction (#73). WASM streaming compilation — `generate_wasm_streaming_code()` outputs `WebAssembly.instantiateStreaming()` with fallback (#74). Precompute module hash at transform time — `TransformOutput.content_hash` field (#75).
- **Security** (`crates/core/src/security.rs`): Subresource Integrity (SRI) — `inject_sri_into_html_based()` adds SHA-384 `integrity` attributes to script/link tags, on by default (#81). Content Security Policy — `CspGenerator` analyzes the HTML and writes the policy to `_headers` and a `<meta>` tag when `security.csp` is `auto` or `strict-dynamic` (#82). Dependency vulnerability scanning — `scan_vulnerabilities()` checks dependencies against OSV.dev (results cached), integrated in `pledgepack doctor` (#83). License compliance — `scan_licenses()` reads node_modules package.json license fields, `check_license_compliance()` validates against whitelist/blacklist, integrated in `pledgepack doctor` (#84).

### Task System Advanced Features (`crates/task-system/`, `crates/task-system-macros/`)
- **Zig hashing flag** (G2.14): `#[task]` macro emits a `__<NAME>_USE_ZIG_HASH` const; nothing reads it yet. `TaskId` is a 128-bit blake3 hash.
- **Generic task support** (G2.15): `#[task]` macro supports generic functions.
- **Trait method tasks** (G2.16): `#[task]` macro supports trait method implementations — `self`/`Receiver` parameters handled correctly, excluded from task inputs.
- **Custom environment plugins** (G5.12): `EnvironmentPlugin` and `EnvironmentPluginRegistry` in `crates/task-system/src/environment.rs` — pluggable environment detection; nothing registers a plugin yet.
- **Asset pipeline enhancements**: Font subsetting in `fonts.rs`, enabled via `build.fontSubsetting` (#76). SVG sprite `?sprite` suffix in `transform_asset()` (#77). Video poster frame extraction in `transform_video_asset()` — exports `poster` URL (#78). Responsive image srcset via `image.responsiveWidths` (#79). Asset inlining threshold via `build.assetsInlineLimit` (#80).

### Other Core Modules (`crates/core/src/`)
- **Scope hoisting** (`hoist.rs`): see "Scope Hoisting" above.
- **Syntax lowering helpers** (`runtime_helpers/`, ROADMAP-2 goal 128): when `build.target` (or browserslist) is older than the syntax a module uses, Oxc lowers it into calls to `@oxc-project/runtime/helpers/<name>`; the emitter registers embedded copies of every helper a chunk references (and their dependencies) as modules under that specifier.
- **Syntax check** (`syntax_level.rs`, goals 120/128): parses emitted code and reports syntax the target engines lack — an independent check that lowering happened.
- **CONTRACT-V3 client chunks** (`client_v3.rs`): chunk planning for policy entries (`runtime`, `route`, `island`) and dynamic imports of v3 client builds.
- **Build policy** (`policy.rs`, `policy_graph.rs`): the PledgeJS build policy and build diagnostics (CONTRACT §3–§4, CONTRACT-V3 §2), and the static import-graph checks it drives (capabilities, client secret leaks, server/client boundary).
- **Bundle report** (`bundle_report.rs`, goal 192): bundle analysis read from `__pledge_ps_manifest.json` and the chunk files next to it.
- **Export check** (`export_check.rs`): a static `import { x } from './mod'` whose name the target does not export fails the build instead of yielding `undefined`.
- **Diagnostics** (`diagnostics.rs`): turns Oxc parser errors into readable source diagnostics.
- **Source map composition** (`sourcemap_compose.rs`): composes a plugin `transform` map with the built-in transform's map.
- **Chrome trace profiling** (`profile.rs`, goal 147): `--profile=<file>` records build phases as Chrome trace events.
- **Files named by pages and CSS** (`html_files.rs`, `css_urls.rs`, `asset_emit.rs`): finds the files a page or stylesheet names and writes them under `assets/` with a hash.
- **Import scan** (`import_scan.rs`): finds and rewrites import specifiers with the parser; used by the dev server and the engine.
- **HTML injection** (`html_doc.rs`): structural helpers so injected tags land inside `<head>`/`<html>` (CONTRACT §6).
- **Plugin lockfile** (`plugin_lock.rs`, goal 184): `pledge plugin lock` writes `pledge-plugins.lock` (sha256 of each plugin and its `.sig.json`); when it exists, the build refuses unlisted or changed plugins.
- **Transparency log** (`transparency.rs`, goal 175): inclusion checks for release artifacts' Sigstore bundles.
- **ESTree** (`estree.rs`): Oxc AST → ESTree JSON for plugins.
- **AST pool** (`ast_pool.rs`): parse-once cache of pre-transform programs.
- Smaller helpers: `config_validate.rs`, `detect.rs` (`detect_project`), `router.rs` (app-directory routes), `type_check.rs` (`--type-check`), `mime.rs`, `term.rs`, `svg.rs`, `postcss.rs` (Tailwind config parsing), `plugin_docs.rs`, `plugin_registry.rs`, `plugin_template.rs`.
- `paths.rs` and `plugin_schema.rs` exist in the directory but are not declared in `lib.rs`, so they are not compiled.

---

# Build System

## `pledgepack build` Pipeline

```
1. Load config (pledge.config.ts → pledge.json → defaults; legacy pledge.config.js,
   pledge.config.mjs, pledge.config.json and .pledge.json still load with a
   deprecation warning)
2. Entry points: `entry`, the module scripts of index.html, or an app/ folder
3. Load JS plugins (feature `js-plugins`) and call buildStart
4. With a v2 policy (`--policy`) the CONTRACT-V3 build runs here
   (crates/cli/src/contract_v3.rs) and the steps below do not apply
5. BuildEngine::build()
   ├── BFS from the entry points, level by level:
   │   ├── Read the files of the level in one batch (Zig, via C ABI)
   │   ├── Scan imports, resolve them (Resolver) and hash contents (blake3)
   │   └── Add the edges to the graph → next level
   ├── Transform the modules as tasks (task graph: memory → disk → remote):
   │   see "Transform Pipeline" above
   ├── `enforce: 'post'` plugin transforms on the compiled code
   ├── Check that every static import names an export of its target
   │   (error in production, warning in development)
   └── Return BuildResult { modules_built, modules_cached, duration_ms }
6. Type check (with --type-check)
7. Run Optimizer
   ├── Tree shake (remove unreachable modules and unused exports)
   ├── Split chunks (entry / vendor / shared, manual chunks)
   └── Plan async chunks for import() (BuildEngine::async_chunks)
8. Emit to .pledge/
   ├── Empty the output folder and copy the public folder
   ├── Scope-hoist each chunk (build.scopeHoist, default on): fold ES modules
   │   into one record per tree (crates/core/src/hoist.rs)
   ├── Lower each module's ESM into `__pp.def`/`__pp.req` records and wrap
   │   chunks in the `__pp` runtime (crates/core/src/bundle.rs) — dynamic
   │   `import()` resolves via `__pp.dyn` + `__pp_manifest.js`
   ├── Trim the runtime to the helpers some chunk calls (trim_runtime) and
   │   drop tree-shaken stub records no chunk names
   ├── renderChunk plugin hooks
   ├── Write each chunk as a content-hashed .js file, with a per-chunk source
   │   map when `sourceMaps` is set, and its CSS
   ├── Generate manifest.json (chunk-id keyed entry-to-file mapping)
   ├── Subset fonts (if build.fontSubsetting)
   ├── Write every HTML page (hashed references, transformIndexHtml hooks)
   └── Scan emitted output for secrets (security.secretScan, on by default —
       recognized credentials fail the build)
9. Post-build steps, in this order:
   ├── Generate pledge-env.d.ts (if envDts enabled)
   ├── Write __pledge_router.js (if the project has an app folder)
   ├── generateBundle and buildEnd plugin hooks
   ├── Generate edge bundle (if edgeTarget configured)
   ├── Compress output (gzip .gz + brotli .br files, if configured)
   ├── Send the build webhook (#105) — if webhooks.onBuild configured
   ├── Check bundle size budgets (#102) — if --check-budgets flag or budgets.enabled
   ├── Lint HTML for accessibility (#108) — if a11y.enabled
   ├── Sitemap and meta tags (#118) — PledgeJS framework mode only
   ├── Generate sw.js (#113) — if sw.caching configured
   ├── Inject SRI hashes (#81) — security.sri, on by default
   ├── Write the CSP (#82) — if security.csp is "auto" or "strict-dynamic"
   ├── Scan the output for secrets again
   └── Write .pledge-manifest.json (file hashes; signed with
       PLEDGE_DIST_SIGN_KEY)
```

## Transform Optimizations Pipeline

During the transforms of step 5, after the Oxc transform, `BuildEngine` applies:

```
1. i18n import transform (#106) — crate::i18n::transform_i18n_imports(): ${locale} patterns replaced with runtime locale detection shims (core feature `i18n`)
2. String obfuscation (#109) — crate::encrypt::encrypt_strings(): configured string values XOR + base64, runtime decrypt shim injected
```

`.wasm` modules go through `transform/assets.rs:transform_wasm()`.
Dead-code elimination and constant folding in production come from the Oxc
minifier, and cross-module hoisting is `hoist.rs` (see Scope Hoisting).

## CSS Processing Pipeline

```
1. Sass — `.scss`/`.sass` are compiled first (feature `sass`)
2. @import — local and package stylesheets are inlined
3. One of: Tailwind v4 (@theme, @utility, @variant), the project's PostCSS config,
   or the built-in @tailwind / @apply expansion
4. Lightning CSS — nesting, prefixes for the browserslist targets, minification
   in production, and CSS Modules class names (with `composes`)
5. Development only — container query and nesting polyfills
6. Dark mode CSS (#67) — generate_dark_mode_css(), per css.darkMode
7. Custom property optimization (#68) — optimize_custom_properties(), production,
   with css.optimizeCustomProperties
8. Scoped CSS for React (#69) — scope_css_with_attribute(), with css.scoped: 'attribute'
9. CSS source maps — generate_css_source_map()
10. At emit — dedupe_css_rules(), and remove_unused_selectors() with
    css.removeUnusedSelectors
```

CSS-in-JS (styled-components, emotion, vanilla-extract) is extracted in the JS
transform; strip_css_in_js_runtime() (#73) then removes the runtime import when
no dynamic styles are left.

## Asset Pipeline

```
MDX files        → compile_mdx() — Markdown + JSX with frontmatter
GraphQL files    → parse_graphql() + graphql_to_module() with TypeScript types
YAML/CSV/TSV     → transform_yaml() / transform_csv() / transform_tsv()
Images           → image_pipeline (feature `images`, with image.enabled): resize, WebP/JPEG,
                   srcset for image.responsiveWidths (#79), blur placeholder
                   Asset inlining (#80) — production, under build.assetsInlineLimit (4096)
Audio/Video      → transform_audio_asset() / transform_video_asset() with URL exports
                   Video poster (#78) — transform_video_asset() exports poster URL alongside src
PDF              → transform_pdf_asset() with inline base64 support
SVG              → optimize_svg() (production, with image.enabled) + ?sprite suffix (#77) for a <symbol> sprite
Fonts            → fonts::emit_fonts() (#76) for the files in fonts/, enabled via build.fontSubsetting
WASM             → transform_wasm() (#74) with WebAssembly.instantiateStreaming(); uses <name>.simd.wasm when that file exists
All assets       → asset_emit.rs writes them under assets/ with a content hash
Queries          → ?raw, ?url, ?inline, ?no-inline
```

## Plugin System

```
1. Plugin discovery — scan configured plugin paths
2. Plugin loading — JS plugins via QuickJS (rquickjs 0.15.0) in `pledgepack build`;
   WASM plugins via wasmtime 48 in `pledgepack-wasm-plugin-host` (not wired into the build)
3. Trust — signature and capability checks before a plugin runs; with a
   `pledge-plugins.lock` unlisted or changed plugins are refused
4. Sandboxing — `SandboxLimits` (memory, CPU time) on the QuickJS runtime
5. Hooks — called through the `PluginHooks` trait (crates/core/src/plugin_hooks.rs)
```

## WIT Plugin Contract — Design Decisions

> Contract `wit/world.wit` at v0.1.3 (additive from v0.1.0: `enforce` and host imports in v0.1.1, `render-chunk` in v0.1.2, `handle-hot-update` in v0.1.3)

The plugin ABI is the **one-way door**. Once plugins are written against this contract, breaking it nukes the ecosystem.

### Decision 1: WASM Component Model as First-Class, JS Shim as Second-Class

Two-tier plugin system. Pure WASM on day one starves the ecosystem — nobody writes WASM plugins for a bundler with no users. Pure JS kills the moat — you're Rolldown with worse adoption. Two tiers gives ecosystem access (JS shim) + a real moat (WASM path) + an upgrade ladder (JS → WASM for speed + cache).

Both tiers implement the same hook shapes. The JS shim translates Vite/Rollup plugin output to the WIT contract's types. A plugin author can start with JS (second-class) and port to WASM (first-class) without changing their hook logic.

### Decision 2: Mirror Vite/Rollup Hook Shapes

The WIT hooks mirror `resolveId`, `load`, `transform`, `transformIndexHtml`, `renderChunk`, `handleHotUpdate`, `buildStart`, `buildEnd`, `generateBundle`, `configureServer`. The JS shim must be a thin wrapper — if the WIT hooks differ significantly, the shim becomes a translation layer with semantic mismatches.

**Intentional differences:**
1. No `config`/`configResolved` hooks — config is resolved before plugins load
2. `configure-server` returns middleware source instead of receiving a server object — sandbox-friendly
3. `cache-key` in hook outputs (all except `hot-update-output`) — Vite/Rollup don't have this

### Decision 3: Cache Key in Every Hook Output

Every hook output record except `hot-update-output` includes `cache-key: string` (a hash of the inputs that affect the result), so the output can be cached as a task graph node.
- **WASM plugins:** Fine-grained caching. The plugin knows its inputs and computes a precise cache key.
- **JS plugins:** The JS host does not return a cache key. `BuildEngine` caches JS `transform` results itself, keyed by blake3 of (plugin fingerprint, module id, code).

The contract does not fix the hash format. `TaskId` in `crates/task-system` is a 128-bit blake3 hash.

### Decision 4: AST Access via Optional `ast-json` Field

The `transform` hook input includes `ast-json: option<string>`, always `none` so far. Forward compatible — when AST serialization is implemented, plugins that declare `needs-ast: true` will receive the AST. Plugins must handle `none` gracefully.

### Decision 5: v0.1.0 Freeze, Additive-Only Changes

v0.1.0 is frozen. Additive changes (new hooks, new optional fields) allowed in v0.1.x. Breaking changes require v1.

**Additive:** New hooks, new optional fields (`option<T>`), new flags in `hook-flags`.
**Breaking (requires v1):** Removing/renaming a hook, changing a field type, changing hook semantics, removing a field.

### Decision 6: No `config`/`configResolved` Hooks in v0.1.0

Plugins cannot read or modify PledgePack config in v0.1.0. Added in WIT v0.1.1: `get-config` host import added. Plugins can call `get-config()` to read resolved config JSON. Also added `emit-file()` and `resolve-import()` host imports.

### Decision 7: `configure-server` Returns Middleware Source

Instead of receiving a server object to mutate, `configure-server` returns `server-middleware` (source code). The WASM sandbox boundary prevents passing object references. The JS shim can pass the server object directly and translates the middleware registration into the return type.

### Decision 8: Lifecycle Hook Order Is Not Guaranteed

For `build-start`, `build-end` and `generate-bundle`, every plugin is called and the contract does not guarantee an order, so plugins must not depend on one. Both hosts today call them one plugin at a time, in load order.

### Hook Semantics Summary

| Hook | Semantics | Chain? | Cache |
|---|---|---|---|
| `resolve-id` | First non-null wins | No | Per-plugin, keyed by (source, importer, kind) |
| `load` | First non-null wins | No | Per-plugin, keyed by id |
| `transform` | Chain (each sees previous output) | Yes | Per-plugin, keyed by (code, id, ast-json) |
| `transform-index-html` | Chain | Yes | Per-plugin, keyed by (html, path) |
| `render-chunk` | Chain | Yes | `cache-key` in output |
| `handle-hot-update` | First non-null wins (dev only) | No | Not cached |
| `build-start` | All called | No | Not cached (side effects only) |
| `build-end` | All called | No | Not cached (side effects only) |
| `generate-bundle` | All called | No | Not cached (side effects only) |
| `configure-server` | All called | No | Not cached (dev mode only) |

### Resolved Open Questions

1. **Plugin ordering:** Added in WIT v0.1.1: `enforce: option<string>` in `plugin-metadata`. Both JS and WASM plugins support `enforce: "pre"|"post"`.
2. **Host imports:** Added in WIT v0.1.1: `get-config`, `emit-file`, `resolve-import`, provided to WASM plugins through the wasmtime linker. The JS host exposes no host imports (the plugin realm has only the ECMAScript intrinsics plus `console`).
3. **Error handling:** A trap becomes a hook error that names the plugin and, for fuel or memory exhaustion, the limit it hit (`hook_error()` in `crates/wasm-plugin-host/src/lib.rs`).
4. **Resource limits:** Defaults are 10M fuel per hook call and 128 MB linear memory (`WasmLimits`). `pledgepack plugin sign --wasi-limit KEY=VALUE` writes overrides into the plugin's sidecar; overrides can only tighten the defaults.
5. **Plugin discovery:** `plugins: [...]` in config lists JS plugins for `pledgepack build`. The WASM host has `load_plugins()`, but the build does not call it.

## Oxc Transform Details

### Source Type Detection
```rust
SourceType::from_path(path) →
  .tsx → SourceType::tsx()
  .ts  → SourceType::ts()
  .jsx → SourceType::jsx()
  .js  → SourceType::mjs()
```

### Transform Options
```rust
// crates/core/src/transform/js.rs
TransformOptions {
  jsx: {
    runtime: JsxRuntime::Automatic,
    development: !is_production,
    import_source: jsx_import_source(config), // "react"
  },
  typescript: {
    only_remove_type_imports: false,
  },
}
```

### JSX Runtime
- PledgePack uses the **automatic** runtime: `import { jsx } from "react/jsx-runtime"`
  (`react/jsx-dev-runtime` in development). React must be installed.
- The package can be another one: a `@jsxImportSource` comment in the file, then
  `jsxImportSource` in tsconfig.json (for example `pledgestack/html`). Browser
  sprout files use `react` unless the file has the comment.
- `.vue`, `.svelte` and `.astro` files fail with an "unsupported" error; there
  is no SFC compiler.

### PostCSS / Tailwind Processing
- `@tailwind base` → Tailwind CSS reset (box-sizing, margins, borders)
- `@tailwind components` → `.container` responsive class
- `@tailwind utilities` → Full utility CSS subset (display, flex, spacing, typography, etc.)
- `@apply` expansion → 80+ utility class mappings
- Processed before Lightning CSS parsing

### Web Workers (#111, #112)
- `new Worker(new URL('./worker.ts', import.meta.url))` → `new Worker('/src/worker.js')`
- `new SharedWorker(new URL(...))` patterns also supported
- `.worker.js` / `.worker.ts` extensions detected as `ModuleKind::Worker`
- `?worker` import suffix: `import MyWorker from './worker.ts?worker'` → `const MyWorker = function() { return new Worker('/src/worker.js'); }`
- `?sharedworker` import suffix: `import MyWorker from './worker.ts?sharedworker'` → `const MyWorker = function() { return new SharedWorker('/src/worker.js'); }`
- Resolver strips `?worker`/`?sharedworker` suffixes during module resolution
- `ModuleKind::SharedWorker` for shared worker modules

### Service Worker Caching (#113)
- Per-route caching strategy configuration via `sw: { caching: [...] }` config
- Strategies: `cache-first`, `network-first`, `stale-while-revalidate`, `network-only`, `cache-only`
- `sw: { cacheName, offlineFallback }` config
- Generates `sw.js` in output directory during build

### Environment-Specific Builds (#117)
- `pledgepack build --env staging` loads `.env.staging` file
- Env vars injected as `process.env.*` defines at build time
- `NODE_ENV` resolved from env file or production flag
- Multiple environments without code changes: `.env.development`, `.env.staging`, `.env.production`

### Post-Build Optimization Hooks (#118)
- `run_post_build_hooks()` executes after build emit, in PledgeJS framework mode only
- Generates `sitemap.xml` from HTML chunks
- Injects missing HTML meta tags: viewport, description, charset
- `PostBuildContext` provides output dir, HTML path, chunks, assets
- `PostBuildResult` reports sitemap generation, HTML modification, warnings

### Conditional Exports Resolution (#119)
- `exports: { conditions: ['production', 'browser'] }` config
- Custom conditions checked first, then the defaults for the build: browser (or node), import, module, default
- Supports sugar form (`{ "import": "...", "require": "..." }`) and subpath patterns (`"./components/*"`)
- Wildcard `*` pattern matching in export keys
- `Resolver::with_conditions()` constructor for custom conditions

### Build Concurrency Control (#120)
- `build: { parallel: 4 }` config sets the number of threads
- Auto-detects CPU cores via `std::thread::available_parallelism()` when not configured
- The detected number is capped at 16; a configured one is used as it is
- Uses dedicated rayon thread pool via `ThreadPoolBuilder::install()`
- Prevents OOM on large projects with many modules

### Dynamic Import Detection
- Oxc AST `ImportExpression` visitor for accurate detection
- Stored in `TransformOutput.dynamic_imports` for optimizer use

### React Fast Refresh (Dev Mode)
- Active when the contract asks for it or the project has `react-refresh` and `react-dom` installed
- The dev server registers modules that export only components with `react-refresh/runtime` (`crates/core/src/refresh.rs`, `/__pledge_refresh_runtime.js`)
- Component state is kept; a change of the component's hooks starts it afresh

### Define / Compile-Time Constants
- Expressions that read the name get the value, in the syntax tree and before minifying (`inline_constants()` in `transform/env.rs`), so code behind a false constant is dropped. Strings, object keys and local variables of the same name stay
- Config: `define: { 'process.env.NODE_ID': '"production"', '__VERSION__': '"1.0.0"' }`
- Type inference: strings wrapped in quotes, numbers/booleans preserved

### import.meta.glob
- Glob-based file imports for dynamic route/component discovery
- `import.meta.glob('./pages/*.tsx')` expanded at transform time (`transform/glob.rs`)
- **Lazy mode** (default): Returns `{ './pages/Home.tsx': () => import('./pages/Home.tsx'), ... }`
- **Eager mode**: `{ eager: true }` returns `{ './pages/Home.tsx': moduleObject, ... }`
- **Query support**: `?raw` returns file content as string, `import` filter for import-only
- **Recursive**: `**` wildcard for recursive directory matching (e.g., `./components/**/*.tsx`)
- Replaced before parsing, ahead of the env values

### Node.js Built-ins
- Nothing is polyfilled: `nodePolyfills` is accepted by the config and not read
- A browser build uses the package's `browser` map or an installed npm package of the same name (`events`, `util`); otherwise the import stays as it is

## Caching

### Tiers
```
Transform task (id = hash of its inputs)
              → Memory: hit? return
              → Disk (pack files): hit? load into memory, return
              → Remote (feature `remote-cache`, if configured): same
              → Miss: transform, store
```
The legacy engine (`PLEDGE_LEGACY_ENGINE`) has the same tiers over
`FunctionCache`.

### Cache Key
- A task's id is the blake3 hash of the function name and its inputs: the
  file's path and content and `transform_env_fingerprint()` (pledgepack
  version, mode, target, tsconfig JSX and decorator options, env values,
  dynamic import globs)
- `FunctionCache` keys are `CacheKey { content_hash, function_id, params_hash }`
  (`crates/cache/src/lib.rs`)

### Cache Location
- Default: `node_modules/.pledge-cache/`
- Configurable via `pledge.config.ts`: `{ cache: { dir: '.pledge-cache', enabled: true } }`

### Cache Invalidation
- Content-based: File change → new content hash → cache miss → retransform
- Manual: `pledgepack cache clear` removes all disk cache files
- Old entries stay until `pledgepack cache clear`: `CasBackend::gc()` exists, but nothing calls it

## Production Output (`.pledge/`)

### File Structure
```
.pledge/
├── index.html            # One file per page (with hashed asset references)
├── entry-0.<hash>.js     # Wrapped chunk: __pp runtime (2 lines) + __pp.def records (one per module or hoisted tree)
├── entry-0.<hash>.css    # The chunk's CSS
├── entry-0.<hash>.js.map # Per-chunk source map (only with `sourceMaps`)
├── __pp_manifest.js      # Module key → lazy chunk addresses (only when there are lazy parts)
├── assets/               # Imported and page-named files, hashed
├── manifest.json         # Chunk-id → output file mapping
├── .pledge-manifest.json # Hashes of the files, for `pledgepack verify-dist`
└── ...                   # Vendor/shared/async chunks, public files
```

### Compression Output
When `compressGzip` and/or `compressBrotli` are enabled in config, each
`.js`, `.mjs`, `.css`, `.html`, `.json`, `.svg` and `.wasm` file gets a `.gz`
and/or `.br` file next to it.

### Edge-Ready Output
When `edgeTarget` is configured, generates edge-function-compatible bundles:

| Target | Output File | Format |
|--------|-------------|--------|
| `cloudflare` | `worker.js` + `wrangler.toml` | Module Worker with `fetch` handler |
| `vercel` | `edge.js` + `vercel.json` | Edge function with `config.runtime = 'edge'` |
| `deno` | `mod.ts` + `deno.json` | `Deno.serve()` format |

### Extension Mapping
- `.tsx`, `.ts`, `.mts`, `.cts`, `.jsx`, `.js`, `.mjs`, `.cjs` → JavaScript
- `.wc.tsx` / `.wc.jsx` → JavaScript (plain TSX/JSX; web-component compilation was removed in 0.5.0)
- `.vue` / `.svelte` / `.astro` → rejected with an "unsupported" error (removed in 0.5.0)
- `.css`, `.scss`, `.sass` → CSS (Sass needs the feature `sass`)
- `.json`, `.yaml`, `.toml` → data module (named + default exports); `.csv`, `.tsv`, `.mdx`, `.graphql` / `.gql` → JavaScript module
- `.wasm` → JavaScript (async instantiation wrapper)
- `.png`/`.jpg`/`.svg`/etc. → URL string export (or base64 if `?inline` or under `build.assetsInlineLimit`)

### Asset Hashing
- Content hash (8 hex digits of blake3) in the file name: `logo.a1b2c3d4.png`, `entry-0.4d2e7cdd.js`
- `manifest.json` generated mapping chunk ids to hashed output paths
- Enables long-term browser caching with cache busting

### Single-File Bundle
- `emit_single_file()` writes one entry chunk with every module; `import()`
  targets resolve locally via `__pp.req`. The CLI does not call it. For one
  file use `build.inlineDynamicImports`

## Optimizer

### Tree Shaking
1. Start from entry module IDs
2. BFS through dependency graph
3. Mark all reachable modules
4. Unreachable modules are excluded from chunks
5. `analyze_demand()` follows which exports are used: a module nothing needs
   becomes a stub, and unused exports are dropped at emit

`optimize.treeShake: false` and `optimize.splitChunks: false` turn these off.

### Chunk Splitting
```
Entry chunks:  Entry module + exclusive dependencies
Vendor chunk:  All modules in node_modules/
Shared chunk:  Modules used by 2+ entry points
Manual chunks: build.manualChunks
Async chunks:  One per import() target; modules several targets need are in a
               shared async chunk
```
`split_by_routes()` (#71) exists, but the build does not call it.

### Module Wrapping
- Each module's ESM (or, with scope hoisting, each folded tree) is lowered
  into a `__pp.def(key, function(module,exports,require){…})` factory record
  (`crates/core/src/bundle.rs`, `wrap_module`) — imports become
  `__pp.req(key)` calls (`__pp.reqa` for async modules, `__pp.ns` /
  `__pp.dn` for namespace and Node-interop default imports) and exports
  install getters on the module's exports object (`__pp.live(exports,…)`)
- The record prologue writes `__pp.E(module);` for ES modules (sets
  `__esModule` on the exports and `module.esm`, which the interop helpers
  read) and `var __pp_meta={…}` only when the module reads `import.meta`
- Tree-shaken modules register empty factories so `__pp.req` resolves to
  `{}` instead of throwing; after rendering, a stub record that no chunk
  names any more (its importers were folded and dropped the import) is
  removed
- `import()` of a same-chunk target lowers to
  `Promise.resolve().then(function(){return __pp.req(key)})`; cross-chunk
  targets go through `__pp.dyn(key)` + `__pp_manifest.js`

### Runtime Prelude
- `RUNTIME_PRELUDE` (`bundle.rs`) defines the registry `globalThis.__pp`
  (`m` factories, `c` instances, `chunks`) and the helpers `def`, `req`,
  `reqa`, `dn`, `ns`, `d`, `E`, `live`, `star`, `dyn`; every chunk carries
  it and the first to run installs it
- `compact_runtime()` emits it as two lines: the `// pledgepack module
  runtime` comment, then the code on one line, so the line count does not
  depend on which helpers are kept and source maps do not move
- Non-v3 builds: `trim_runtime()` (`engine.rs`) replaces the full runtime in
  every chunk with `runtime_prelude_for(code)`, which keeps `def` and `req`
  plus only the helpers some chunk of the build calls (`ns`/`star` pull in
  `live`)
- CONTRACT-V3 builds use `RUNTIME_PRELUDE_V3` (adds `P.pre` modulepreload +
  SRI for lazy chunks) trimmed by `runtime_prelude_v3_with(server, lazy,
  asynchronous, interop)`

## Dependency Pre-Bundling (dev server)

The dep bundler (`crates/core/src/dep_bundler.rs`) is used by the **dev
server** only; a production build bundles `node_modules` through the normal
chunk emit. When the server starts it:
1. Follows the imports of the entries and pages, and collects the bare ones
2. Resolves each with the shared resolver
3. Bundles CommonJS packages into ES modules over one shared registry, so
   there is one React however it is imported; ES packages are served from
   their own files
4. Writes the output to `node_modules/.pledge-deps/`

A package the scan did not see is prepared when it is first imported.

## Environment Variable Injection

The env module (`crates/core/src/env.rs`) loads `.env` files and injects variables:

### File Loading Order (highest precedence last)
1. `.env`
2. `.env.local`
3. `.env.[mode]` (e.g., `.env.production`)
4. `.env.[mode].local` (e.g., `.env.production.local`)
5. Variables of the process with a public prefix

### Variable Expansion
```bash
PLEDGE_API_URL=http://localhost:8080
PLEDGE_FULL_URL=${PLEDGE_API_URL}/api/v1
```

### Code Injection
`import.meta.env.PLEDGE_*` references in source code are replaced with actual values during transform.

### Type Generation
`pledgepack generate-env-types` generates `pledge-env.d.ts`:
```typescript
interface ImportMetaEnv {
  readonly PLEDGE_API_URL: string;
  readonly PLEDGE_DEV: boolean;
  // ...
}
interface ImportMeta {
  readonly env: ImportMetaEnv;
}
```

## Test Runner (`crates/js-plugin-host/src/test_runner.rs`)

### Overview
The built-in test runner provides a Vitest-compatible testing experience using the **QuickJS** (rquickjs 0.15.0) embedded JS runtime. Tests are run without external dependencies (no Node.js, Jest, or Vitest required). It is built only with the CLI feature `extras` (`pledgepack-js-plugin-host/test-runner`).

### Configuration
In `pledge.config.ts`:
```typescript
export default defineConfig({
  test: {
    include: ['**/*.{test,spec}.{js,ts,jsx,tsx}'],
    exclude: ['**/node_modules/**', '**/target/**', '**/.pledge/**'],
    environment: 'node', // 'node' | 'jsdom' | 'happy-dom'
    globals: false, // Global describe/it/expect without imports
    setupFiles: [], // e.g. ['./test/setup.ts']
    isolation: 'file', // accepted, not read by the runner
    coverage: false, // accepted; code is not instrumented
    coverageReporter: 'text', // 'text' | 'json' | 'html' | 'lcov'
    snapshot: true, // Enable snapshot testing
    snapshotDir: '__snapshots__',
    updateSnapshots: false, // Auto-update snapshots
  },
});
```

### API Support
- **Test functions**: `describe`, `it`, `test`, `it.skip`, `test.skip`, `it.only`, `test.only`
- **Assertions**: `expect()` with `toBe`, `toEqual`, `toBeTruthy`, `toBeFalsy`, `toBeNull`, `toBeUndefined`, `toBeDefined`, `toContain`, `toHaveLength`, `toThrow`, and `not` inverse matchers
- **Lifecycle hooks**: `beforeAll`, `beforeEach`, `afterEach`, `afterAll`
- **Mocking**: `vi.fn()` and `vi.stubGlobal()`; `vi.mock()` is a no-op, `vi.spyOn()` returns the original method, and `vi.fn()` does not record `mock.calls`
- **Snapshot testing**: `toMatchSnapshot()`, `toMatchInlineSnapshot()` with `.snap` file persistence

### Test Environments
| Environment | Description |
|-------------|-------------|
| `node` (default) | No DOM shims, minimal `process` and `Buffer` stubs |
| `jsdom` | Full DOM shim: `document`, `window`, `navigator`, `location`, `customElements`, `MutationObserver`, `getComputedStyle`, `HTMLElement` |
| `happy-dom` | Lighter DOM shim: `document`, `window`, `navigator`, `location`, `customElements`, `MutationObserver` |

### Test Isolation
Each test file runs in a new QuickJS runtime and context. The `test.isolation`
values `file` (default), `pool` and `none` are accepted by the config schema,
but the runner does not read the setting.

### Coverage Reporting
- **Status**: not functional. The runner defines a `__pledge_coverage` global, but test code is not instrumented, and with `test.coverage: true` the CLI only prints a "Coverage report" header
- **Report formats**: `CoverageReport` has `text`, `json`, `html` and `lcov` formatters (`test.coverageReporter`); nothing calls them yet

### UI Mode
- `pledgepack test --ui` generates an HTML report with:
  - Pass/fail/skip summary with colored indicators
  - Per-test file breakdown with suite and test names
  - Error messages and stack traces for failed tests
  - Execution duration per test
- Report served at `localhost:5174` with auto-browser-open
- Report also written to `.pledge/test-report.html`

### Snapshot Testing
- **`toMatchSnapshot()`**: Serializes value to JSON, compares against stored `.snap` file
- **`toMatchInlineSnapshot()`**: Compares against inline snapshot string
- **Auto-update**: `test.updateSnapshots: true` updates stale snapshots (`pledgepack test` has no `-u` flag)
- **Storage**: `.snap` files stored in `test.snapshotDir` (default: `__snapshots__`)
- **Mismatch reporting**: Detailed diff shown on snapshot mismatch

## Observability & Monitoring (#101–#105)

### Build telemetry (#101): removed

The build-telemetry dashboard command and its build history
(`history.json`) were removed in 0.5.0. PledgePack records no build history.

### Bundle Size Budget CI (#102)

`pledgepack build --check-budgets` or `budgets: { enabled: true }` in config:

```typescript
export default defineConfig({
  budgets: {
    enabled: true,
    maxBundleSize: 500_000,   // 500KB total
    maxChunkSize: 250_000,    // 250KB per chunk
    maxChunkCount: 10,        // max 10 chunks
    entryBudgets: {           // per-entry overrides
      'src/index.tsx': 200_000,
    },
  },
});
```

**CI integration**: When `GITHUB_ACTIONS` env is set, violations are emitted as `::error` annotations:
```
::error file=pledge.config.ts::Budget violation: <message> (actual: <size>, limit: <size>)
```

### Performance Regression Detection (#103)

`pledgepack bench --baseline <ref> --threshold <pct>`:

```
pledgepack bench --baseline main --threshold 10
```

- Runs 5 production builds and takes the median duration
- Compares against the result stored for `<ref>` in `.pledge/bench.json` and prints a regression report when the median is slower by more than the threshold (default: 10%); the exit code does not change
- Every run stores its median in `.pledge/bench.json` under the current short git commit hash (`git rev-parse --short HEAD`), so a later run can use that hash as `--baseline`

### Module Dependency Graph (#104)

`pledgepack analyze --graph` generates an interactive force-directed dependency graph:

- Canvas-based force-directed layout
- Nodes color-coded by type: entry (indigo), CSS (green), module (gray), circular (red)
- Edges represent import relationships
- Circular dependencies detected via DFS and highlighted
- Served at `localhost:4200`

### Build Event Webhooks (#105)

```typescript
export default defineConfig({
  webhooks: {
    enabled: true,
    onBuild: 'https://hooks.slack.com/services/...',
    onError: 'https://discord.com/api/webhooks/...', // accepted; nothing sends to it yet
    headers: { 'Authorization': 'Bearer token' },
  },
});
```

- Auto-detects Slack vs Discord from URL format
- Slack: formatted as attachment with color-coded status, fields for duration/modules/bundle size
- Discord: formatted as embed with color, title, description, and fields
- Sent once after a successful build; a failed build sends nothing
- Not sent with `--offline`

## Internationalization & Accessibility (#106–#109)

### i18n-Aware Bundling (#106)

```typescript
export default defineConfig({
  i18n: {
    enabled: true,
    locales: ['en', 'fr', 'ar'],
    defaultLocale: 'en',
    messagePattern: './locales/${locale}.json',
  },
});
```

- Requires the core `i18n` feature (CLI feature `extras`); without it an enabled `i18n` config is refused at load
- Import patterns containing `${locale}` are transformed at build time into a dynamic import that picks the locale at runtime
- Runtime shim reads `navigator.language` and falls back to `defaultLocale` when the language is not in `locales`

### RTL CSS (#107)

```typescript
export default defineConfig({
  css: {
    rtl: 'auto',  // 'auto' | 'manual' | 'off' (default 'off'); accepted, not read by the build
  },
});
```

No `.rtl.css` file is written yet: the build does not call `generate_rtl_css()` (`crates/core/src/rtl.rs`). The function maps:

| LTR Property | RTL Property |
|---|---|
| `margin-left` | `margin-inline-start` |
| `margin-right` | `margin-inline-end` |
| `padding-left` | `padding-inline-start` |
| `padding-right` | `padding-inline-end` |
| `text-align: left` | `text-align: start` |
| `text-align: right` | `text-align: end` |
| `left: 10px` | `inset-inline-start: 10px` |
| `right: 10px` | `inset-inline-end: 10px` |
| `border-left` | `border-inline-start` |
| ... 20+ mappings | |

RTL output is scoped with `[dir="rtl"]` selector.

### Accessibility Linting (#108)

```typescript
export default defineConfig({
  a11y: {
    enabled: true,
    failOnError: true,
    checkAlt: true,
    checkAria: true,
    checkContrast: false,
  },
});
```

Checks performed on HTML output:
- **img-alt**: `<img>` tags missing `alt` attribute
- **button-aria-label**: Interactive `<button>` without text content or `aria-label`
- **form-label**: `<input>` without associated `<label>` or `aria-label`
- **html-lang**: `<html>` missing `lang` attribute
- **document-title**: Document missing `<title>` element
- **color-contrast**: Insufficient contrast ratios (optional)

### Build-Time String Obfuscation (#109)

```typescript
export default defineConfig({
  encrypt: {
    enabled: true,
    key: 'a1b2c3d4e5f6...',  // hex-encoded XOR key; a random one is made without it
    keys: ['API_KEY', 'SECRET_TOKEN'],  // variable names to encrypt
  },
});
```

- Scans code for string literals assigned to configured variable names
- Obfuscates values with XOR and base64 encoding
- Injects `__pledge_decrypt()` runtime shim in bundle output
- Obfuscated values appear as `__pledge_decrypt("base64string")` in output
- The key ships in the same bundle, so anyone can decode the values. This is
  obfuscation, not encryption; do not use it for secrets (`crates/core/src/encrypt.rs`)

## JSON Schema Generation (`pledgepack schema`)

Generates a JSON Schema for the `pledge.config.ts` configuration, enabling IDE autocompletion and validation:

```bash
pledgepack schema              # Output to stdout
pledgepack schema --output schema.json  # Write to file
```

- Uses `schemars` crate to derive `JsonSchema` from `PledgeConfig` and all sub-structs/enums
- Schema covers all config fields (camelCase keys): build, devServer, cache, plugins, image, i18n, a11y, encrypt, etc. The committed copy is `.pp-schema.json`
- Can be used with VS Code JSON validation, JetBrains schema support, or any JSON Schema consumer

## PledgeJS Framework Adapter

> **Boundary:** PledgePack is the bundler layer; PledgeJS is the framework
> layer. PledgePack handles route discovery and manifest generation — it does
> NOT handle SSR rendering, API route execution or middleware execution. See [CONNECTION.md](./CONNECTION.md) for the full
> responsibility split.

PledgeJS is a Next.js-like full-stack framework with a React frontend and
TypeScript server code:

```
my-app/
├── app/                        # Routes (React .tsx pages, route.ts handlers)
│   ├── page.tsx                # → GET /
│   ├── about/page.tsx          # → GET /about
│   ├── blog/[slug]/page.tsx    # → GET /blog/:slug
│   └── api/users/route.ts      # → /api/users
├── middleware.ts               # Root middleware
├── components/                 # Co-located React components
├── lib/                        # Shared utilities
├── pledge.config.ts
└── package.json
```

### Route Discovery
- `PledgeStackAdapter::discover()` scans `app/` and the middleware files
- Frontend routes: `page.tsx` files in `app/`
- API routes: `route.ts` files in `app/`
- Middleware: root `middleware.ts` or `app/middleware.ts`

### Removed: Rust backend and `.psx`
The `server/` Rust backend and the `.psx`/`.ps` extensions were removed on
2026-12-12 (CONTRACT §8, ROADMAP goal 77). `server/` is no longer scanned and
`page.psx` and the other `.psx` route files are ignored. The route manifest
keeps `backend: []` and `server_entry: null` for compatibility only.

CONTRACT-V3 §9 proposes native route handlers (`route.rs` / `route.zig` next
to `route.ts`). This is a proposal only; PledgePack does not implement it.

## Plugin Presets (#94)

Plugin presets bundle plugins and config defaults for specific ecosystems.

```ts
// pledge.config.ts
export default defineConfig({
  presets: ['react', 'tailwind'],  // applies both presets
})
```

**Built-in presets**: `react`, `tailwind`

**Community presets**: Install `pledgepack-preset-{name}` from npm. The preset's `preset.json` is loaded automatically.

```json
// node_modules/pledgepack-preset-remix/preset.json
{
  "name": "remix",
  "plugins": ["./plugins/remix-router.js"],
  "configDefaults": { "framework": "react" },
  "description": "Remix preset with SSR routing"
}
```

## Custom Transformer Pipeline (#97)

Describe custom transform steps for the pipeline. `build_pipeline()` in
`crates/core/src/ecosystem.rs` computes the step list; neither the build nor
the dev server reads `transformPipeline` yet.

```ts
export default defineConfig({
  transformPipeline: {
    pipeline: ['my-wasm-transform', 'minify'],
    replaceDefault: false,  // insert into default pipeline
  }
})
```

When `replaceDefault: false` (default), custom steps are inserted after `oxc` and before `minify`:
```
oxc → [custom steps] → minify → tree-shake
```

When `replaceDefault: true`, only the configured steps run, in the order given:
```
my-wasm-transform → minify
```

## Monorepo & Workspaces (#98–#100)

### Workspace-Aware Resolution (#98)

Auto-detects npm/pnpm/yarn workspaces and resolves local packages instead of hitting node_modules.

```ts
export default defineConfig({
  workspaces: {
    enabled: true,           // auto-detect workspace root
    root: './',              // explicit root (optional)
    crossPackageHmr: true,   // #99
    sharedCache: true,       // #100
  }
})
```

Without a `workspaces` key a workspace is detected too. Detection walks up the directory tree looking for:
- `package.json` with `"workspaces"` field (npm/yarn)
- `pnpm-workspace.yaml` (pnpm)
- `lerna.json` (lerna monorepos)

Bare specifiers like `@myorg/ui` resolve to the local workspace package, not the npm registry.

### Cross-Package HMR (#99)

`HmrDependencyMap` (`crates/core/src/ecosystem.rs`) scans source files, detects cross-package imports, and computes the HMR update set for a changed file. The dev server does not use it yet, and nothing reads `crossPackageHmr`.

### Shared Build Cache (#100)

When `sharedCache: true`, the build cache is placed at `{workspace_root}/.pledge/cache/` instead of per-package `node_modules/.pledge-cache/`. This enables cache reuse across packages for faster incremental builds.


---

# Dev Server & HMR

## `pledgepack dev` — Development Server

### Overview
The dev server serves the project's source files with on-demand Oxc transforms. Unlike `pledgepack build` which pre-builds everything to `.pledge/`, the dev server transforms each file when requested by the browser.

### Routes

| Route | Handler | Description |
|-------|---------|-------------|
| `GET /` | `index_handler` | Serves HTML shell with HMR client + error overlay |
| `GET /__pledge_hmr` | `hmr_websocket_handler` | WebSocket endpoint for HMR updates |
| `GET /__pledge_hmr_client.js` | `hmr_client_handler` | HMR client (`crates/dev-server/src/hmr_client.js`) |
| `GET /__pledge_refresh_runtime.js` | `refresh_runtime_handler` | React Refresh runtime glue |
| `GET /__pledge_error` | `error_overlay_handler` | Error overlay endpoint |
| `GET /__pledge_dev_cache` | `dev_cache_stats_handler` | Persistent transform cache counters |
| `GET /__pledge_router` | `router_handler` | Virtual router module for file-based routing |
| `GET /__pledge_entry` | `entry_module_handler` | Auto-generated entry module |
| `GET /__pledge_shell` | `shell_preview_handler` | Generated HTML shell, for debugging |
| `GET /__pledge_ssr/{*path}` | `ssr_module_handler` | Module transformed for Node (no Fast Refresh or browser import rewriting) |
| `GET /@fs/{*path}`, `/@id/{*path}` | `virtual_fs_handler`, `virtual_id_handler` | Files by absolute path, modules by virtual id (Vite-style) |
| `GET /__pledge_public/{*path}` | `public_dir_handler` | Public dir files |
| `POST /__pledge_csp_report` | `csp_report_handler` | CSP violation reports (logged) |
| `GET /{*path}` | `app_route_handler` | Source modules (via `module_handler`) and app routes |
| any method on `<proxy.path>` and `<proxy.path>/{*rest}` | `proxy_request` → `proxy_handler` / `ws_proxy_handler` | Proxied requests (one route per `proxy` entry) |

### On-Demand Transform Flow

```
Browser requests /src/index.tsx
        │
        ▼
   module_handler
   ├── Public folder first, then the project; path, deny-list and symlink checks (fs_guard.rs)
   ├── Resolve file on disk (with extension fallback)
   ├── Read file content
   ├── Plugin `load` and `transform` hooks (feature `js-plugins`)
   ├── Transform (Oxc or Lightning CSS), or take the result from the
   │   persistent transform cache (dev_cache.rs)
   ├── `enforce: 'post'` plugin transforms
   ├── Rewrite imports to the address of the file they resolve to
   ├── Define import.meta.hot (and import.meta.env when it is read)
   ├── Fast Refresh registration for component modules
   └── Return with Content-Type: application/javascript
```

### Import Rewriting

Every specifier is found by the parser (`crates/core/src/import_scan.rs`) and resolved by the build's resolver (`crates/dev-server/src/imports.rs`), so dev and build load the same files:

| Source import | Becomes |
|---------------|---------|
| `import { foo } from "./utils"` | the address of `utils.ts` |
| `import { x } from "@/components"` | the file the alias or tsconfig path names |
| `import logo from "./logo.svg"` | `./logo.svg?import`, a module (the plain address gives the image) |
| `import React from "react"` | the pre-bundled package (prepared at start, or when first imported) |
| `import { x } from "@acme/ui"` (workspace) | `/@fs/…`, served once a module imports it |

An import that cannot be resolved makes the module show the overlay with the file, line and a suggestion.

### Extension Fallback

When the browser requests `/src/utils.js` or `/src/utils` and no such file exists, the dev server looks for `utils.ts` (`source_for()`): it first adds an extension to the name, then replaces the one it has.

Order: `.tsx` → `.ts` → `.jsx` → `.js` → `.mjs` → `.css` → `.json` → `.vue` → `.svelte`
(`.vue` and `.svelte` files are then rejected by the transform).

### Web Worker Support

The dev server transforms `new Worker(new URL('./worker.ts', import.meta.url))` patterns:
- Rewrites to `new Worker('/src/worker.js')` for browser compatibility
- `new SharedWorker(new URL(...))` patterns also supported
- `.worker.js` / `.worker.ts` extensions detected as worker modules
- Worker scripts served with same on-demand transform pipeline

### Dynamic Import Support

`import('./lazy')` specifiers are detected via Oxc AST `ImportExpression` visitor:
- Specifiers are rewritten like static ones
- The module is transformed when the browser first loads it

### HTML Shell

The dev server serves `htmlEntry` or the project's `index.html`. Without one it makes a page from `layout.tsx` (`shell_generator.rs`). It adds:
- The import map, first in `<head>`
- The HMR client, `<script src="/__pledge_hmr_client.js">`: updates, error overlay, and reconnection with exponential backoff
- The React Refresh runtime, when Fast Refresh is on

### React

There is no React shim. JSX compiles to `react/jsx-runtime` imports, so the
project must install `react`; bare imports are rewritten to the pre-bundled package.

## HMR (Hot Module Replacement)

### Architecture

```
File saved on disk
        │
        ▼
   Native watcher (watcher.rs; notify crate fallback), recursive on project root
        │
        ▼
   Debounce 100ms (batch rapid changes)
        │
        ▼
   Broadcast WebSocket message to all clients
   {
     "type": "update",
     "path": "src/index.tsx"
   }
        │
        ▼
   Client-side: imports the new version of the module
   with ?import&t=timestamp, or reloads the page
```

### File Watcher
- **Implementation**: `crates/dev-server/src/watcher.rs` — native OS APIs, falling back to the `notify` crate
- **Scope**: Recursive watch on project root
- **Debounce**: 100ms to batch rapid saves (e.g., format-on-save + content change)
- **Filter**: `WatcherConfig::default()` lists the watched extensions: scripts, styles, data files, pages, images, fonts, audio and video
- **Restart needed**: a change of `.env*`, the config file, `tsconfig.json` or `jsconfig.json` only prints a note

### WebSocket Protocol
- **Endpoint**: `ws://localhost:3000/__pledge_hmr`
- **Connection**: Client connects on page load
- **Messages**:
  - `{ "type": "connected", "message": "Pledge HMR connected" }` — on connect
  - `{ "type": "update", "path": "src/index.tsx", "full_code": "..." }` — on file change; `path` is relative to the project
  - `{ "type": "update", "path": "src/style.css", "css": "..." }` — on CSS file change (with content)
  - `update` messages may also carry `deps` (the modules that import it), `diff` (line diff from `hmr_diff.rs`) and `moduleMap` (CSS Modules)
  - `{ "type": "error", "path": "...", "message": "...", "file": "...", "stack": "...", "line": 1, "column": 1 }` — on transform error
  - `{ "type": "server-reload", "path": "...", "message": "Server code changed — reloading..." }` — on server-only file change
  - `{ "type": "server-reload-complete", "path": "...", "message": "Server code reloaded successfully" }` — sent 100 ms after `server-reload`
  - `pledge:`-prefixed messages (for example `pledge:update`) — PledgeJS contract events

### Client-Side HMR
The client is `crates/dev-server/src/hmr_client.js`. For an `update` it:
1. Swaps the stylesheet when the file is CSS. A CSS Module whose class names changed reloads the page
2. Ignores a module the page has not loaded
3. Re-imports a Fast Refresh module and performs the refresh
4. Re-imports a module that accepts itself, or one an importer accepts, and calls the callbacks
5. Reloads the page in every other case, and when an error overlay was showing

It also shows the error overlay and the server-reload banner. It needs no inline script, and its DOM writes go through the `pledge#hmr` Trusted Types policy.

### Hot Updates

Every served module starts with a small `import.meta.hot` (`accept`, `dispose`, `data`, `invalidate`). An update goes to the module itself or to an importer that accepts it; when none does, the page reloads. Stylesheets change in place.

### React Fast Refresh

`crates/core/src/refresh.rs` decides whether a `.tsx`/`.jsx` module is a refresh boundary (it exports only PascalCase components). Boundary modules register their components with `react-refresh/runtime`, loaded from `/__pledge_refresh_runtime.js`, and React Refresh keeps component state. It runs when the PledgeJS contract sets `fast_refresh`, or when the project has `react-refresh` and `react-dom` installed.

### Framework-Specific Dev Support

| Framework | Dev Features |
|-----------|-------------|
| **React** | Fast Refresh, AST-based component detection, automatic JSX runtime (`react/jsx-dev-runtime`) |

Solid, Vue, Svelte and Astro are not supported (removed in 0.5.0).

## Error Overlay

The dev server includes an in-browser error overlay for transform errors and runtime errors:

### Transform Errors
- **Message**: the diagnostic text, which shows the source line
- **File path**: project-relative file, line and column at the top of the overlay
- **Auto-clear**: Overlay disappears when the next successful HMR update arrives
- **WebSocket delivery**: Errors pushed to all connected clients in real-time

### Runtime Errors
- **window.error events**: Catches uncaught JavaScript errors via `window.addEventListener('error')`
- **Unhandled promise rejections**: Catches via `window.addEventListener('unhandledrejection')`
- **Stack traces**: Runtime error stack traces displayed in the overlay
- **Auto-clear**: Overlay dismisses on next successful HMR update

### Error Message Format
```json
{
  "type": "error",
  "path": "src/index.tsx",
  "message": "Unexpected token ...",
  "file": "src/index.tsx",
  "stack": "...",
  "line": 3,
  "column": 5
}
```

## Auto-Open Browser

The dev server can automatically open the default browser when it starts:

### Configuration
In `pledge.config.ts`:
```typescript
export default defineConfig({
  devServer: {
    open: true, // Auto-open browser on dev server start
  },
});
```

Or via CLI flag:
```bash
pledgepack dev --open
```

### Implementation
- Uses the `opener` crate for cross-platform browser opening
- Handles WSL, sandboxed macOS, and Linux variants automatically
- No platform-specific code needed — single `opener::open(url)` call

## CSS HMR

CSS file changes are handled without full page reloads:

### How It Works
1. File watcher detects CSS file change
2. The update message goes to the clients
3. The client finds how the page got the sheet:
   - a `<link>`: a new `<link>` replaces it once it has loaded
   - a `<style id="__pledge_style_<path>">` from an import: the module is imported again and writes the new text
   - neither: `updatePledgeCSS(path, css)` adds or replaces that `<style>` with the text in the message
4. Sheets that `@import` the changed file update too. No page reload is needed, unless a CSS Module's class names changed

## Server-Only Hot Reload

When `serverEntry` is set in config, or a common server directory exists, the dev server classifies changes to server-only files and shows a reload banner in connected clients. It only sends two WebSocket messages; it does not start, stop or restart any server process. This is separate from the PledgeJS route manifest, whose `server_entry` field is always `null`.

### Configuration

In `pledge.config.ts`:
```typescript
export default defineConfig({
  serverEntry: 'server/index.ts', // Path to your server entry point
  devServer: {
    hmr: true,
  },
});
```

### How It Works

1. **Server directory detection**: `compute_server_dirs()` derives server-only directories from the `serverEntry` path (e.g., `server/index.ts` → `server/`). Common SSR/API directories (`api/`, `server/`, `src/api/`, `src/server/`, `app/api/`) are also checked.

2. **File classification**: `is_server_file()` checks if a changed file is the server entry file itself or resides in a server-only directory.

3. **HMR update sequence**:
   - `server-reload` message sent to all connected clients with a "Server code changed — reloading..." message
   - 100ms delay
   - `server-reload-complete` message sent

4. **Client-side UI**: A banner shows "⟳ " plus the message (default "Server reloading...") and is removed on `server-reload-complete`. The WebSocket connection stays open.

### Client-Side Handler
```javascript
if (data.type === 'server-reload') {
    showPledgeServerReload(data.message); // Shows banner
} else if (data.type === 'server-reload-complete') {
    clearPledgeServerReload(); // Removes banner
}
```

## HTTPS Support

The dev server supports HTTPS via rustls + tokio-rustls:

### Configuration
In `pledge.config.ts`:
```typescript
export default defineConfig({
  https: {
    cert: './cert.pem',
    key: './key.pem',
  },
  devServer: {
    port: 3000,
  },
});
```

`pledgepack dev --https` does the same without a config: the certificate is kept in `.pledge/dev-certs`. A certificate or key file that does not exist is generated (self-signed).

When HTTPS is configured, the dev server serves over TLS, enabling testing of Secure Context APIs (Service Workers, Web Crypto, etc.).

## Import Map Injection

The modules the dev server sends import by address, so they do not need the map. It is there for inline scripts and for code a tool adds to the page:
- Every package in `node_modules` is listed as `/@id/<name>`, which pre-bundles it on request
- The packages already pre-bundled are listed with their address
- With a v2 policy only the packages the app imports are listed
- A page with its own import map keeps it

## Dev Server Proxy

The dev server can proxy API requests to a backend server:

### Configuration
In `pledge.config.ts`:
```typescript
export default defineConfig({
  proxy: [               // top-level key, not under devServer
    {
      path: '/api',
      target: 'http://localhost:8080',
      rewrite: true, // Remove /api prefix when forwarding
      ws: true, // Enable WebSocket proxy
      headers: { 'X-Forwarded-Host': 'localhost:3000' }
    }
  ]
});
```

### How It Works
- Requests matching a proxy `path` prefix are forwarded to the `target` URL
- Each proxy prefix is registered for any HTTP method
- If `rewrite` is true, the path prefix is stripped (e.g., `/api/users` → `http://localhost:8080/users`)
- If `rewrite` is false, the full path is preserved (e.g., `/api/users` → `http://localhost:8080/api/users`)
- Uses `reqwest` for HTTP forwarding
- Hop-by-hop headers, the dev-server token and `referer` are not forwarded; hop-by-hop headers are stripped from the response
- Bodies are limited to 100 MB; responses are streamed
- `target` must be an http(s) address; an entry with another one is ignored with a warning

### WebSocket Proxy
- Set `ws: true` on proxy config to enable bidirectional WebSocket proxying
- Uses `tokio-tungstenite` for WS bridge between client and target
- Useful for HMR or live-reload backends

## Source Maps in Dev

The dev server appends `sourceMappingURL` comments to transformed modules:
```
//# sourceMappingURL=data:application/json;base64,...
```
This enables browser DevTools to show original source code instead of transformed output.

## `pledgepack serve` — Production Server

Simple static file server for `.pledge/` (`serve` is an alias for
`preview`):
- **Crate**: `axum` + `tower-http::ServeDir`
- **Port**: 4000 (`--port`), host `127.0.0.1` (`--host`)
- **Purpose**: Preview production build locally
- **No transforms**: Serves pre-built files as-is

```bash
pledgepack build   # Build to .pledge/
pledgepack serve   # Serve .pledge/ on :4000
```

## Dev Server Optimizations (Features 9-15)

### Native File Watcher (`crates/dev-server/src/watcher.rs`)
- Platform-specific watchers:
  - **Linux**: raw `inotify` (via `libc`)
  - **macOS**: `notify` crate (FSEvents backend)
  - **Windows**: `ReadDirectoryChangesW` (via `windows-sys`)
- Falls back to the `notify` crate if the native watcher fails
- 100ms debounce to batch rapid file changes
- Ignores `node_modules`, `.git`, `dist`, `.pledge-cache`, `target` directories inside the root

### HMR Partial Updates (`crates/dev-server/src/hmr_diff.rs`)
- **Line-level diff**: Uses `similar` crate (Myers algorithm) to compute minimal diff between old and new module content
- **`is_small()` heuristic**: a diff is sent only when it has fewer than 10 operations and touches less than 30 % of the lines
- **WebSocket transport**: Diff sent as the `diff` field (`LineDiff { ops, old_lines, new_lines }`) of an `update` message, beside the full text. The bundled client imports the module again and does not use the diff

### Transform Cache (`crates/dev-server/src/dev_cache.rs`)
- Transform results are kept on disk and reused by the next `pledgepack dev`; `/__pledge_dev_cache` shows the counters
- `lazy_pipeline.rs` only keeps flags (initialized, modules with changed imports); nothing is loaded or skipped because of them

### HTTP Compression
- `tower-http` `CompressionLayer` with gzip and Brotli at the `Fastest` quality level, for HTTP responses
- The HMR WebSocket has no per-message-deflate (axum's upgrade API does not negotiate it; see STATUS.md)

### Multi-Entry Dev Server
- `detect_entries()` uses `htmlEntry` from config, or auto-detects HTML files in the project root and `src/`
- Each page other than `index` gets the route `/<name>`

### Middleware Chain (`crates/dev-server/src/middleware.rs`)
- `devServer.middleware` accepts `headers` entries only: fixed headers added to every response
- `cors`, `proxy`, `rewrite` and custom entries stop the server with an error that names the option to use instead (`devServer.cors`, the top-level `proxy`, a plugin's `configureServer`)

### Access and Limits
- Bound to a non-loopback address, the server asks for an access token (`?token=` or the `X-Pledge-Token` header); a random one is made when none is configured. `POST /__pledge_token_rotate` replaces it
- Origin and Host headers are checked (`origin_guard.rs`), and CORS is same-origin unless `devServer.cors` is `any`
- Limits: 500 requests a second (`DEV_SERVER_RATE_LIMIT_PER_SEC`), 2048 connections (`PLEDGE_DEV_MAX_CONNECTIONS`), 30 s a request (`PLEDGE_DEV_REQUEST_TIMEOUT_SECS`)

## Network URL Display

When it is bound to a non-loopback address (`--host 0.0.0.0`), the dev server shows the network URL alongside localhost, so you can test on other devices:

```
  → http://localhost:3000/
  → http://192.168.1.42:3000/  (on your network)
```

- Uses `local-ip-address` crate to detect the machine's network IP
- Shown for both HTTP and HTTPS dev servers
- Useful for testing on mobile devices, other machines, or VMs on the same network
