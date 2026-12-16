# Pledge Architecture

> Design reference only. What works today, with proofs, is in
> [../ROADMAP.md](../ROADMAP.md) and [STATUS.md](STATUS.md); this file makes
> no "Done" claims (ROADMAP goal 16). Production emit lowers modules into
> `__pp.def`/`__pp.req` records wrapped in the `__pp` runtime
> (`crates/core/src/bundle.rs`); with `build.scopeHoist` (on by default) ES
> modules that only one tree of the chunk imports are first folded into
> their importer's record (`crates/core/src/hoist.rs`). Chunks are
> content-hashed and keyed in
> `manifest.json`. The PledgeStack contract (`--framework pledgestack`,
> `--policy`, manifest v2) is [CONTRACT.md](CONTRACT.md).

## Overview

Pledge is a hybrid Rust + Zig bundler that uses:
- **Zig** for hot paths (file I/O, module graph, SIMD scanning, hashing) via C ABI
- **Rust** for orchestration (build engine, resolver, cache, dev server, optimizer, plugin host)
- **Oxc** for JavaScript/TypeScript/JSX transformation (replacing SWC/esbuild)
- **QuickJS** (rquickjs 0.12.2) for JS plugin execution (Vite-compatible plugin API, ES2020 compliant)

## Data Flow

```
User source files (src/*.tsx, *.ts)
        │
        ▼
   BuildEngine
   ├── Resolver ──► resolves import specifiers to file paths
   ├── Zig I/O ────► pledge_io_read_file() via C ABI
   ├── Transform ──► Oxc: parse → semantic → transform → codegen
   ├── Cache ──────► memory (DashMap) → disk (bincode) → transform
   └── Graph ──────► Zig arena-allocated module graph
        │
        ▼
   Optimizer
   ├── Tree shaking (reachability + export-demand shake → stub registry)
   ├── Chunk splitting (entry / vendor / async / shared)
   └── Manual chunks + route splitting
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
├── pledgepack-core (a11y, advanced, analyzer, api, asset_pipeline, ast_pool, bench, budgets, bundle, client_v3, compression, config, config_validate, css_advanced, css_features, css_frameworks, css_in_js, dep_bundler, detect, determinism, diagnostics, doctor, drizzle, ecosystem, edge, encrypt, engine, env, estree, examples_gallery, export_check, favicons, fonts, hoist, html, html_doc, i18n, image_pipeline, integrity, js_config, lsp_server, migrate, module, module_graph, output_distribution, performance, pipeline, plugin_docs, plugin_hooks, plugin_lock, plugin_registry, plugin_system, plugin_template, plugin_types, policy, policy_graph, polyfills, postcss, prisma, profile, refresh, router, rtl, runtime_helpers/*, security, service_worker, sourcemap_compose, svg, syntax_level, tailwind_v4, task_transform, transform/*, transform_optimizations, transparency, type_check, webhooks; `favicons` and `image_pipeline` only with the core feature `images`, and `i18n` is the stub `i18n_off.rs` without the feature `i18n`)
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
├── pledgepack-dev-server (axum, notify, tokio-tungstenite, reqwest, rustls; fs_guard, origin_guard, watcher, hmr_diff, lazy_pipeline, middleware, plugin_hooks, shell_generator)
│   ├── pledgepack-core
│   ├── pledgepack-resolver
│   ├── pledgepack-js-plugin-host (optional, dev-server feature `js-plugins`)
│   └── pledgepack-native-sys
├── pledgepack-cache (function-level cache, memory + disk; remote.rs S3/GCS/HTTP backends behind the cache feature `remote` / CLI feature `remote-cache`, git_cache.rs tree-hash invalidation)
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
| 1 | `serde` | 1 | derive | adapter-pledgestack, cache, core, dev-server, extras, js-plugin-host, resolver, task-system, wasm-plugin-host |
| 2 | `serde_json` | 1 |  | adapter-pledgestack, cache, cli, core, dev-server, extras, js-plugin-host, optimizer, resolver, task-system, wasm-plugin-host |
| 3 | `bincode` | 2 | serde | cache, core, task-system |
| 4 | `tokio` | 1 | rt-multi-thread, macros, fs, net, sync, signal | cache, cli, core, dev-server, task-system |
| 5 | `futures` | 0.3 |  | task-system |
| 6 | `axum` | 0.8 |  | cli, dev-server |
| 7 | `tower-http` | 0.6 | fs, cors | cli, dev-server |
| 8 | `tokio-tungstenite` | 0.26 |  | dev-server |
| 9 | `oxc` | 0.141 | transformer, codegen, minifier, semantic, ast_visit | core, js-plugin-host, optimizer |
| 10 | `lightningcss` | 1.0.0-alpha.72 |  | core |
| 11 | `blake3` | 1 |  | cache, core, js-plugin-host, task-system, wasm-plugin-host |
| 12 | `sha2` | 0.10 |  | cache, cli, core |
| 13 | `hmac` | 0.12 |  | core |
| 14 | `hex` | 0.4 |  | cache, core |
| 15 | `base64` | 0.23 |  | cache, cli, core, dev-server |
| 16 | `image` | 0.25 | jpeg, png, webp, gif, bmp, ico | core, extras |
| 17 | `tracing` | 0.1 |  | cache, cli, core, dev-server, extras, js-plugin-host, optimizer, resolver, task-system, wasm-plugin-host |
| 18 | `tracing-subscriber` | 0.3 | env-filter | cli |
| 19 | `anyhow` | 1 |  | adapter-pledgestack, cache, cli, core, dev-server, extras, js-plugin-host, optimizer, resolver, task-system, wasm-plugin-host, native-sys |
| 20 | `thiserror` | 2 |  | core, task-system |
| 21 | `clap` | 4 | derive, env | cli |
| 22 | `clap_complete` | 4 |  | cli |
| 23 | `indicatif` | 0.18 |  | cli |
| 24 | `inquire` | 0.9 |  | cli |
| 25 | `notify` | 8 |  | cli, core, dev-server |
| 26 | `notify-debouncer-full` | 0.7 |  | core, dev-server |
| 27 | `libc` | 0.2 |  | core (unix), dev-server (unix) |
| 28 | `windows-sys` | 0.61 | Win32_Foundation, Win32_Storage_FileSystem, Win32_System_IO, Win32_System_Threading, Win32_Security | dev-server (Windows) |
| 29 | `rayon` | 1 |  | core, optimizer, task-system |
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
| 46 | `grass` | 0.13 |  | core |
| 47 | `toml` | 1.1 |  | core |
| 48 | `ureq` | 3 | json | core |
| 49 | `scraper` | 0.22 |  | cli, core |
| 50 | `reqwest` | 0.12 | blocking, rustls-tls | cache |
| 51 | `tempfile` | 3 |  | dev-dependencies only |
| 52 | `criterion` | 0.5 |  | dev-dependencies only |
| 53 | `zstd` | 0.13 |  | cache, task-system |
| 54 | `ed25519-dalek` | 2 | rand_core | cache, core |
| 55 | `subtle` | 2 |  | core |
| 56 | `zeroize` | 1 |  | cache, core |
| 57 | `wasmtime` | 48 |  | wasm-plugin-host |
| 58 | `wasmtime-wasi` | 48 |  | wasm-plugin-host |
| 59 | `wasmtime-wasi-io` | 48 |  | wasm-plugin-host |
| 60 | `parking_lot` | 0.12 |  | wasm-plugin-host |

### Sub-crate Local Dependencies (not in workspace)

| # | Crate | Version | Features | Used By |
|---|-------|---------|----------|---------|
| 61 | `brotli` | 7 |  | core |
| 62 | `bytemuck` | 1.21 |  | dev-server (Windows) |
| 63 | `chrono` | 0.4 |  | extras |
| 64 | `console` | 0.15 |  | cli |
| 65 | `dialoguer` | 0.11 |  | cli |
| 66 | `dirs` | 6 |  | cli |
| 67 | `flate2` | 1 |  | core |
| 68 | `futures-util` | 0.3 |  | dev-server |
| 69 | `hyper` | 1 | http1, http2, server | dev-server |
| 70 | `hyper-util` | 0.1 | server, server-auto, server-graceful, tokio, http1, http2, service | dev-server |
| 71 | `json5` | 0.4 |  | core |
| 72 | `proc-macro2` | 1 |  | task-system-macros |
| 73 | `quote` | 1 |  | task-system-macros |
| 74 | `rand` | 0.8 |  | cache, core |
| 75 | `rcgen` | 0.14 |  | dev-server |
| 76 | `reqwest` | 0.13 | rustls-no-provider, json, stream | dev-server |
| 77 | `rquickjs` | 0.12 |  | js-plugin-host |
| 78 | `rustls` | 0.23 | ring, logging, std, tls12 | cache, dev-server |
| 79 | `rustls-pki-types` | 1 | alloc | dev-server |
| 80 | `syn` | 2 | full, parsing, visit, extra-traits | task-system-macros |
| 81 | `tokio-rustls` | 0.26 | ring, tls12 | dev-server |
| 82 | `tower` | 0.5 | limit, buffer, util | dev-server |
| 83 | `webpki-roots` | 1 |  | cache |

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
- BFS module graph traversal from entry point
- Per-module: resolve → read → transform → cache → enqueue dependencies
- Two-tier cache: memory (`DashMap<u64, CachedOutput>`) → disk (`FunctionCache` with bincode)
- Emits content-hashed `__pp` runtime chunks + `manifest.json` + `index.html` to `config.out_dir` (dev mode serves transformed modules on demand instead)

### Transform Pipeline (`crates/core/src/transform/`)

The transform module is split into focused submodules:
- `mod.rs` — `TransformOutput` struct + `transform()` dispatcher (dispatches by `ModuleKind`)
- `js.rs` — JS/TS/JSX via Oxc, React Fast Refresh, dynamic import detection
- `css.rs` — Lightning CSS, CSS Modules, PostCSS/Tailwind, Sass
- `assets.rs` — JSON, static assets, WASM, shaders
- `dynamic_import_vars.rs`, `import_attrs.rs` — dynamic `import()` with variables, import attributes
- `env.rs` — Environment variables, define, import.meta.glob
- `data.rs` — MDX, GraphQL, YAML, CSV, TSV, TOML
- `utils.rs` — Source maps, Web Worker import transforms
```
Source string
    │
    ├── Oxc Parser (SourceType from file extension)
    │       → AST (Program)
    │
    ├── Oxc SemanticBuilder
    │       → SymbolTable + ScopeTree
    │
    ├── Oxc Transformer (JSX, TS type stripping)
    │       → JsxRuntime::Automatic, import_source=react (react/jsx-runtime;
    │         react/jsx-dev-runtime in development)
    │       → Transformed AST
    │
    ├── Oxc Minifier (production only)
    │       → Dead code elimination, variable mangling
    │
    ├── Oxc Codegen (optional minify)
    │       → JavaScript string
    │
    └── Post-processing
            ├── Environment variable replacement (import.meta.env.PLEDGE_*)
            ├── Define replacement (compile-time constants from config.define)
            ├── import.meta.glob expansion (glob-based file imports for dynamic route/component discovery)
            ├── Dynamic import detection (Oxc AST ImportExpression visitor)
            ├── Web Worker transform (Worker + SharedWorker patterns, ?worker/?sharedworker suffixes)
            └── React Fast Refresh injection (dev mode, React only)
```

### Framework Adapters

PledgeStack is React only. Vue, Svelte and Astro single-file components were
removed in 0.5.0: `transform()` in `transform/mod.rs` fails on `.vue`,
`.svelte` and `.astro` files with an "unsupported" error. The CLI rejects
`framework` values `vue`, `svelte`, `solid`, `next`, `tanstack` and `astro`
(`unsupported_framework()` in `crates/cli/src/main.rs`). The Next.js and
TanStack adapter crates no longer exist.

#### PledgeStack (`crates/adapter-pledgestack/`)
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
- PostCSS pipeline: `@tailwind` directives, `@apply` expansion
- 80+ Tailwind utility class mappings
- CSS Modules: `*.module.css` scoped class names with blake3 content hashing (`generate_css_module_map`)

### Resolver (`crates/resolver/src/lib.rs`)
- The single resolution implementation — `pledgepack-core` depends on it and
  `BuildEngine::resolve` delegates to it via `engine::module_resolver`
  (aliases/extensions/conditions/workspace derived from `PledgeConfig`), so
  engine and tooling can no longer diverge
  (`crates/core/tests/resolver_conformance.rs` pins the contract)
- Resolution order: aliases (tsconfig + `resolve.alias`) → `imports`
  (`#subpath`) → relative → absolute → workspace packages → node_modules
- Package.json: `exports` (modern) → `module` → `main` → `browser`
- Exports conditions: `browser` > `import` > `module` > `require` > `default`
- Subpath patterns: `./utils/*` → `./utils/*.js`
- DashMap cache per (importer, specifier) pair; results are canonicalized

### Cache (`crates/cache/src/lib.rs`)
- `CacheKey`: struct of (`content_hash: u64`, `function_id`, `params_hash: u64`); the disk layer names entries by a blake3 hash of the bincode-encoded key
- `CacheEntry`: { code, source_map, deps, created_at }
- Memory: `DashMap<CacheKey, CacheEntry>` — sharded concurrent map
- Disk: `bincode` serialization to `node_modules/.pledge-cache/`
- `FunctionCache::new(dir, persist)` — controls disk persistence (`BuildEngine` uses `FunctionCache::open`)

### Optimizer (`crates/optimizer/src/lib.rs`)
- **Reachability**: BFS from entry modules, mark all reachable
- **Side effects**: Heuristic detection (top-level assignments, console.log, etc.)
- **Chunk types**: Entry, Vendor (node_modules), Async (dynamic `import()`), Shared (2+ entries)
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
- **On-demand transform**: Each HTTP request triggers full Oxc pipeline
- **AST-based import rewriting**: Oxc parser rewrites imports with string fallback (`./utils` → `./utils.js`)
- **Alias rewriting**: `@/components` → `/src/components` (resolve aliases)
- **Extension fallback**: `/src/utils.js` → resolves to `utils.ts` on disk
- **Import map injection**: Bare specifiers in `node_modules` resolved via import map in HTML
- **HTTPS support**: TLS via rustls + tokio-rustls (config: `https: { cert, key }`)
- **HMR**: native watcher (`watcher.rs`, `notify` fallback) → 100 ms debounce → WebSocket push to clients
- **CSS HMR**: CSS file changes send content via WebSocket, `<style>` tags updated in-place
- **Error overlay**: Transform errors sent via WebSocket with source context, file path, color-coded lines
- **Runtime error overlay**: `window.addEventListener('error')` and `window.addEventListener('unhandledrejection')` catch runtime browser errors and display them in the overlay with stack traces
- **Auto-open browser**: `open: true` config auto-opens default browser on dev server start via `opener` crate (cross-platform, handles WSL/sandboxed macOS)
- **Dev server proxy**: All HTTP methods (GET, POST, PUT, DELETE, PATCH) proxied via reqwest
- **WebSocket proxy**: `ws: true` on proxy config enables bidirectional WS proxying
- **Source maps**: `sourceMappingURL` comments appended to dev server responses
- **React Fast Refresh**: with the PledgeStack contract, modules that export only components register with `react-refresh/runtime` (served at `/__pledge_refresh_runtime.js`; boundaries from `crates/core/src/refresh.rs`). Otherwise a `window.__pledge_fast_refresh` hook re-imports the module
- **Web Workers**: `new Worker(new URL(...))` patterns + `?worker`/`?sharedworker` import suffixes transformed for dev
- **Dynamic imports**: Oxc AST `ImportExpression` visitor for accurate detection
- **Network URL display**: Local network IP address shown alongside localhost URL via `local-ip-address` crate (e.g., `→ Network: http://192.168.x.x:3000`)

### WASM Plugin Host (`crates/wasm-plugin-host/src/lib.rs`)
- **Wasmtime 48.0.2** engine loads `.wasm` plugin files (WASM Component Model, WIT contract `wit/world.wit` at v0.1.3)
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
- **Embedded JS runtime**: **QuickJS** (rquickjs 0.12.2)
- **Console support**: `console.log()` injected for plugin debugging; the plugin realm exposes only the ECMAScript intrinsics plus `console`
- **Plugin parsing**: Scans JS/TS source for hook definitions, evaluates source in JS context
- **Hook execution**: `transform()` hook calls JS function and parses JSON result
- **Build lifecycle**: `buildStart()` / `buildEnd()` / `generateBundle()` called during build
- **Content-addressed transform caching**: `BuildEngine::plugin_transform_cache: HashMap<[u8; 32], …>` in `crates/core/src/engine.rs`, keyed by blake3 of (plugin fingerprint, module id, code)
- **Build integration**: with the CLI feature `js-plugins` (not in the default build; without it a build with configured `plugins` fails), the CLI creates a `JsPluginHost` and passes it to the engine through the `PluginHooks` trait (`crates/core/src/plugin_hooks.rs`)

### Plugin System Security (`crates/core/src/plugin_system.rs`)
- **Rich error messages** (G12.16): `SourceError` with source context, line numbers, caret pointers, and `SuggestedFix` suggestions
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
- **File loading**: `.env` → `.env.local` → `.env.[mode]` → `.env.[mode].local` (highest precedence last)
- **Variable expansion**: `${VAR}` syntax for referencing other env vars
- **Injection**: `import.meta.env.PLEDGE_*` replaced in code during transform
- **Built-in vars**: `PLEDGE_DEV`, `PLEDGE_PROD`, `PLEDGE_MODE`, `MODE`, `DEV`, `PROD`, `SSR`
- **Type generation**: `generate_dts()` produces `pledge-env.d.ts` with typed `ImportMetaEnv` interface

### HTML Processing (`crates/core/src/html.rs`)
- **Parsing**: Extracts `<script type="module">` src, `<link rel="stylesheet">`, `<link rel="modulepreload">`, `<title>`, `<meta>` tags
- **Production HTML**: Replaces script src with hashed filenames, injects CSS `<link>` tags
- **HTML minification**: `minify_html()` removes comments, collapses whitespace, strips redundant spaces
- **Default generation**: `generate_default_html()` creates `index.html` with entry script and title

### Source Maps (`crates/core/src/transform/utils.rs`)
- **V3 format**: Source maps with `sourcesContent` for debugging
- **Dev + production**: Generated in both modes

### Dependency Pre-Bundling (`crates/core/src/dep_bundler.rs`)

> Dev-server only — production builds resolve `node_modules` through the
> normal resolver + optimizer pipeline. `DepBundler::pre_bundle` runs at
> server startup.

- **Scanning**: Recursively scans source files for bare (non-relative) imports
- **CJS → ESM**: Generates ESM interop wrappers for CommonJS modules
- **Resolution**: Reads `package.json` `module`/`main` fields, prefers ESM
- **Output**: Pre-bundled deps written to `node_modules/.pledge-deps/`

### Parallel Transforms (`crates/core/src/engine.rs`)
- **Rayon**: `transform_modules_parallel()` uses `rayon::par_iter` for multi-core processing
- **Batch**: All modules transformed in parallel, errors propagated

### Compression (`crates/core/src/compression.rs`)
- **Gzip**: gzip via `flate2` — `.gz` files for JS, MJS, CSS, HTML, JSON, SVG, WASM
- **Brotli**: Brotli via the `brotli` crate — `.br` files generated alongside gzip
- **Stats**: File count, original/compressed sizes, compression ratios

### Node.js Polyfills (`crates/core/src/polyfills.rs`)
- **20 built-in modules**: buffer, process, path, crypto, stream, util, events, url, os, fs, http, https, net, tls, zlib, querystring, string_decoder, timers, assert, child_process
- **Browser-safe**: Minimal ESM-compatible polyfills using Web APIs (Web Crypto, TextEncoder, fetch, etc.)
- **node: prefix**: Supports both `import 'path'` and `import 'node:path'` specifiers

### Define / Compile-Time Constants (`crates/core/src/transform/env.rs`)
- **Constant replacement**: Replace identifiers with literal values at build time
- **Type inference**: Automatically wraps strings, preserves numbers/booleans
- **Config**: `define: { 'process.env.NODE_ID': '"production"' }`

### import.meta.glob (`crates/core/src/transform/env.rs:expand_import_meta_glob`)
- **Glob-based file imports**: `import.meta.glob('./pages/*.tsx')` expanded at transform time
- **Lazy mode**: Default — returns object mapping paths to `() => import('./pages/Home.tsx')` dynamic import functions
- **Eager mode**: `{ eager: true }` — returns object mapping paths to directly imported modules
- **Query support**: `?raw` query returns file content as string, `import` filter for import-only
- **Recursive wildcards**: `**` for recursive directory matching (e.g., `./components/**/*.tsx`)
- **Path keys**: Object keys are the matched file paths relative to the importing module

### Library Mode (`crates/core/src/config.rs`)
- **Multiple formats**: ESM, CJS, UMD, IIFE output formats
- **External dependencies**: Mark packages as external (not bundled)
- **Type declarations**: Optional `.d.ts` generation

### Build Profiling (`crates/core/src/pipeline.rs`)
- **Per-phase timing**: Parse + Transform, Optimize, Emit phases timed individually
- **Total build time**: End-to-end build duration reported
- **Enable**: `pledgepack build --profile` or `profile: true` in config

### Edge Output (`crates/core/src/edge.rs`)
- **Cloudflare Workers**: Service Worker format with `fetch` handler + `wrangler.toml`
- **Vercel Edge**: Edge function format with `config.runtime = 'edge'` + `vercel.json`
- **Deno Deploy**: `Deno.serve()` format + `deno.json`

### Build Analyzer (`crates/core/src/analyzer.rs`)
- **Per-module**: Original + transformed sizes, dependencies, module kind
- **Chunks**: Modules grouped by directory with size summaries
- **Duplicates**: Same module name in different paths flagged
- **HTML report**: `pledgepack analyze` serves interactive HTML at `localhost:4200`

### Transform Optimizations (`crates/core/src/transform_optimizations.rs`)
Library functions only: nothing in the build or dev server calls this module
(see "Transform Optimizations Pipeline" below).
- **WASM target compilation**: `?wasm` import suffix detects WASM modules and generates JS glue code
- **Tree shaking with side-effects**: `analyze_side_effects()` checks for global writes, DOM access, console calls
- **Cross-chunk variable hoisting**: `analyze_cross_chunk_hoisting()` tracks variables imported across chunks
- **CSS tree shaking**: `extract_used_class_names()` finds className/class/:class attributes including template literals; `shake_css()` filters unused CSS rules
- **Dead code elimination**: `eliminate_dead_code()` handles `if (false)`, `if (true)`, strict comparisons, typeof checks
- **Constant folding**: `fold_constants()` handles numeric, string, boolean, and typeof expression folding
- **Optional chaining optimization**: `optimize_optional_chaining()` simplifies redundant null checks
- **Module-level memoization**: `ModuleTransformCache` with blake3 content + config hash keys and LRU eviction

### CSS Features (`crates/core/src/css_features.rs`)
- **CSS `@layer` management**: `parse_layers()` detects and orders cascade layers
- **Container queries polyfill**: `polyfill_container_queries()` for older browser support
- **Critical CSS extraction**: `extract_critical_css()` finds above-the-fold selectors; `inline_critical_css()` inlines into HTML
- **CSS source maps**: `generate_css_source_map()` maps output to original `.scss`/`.less`/`.css`

### CSS-in-JS (`crates/core/src/css_in_js.rs`)
- **Compile-time extraction**: styled-components, emotion, vanilla-extract patterns
- **JS object to CSS**: `js_object_to_css()` converts JS style objects to CSS declarations
- **Template literal extraction**: Parses tagged template literals for CSS content

### Tailwind v4 (`crates/core/src/tailwind_v4.rs`)
- **Directive support**: `process_tailwind_v4()` handles `@theme`, `@utility`, `@variant` in Rust (it does not use Tailwind's Oxide engine)
- **Theme detection**: `TailwindV4Theme::detect_in_project()` checks common CSS entry files for `@theme` or `@import "tailwindcss"`, and `package.json` for the v4 plugins
- **Utility generation**: Dynamic utility class generation from theme tokens

### Asset Pipeline (`crates/core/src/asset_pipeline.rs`)
- **MDX compilation**: `compile_mdx()` — Markdown + JSX with frontmatter extraction
- **GraphQL loading**: `parse_graphql()` + `graphql_to_module()` with TypeScript type generation
- **YAML/CSV/TSV imports**: Typed named exports from data files
- **Image format auto-selection**: `select_image_format()` + `generate_picture_element()` for WebP/AVIF
- **Audio/video assets**: URL exports with metadata
- **PDF assets**: Inline base64 support
- **Asset manifest**: `AssetManifest` with content-hashed output paths

### Plugin System (`crates/core/src/plugin_system.rs`)
- **Hot reload**: `PluginHotReloader` watches plugin files and reloads without restart
- **WASM sandboxing**: `SandboxLimits` (memory, CPU time) + `SandboxedFs` (filesystem access control)
- **Dependency resolution**: `PluginDependencyResolver` with import maps for npm packages in WASM sandbox
- **Lifecycle hooks**: `LifecycleHookRegistry` — `watchStart`, `watchChange`, `watchEnd`, before/after transform/build
- **Parallel execution**: `execute_parallel_transforms()` via rayon thread pool
- **Rich error messages** (G12.16): `SourceError` with source context, caret pointers, `SuggestedFix` suggestions
- **Plugin signing** (G12.35): `PluginSignature` + `PluginSigningVerifier` for signature verification
- **Capability audit** (G12.36): `PluginCapability` + `CapabilityAuditor` with approval/denial logic

### Ecosystem & Extensibility (`crates/core/src/ecosystem.rs`)
- **Plugin presets** (#94): `builtin_presets()` returns 2 built-in presets (react, tailwind); `apply_presets()` merges plugin lists and config defaults; community presets via `pledgepack-preset-*` npm packages
- **Custom transformer pipeline** (#97): `build_pipeline()` constructs ordered transform steps with custom insertion; `TransformStep` tracks built-in vs custom steps; `replaceDefault` flag for full pipeline replacement
- **Workspace-aware resolution** (#98): `detect_workspace()` auto-detects npm/pnpm/yarn workspaces from package.json, pnpm-workspace.yaml, or lerna.json; `resolve_workspace_import()` resolves bare specifiers to local packages via exports/module/main fields
- **Cross-package HMR** (#99): `HmrDependencyMap` maps files↔packages; `build_hmr_map()` scans workspace source files; `compute_hmr_set()` computes HMR propagation set including reverse dependencies
- **Shared build cache** (#100): `resolve_shared_cache_dir()` returns workspace root `.pledge/cache/` for cross-package cache sharing

### Output Distribution (`crates/core/src/output_distribution.rs`)
- **Performance budgets**: `check_budget()` enforces per-entry and per-chunk size limits
- **Bundle size diff**: `diff_snapshots()` + `format_diff_report()` with regression detection
- **Source map explorer**: `build_source_map_tree()` + `generate_explorer_html()` with interactive treemap
- **Multi-format output**: `generate_multi_format()` — ESM, CJS, IIFE, UMD for library mode

### Service Worker (`crates/core/src/service_worker.rs`)
- **Service worker generation**: Precaching strategies (cache-first, network-first, stale-while-revalidate)
- **Per-route caching** (#113): `sw: { caching: [{ pattern: '/api/*', strategy: 'network-first' }] }` config generates `sw.js`
- **Web App Manifest**: `generate_manifest()` produces manifest.json with icons, theme, display mode

### Advanced Features (`crates/core/src/advanced.rs`)
- **Environment-Specific Builds** (#117): `--env staging` loads `.env.staging`, injects `process.env.*` defines
- **Post-Build Hooks** (#118): Sitemap generation, HTML meta tag injection (viewport, description, charset)
- **Conditional Exports** (#119): Custom `package.json` exports conditions via `exports: { conditions: [...] }` config
- **Build Concurrency** (#120): `build: { parallel: N }` config, auto-detects CPU cores, capped at 16

### LSP Server (`crates/core/src/lsp_server.rs`)
- **Import resolution**: `extract_import_path()` parses import/require statements
- **Go-to-definition**: Resolves module specifiers to file paths
- **Diagnostics**: Real-time error reporting with `DiagnosticSeverity`
- **Hover info**: Type and documentation on hover
- **Document symbols**: `SymbolKind` enumeration for outline view

### Migration Tooling (`crates/core/src/migrate.rs`)
- **Config migration**: `migrate_config()` from Vite/webpack/CRA/Next.js to `pledge.config.ts`
- **Static evaluation**: source configs are parsed with Oxc and folded to JSON (`js_config.rs`) — never executed. Values that need a runtime (`path.resolve`, function calls) are kept as `$call`/`$expr` markers and produce explicit warnings in the migration output.
- **Field mapping**: entry, `base`, `define`/`DefinePlugin`, aliases, `server.port`/`open`/`https`/`proxy`, `build.outDir`/`sourcemaps`, `HtmlWebpackPlugin`/`MiniCssExtractPlugin` → html/CSS extraction equivalents; `render_config_ts()` renders the result as `pledge.config.ts`
- **Framework detection**: framework plugins in the source config (e.g. `@vitejs/plugin-react`) set the `framework` field
- **Dry run**: `--dry-run` flag shows what would be migrated without writing files

### Incremental Build Graph (`crates/core/src/module_graph.rs`)
- **Content-hash change detection**: Only rebuild changed modules and transitive dependents
- **Persistent serialization**: `SerializableModuleGraph` saves/loads via bincode to `module_graph.bin`

### Remote Cache (`crates/cache/src/remote.rs`)
- **S3/GCS/HTTP backends**: `RemoteCache` with automatic fallback
- **3-tier cache**: Memory → disk → remote, integrated in `BuildEngine`
- Compiled only with the cache feature `remote` (CLI feature `remote-cache`)

### Git Cache Invalidation (`crates/cache/src/git_cache.rs`)
- **Git tree hashes**: `GitCacheInvalidator` uses `git ls-files` and `git rev-parse HEAD^{tree}`
- **Faster invalidation**: Tree hash comparison instead of per-file content hashing

### Dev Server Optimizations (`crates/dev-server/src/`)
- **Native file watcher** (`watcher.rs`): Platform-specific inotify/FSEvents/ReadDirectoryChangesW
- **HMR partial updates** (`hmr_diff.rs`): Line-level diff via `similar` crate (Myers algorithm) pushed through WebSocket
- **Cold boot optimization** (`lazy_pipeline.rs`): Deferred Oxc/Lightning CSS initialization
- **Middleware chain** (`middleware.rs`): Configurable request processing pipeline
- **fs_guard / origin_guard**: dev-server file-serving security — deny-lists, symlink and 8.3-shortname tricks, and Origin header checks against DNS-rebinding

### Observability & Monitoring (#101–#105)
- **Bundle size budget CI** (`crates/core/src/budgets.rs`): `pledgepack build --check-budgets` flag verifies total bundle size, per-chunk size, chunk count, and per-entry budgets. Exits non-zero on violations. Emits GitHub Actions `::error` annotations when `GITHUB_ACTIONS` env is set.
- **Performance regression detection** (`crates/core/src/bench.rs`): `pledgepack bench --baseline <ref>` compares the median of 5 production builds against the stored result for `<ref>` and prints a regression report. `--threshold` sets the regression percentage (default 10%). Every run records its median in `.pledge/bench.json` under the current short git commit hash.
- **Module dependency graph** (`crates/core/src/analyzer.rs`): `pledgepack analyze --graph` generates force-directed graph HTML drawn on a canvas. Circular dependencies detected via DFS and highlighted in red. Legend distinguishes entry, CSS, module, and circular nodes.
- **Build event webhooks** (`crates/core/src/webhooks.rs`): `webhooks: { onBuild: URL, onError: URL }` config sends POST requests after builds. Auto-detects Slack and Discord webhook URL formats and generates appropriate message payloads. Custom headers supported via `webhooks.headers`.

### Internationalization & Accessibility (#106–#109)
- **i18n-aware bundling** (`crates/core/src/i18n.rs`, core feature `i18n`, enabled by the CLI feature `extras`): `i18n: { locales: [...], defaultLocale: 'en', messagePattern: './messages.${locale}.json' }` config enables locale-based bundle splitting. Transforms `${locale}` import patterns into runtime locale detection shims (`navigator.language`, falling back to `defaultLocale`).
- **RTL CSS auto-generation** (`crates/core/src/rtl.rs`): `css: { rtl: 'auto' }` config auto-generates RTL CSS from LTR stylesheets using CSS logical properties. Converts `margin-left` → `margin-inline-start`, `padding-right` → `padding-inline-end`, `text-align: left` → `text-align: start`, and 20+ other physical-to-logical mappings. Written as `<name>.rtl.css` next to each CSS file, scoped with `[dir="rtl"]`.
- **Accessibility linting** (`crates/core/src/a11y.rs`): `a11y: { enabled: true, failOnError: true }` config checks HTML output for missing `alt` attributes on images, missing ARIA labels on interactive elements, insufficient color contrast, missing `<html lang>`, missing `<title>`, and form inputs without labels. Exits non-zero when `failOnError` is true and errors are found.
- **Build-time string obfuscation** (`crates/core/src/encrypt.rs`): `encrypt: { keys: ['API_KEY'], key: '<hex>' }` config XOR-obfuscates the configured string values and base64-encodes them. Injects a runtime `__pledge_decrypt()` shim. The key ships in the same bundle, so this is obfuscation, not encryption: it does not keep secrets.

### Advanced CSS, Security & Performance (#66–#84)
- **Advanced CSS** (`crates/core/src/css_advanced.rs`): CSS Modules `composes` directive parsing and cross-file resolution (#66). Automatic dark mode CSS generation from `prefers-color-scheme` or custom property inversion (#67). CSS custom property optimization — inline static vars, remove unused, minify names in production (#68). Scoped CSS for React with `data-v-xxxxx` attribute selectors (#69). CSS nesting polyfill verification via lightningcss (#70).
- **Performance** (`crates/core/src/performance.rs`): Route-based chunk splitting — `detect_routes()` scans app/pages, `split_by_routes()` in optimizer creates per-route chunks with shared extraction (#71). Module prefetch directives — `generate_prefetch_tags()` for `<link rel="modulepreload">` and `<link rel="prefetch">` (#72). CSS-in-JS runtime tree shaking — `strip_css_in_js_runtime()` removes styled-components/emotion/vanilla-extract runtime imports after static extraction (#73). WASM streaming compilation — `generate_wasm_streaming_code()` outputs `WebAssembly.instantiateStreaming()` with fallback (#74). Precompute module hash at transform time — `TransformOutput.content_hash` field (#75).
- **Security** (`crates/core/src/security.rs`): Subresource Integrity (SRI) — `inject_sri_into_html()` generates SHA-384 `integrity` attributes for script/link tags (#81). Content Security Policy — `CspGenerator` analyzes HTML and generates `_headers` file with CSP (#82). Dependency vulnerability scanning — `scan_vulnerabilities()` (`crates/core/src/doctor.rs`) checks dependencies against OSV.dev (results cached), integrated in `pledgepack doctor` (#83). License compliance — `scan_licenses()` reads node_modules package.json license fields, `check_license_compliance()` validates against whitelist/blacklist, integrated in `pledgepack doctor` (#84).

### Determinism & Verification (`crates/core/src/determinism.rs`)
- **Provenance tracking** (G11.6): `ProvenanceRecord` tracks input sources, environment, and tool versions for each build artifact. Enables reproducible builds by recording exact inputs.
- **Determinism lockfile** (G11.7): `DeterminismLockfile` serializes provenance records to a lockfile for build reproducibility verification across machines.
- **Formal verification** (G11.8): `CreusotVerificationConfig` for cargo-creusot integration — formal verification of task determinism properties.

### Task System Advanced Features (`crates/task-system/`, `crates/task-system-macros/`)
- **Zig hashing flag** (G2.14): `#[task]` macro emits a `__<NAME>_USE_ZIG_HASH` const; nothing reads it yet. `TaskId` is a 128-bit blake3 hash.
- **Generic task support** (G2.15): `#[task]` macro supports generic functions — type parameters included in TaskId computation via `type_to_string_generic()`.
- **Trait method tasks** (G2.16): `#[task]` macro supports trait method implementations — `self`/`Receiver` parameters handled correctly, excluded from task inputs.
- **Custom environment plugins** (G5.12): `EnvironmentPlugin` and `EnvironmentPluginRegistry` in `crates/task-system/src/environment.rs` — pluggable environment detection for task-aware builds.
- **Asset pipeline enhancements**: Font subsetting in `fonts.rs`, enabled via `build.fontSubsetting` (#76). SVG sprite `?sprite` suffix in `transform_asset()` (#77). Video poster frame extraction in `transform_video_asset()` — exports `poster` URL (#78). Responsive image srcset via `image.responsiveWidths` (#79). Asset inlining threshold via `build.assetsInlineLimit` (#80).

### Other Core Modules (`crates/core/src/`)
- **Scope hoisting** (`hoist.rs`): see "Scope Hoisting" above.
- **Syntax lowering helpers** (`runtime_helpers/`, ROADMAP-2 goal 128): when `build.target` (or browserslist) is older than the syntax a module uses, Oxc lowers it into calls to `@oxc-project/runtime/helpers/<name>`; the emitter registers embedded copies of every helper a chunk references (and their dependencies) as modules under that specifier.
- **Syntax check** (`syntax_level.rs`, goals 120/128): parses emitted code and reports syntax the target engines lack — an independent check that lowering happened.
- **CONTRACT-V3 client chunks** (`client_v3.rs`): chunk planning for policy entries (`runtime`, `route`, `island`) and dynamic imports of v3 client builds.
- **Build policy** (`policy.rs`, `policy_graph.rs`): the PledgeStack build policy and build diagnostics (CONTRACT §3–§4, CONTRACT-V3 §2), and the static import-graph checks it drives (capabilities, client secret leaks, server/client boundary).
- **Bundle report** (`bundle_report.rs`, goal 192): bundle analysis read from `__pledge_ps_manifest.json` and the chunk files next to it.
- **Export check** (`export_check.rs`): a static `import { x } from './mod'` whose name the target does not export fails the build instead of yielding `undefined`.
- **Diagnostics** (`diagnostics.rs`): turns Oxc parser errors into readable source diagnostics.
- **Source map composition** (`sourcemap_compose.rs`): composes a plugin `transform` map with the built-in transform's map.
- **Chrome trace profiling** (`profile.rs`, goal 147): `--profile=<file>` records build phases as Chrome trace events.
- **HTML injection** (`html_doc.rs`): structural helpers so injected tags land inside `<head>`/`<html>` (CONTRACT §6).
- **Plugin lockfile** (`plugin_lock.rs`, goal 184): `pledge plugin lock` writes `pledge-plugins.lock` (sha256 of each plugin and its `.sig.json`); when it exists, the build refuses unlisted or changed plugins.
- **Transparency log** (`transparency.rs`, goal 175): inclusion checks for release artifacts' Sigstore bundles.
- **ESTree** (`estree.rs`): Oxc AST → ESTree JSON for plugins.
- **AST pool** (`ast_pool.rs`): parse-once cache of pre-transform programs.
- Smaller helpers: `api.rs` (programmatic build/dev-server options), `config_validate.rs`, `detect.rs` (`detect_project`), `router.rs` (app-directory routes), `type_check.rs` (`--type-check`), `svg.rs`, `postcss.rs` (Tailwind config parsing), `css_frameworks.rs`, `prisma.rs`, `drizzle.rs` (schema parsing), `plugin_docs.rs`, `plugin_registry.rs`, `plugin_template.rs`, `plugin_types.rs`, `examples_gallery.rs`.
- `paths.rs` and `plugin_schema.rs` exist in the directory but are not declared in `lib.rs`, so they are not compiled.

---

# Build System

## `pledgepack build` Pipeline

```
1. Load config (pledge.config.ts → pledge.json → defaults; legacy pledge.config.js,
   pledge.config.mjs, pledge.config.json and .pledge.json still load with a
   deprecation warning)
2. Create BuildEngine with config
3. BuildEngine::build()
   ├── BFS from entry point (src/index.tsx)
   ├── For each module:
   │   ├── Resolve specifier → file path (Resolver)
   │   ├── Read file content (Zig pledge_io_read_file via C ABI)
   │   ├── Compute content hash (blake3)
   │   ├── Check memory cache (DashMap<u64, CachedOutput>)
   │   ├── If miss → check disk cache (FunctionCache/bincode)
   │   ├── If miss → transform:
   │   │   ├── Oxc Parser → AST
   │   │   ├── Oxc SemanticBuilder → symbols + scopes
   │   │   ├── Oxc Transformer → strip types, JSX → react/jsx-runtime calls
   │   │   ├── Oxc Codegen → JavaScript string
   │   │   ├── Env injection (import.meta.env.PLEDGE_* replacement)
   │   │   └── Source map generation (V3 with sourcesContent)
   │   ├── Store result in memory cache + disk cache
   │   ├── Extract imports → resolve → add to graph → enqueue
   │   └── Track stats (built vs cached)
   └── Return BuildResult { modules_built, modules_cached, duration_ms }
4. Run Optimizer
   ├── Tree shake (remove unreachable modules)
   ├── Split chunks (entry / vendor / shared)
   └── Return Vec<Chunk>
5. Emit to .pledge/
   ├── Scope-hoist each chunk (build.scopeHoist, default on): fold ES modules
   │   into one record per tree (crates/core/src/hoist.rs)
   ├── Lower each module's ESM into `__pp.def`/`__pp.req` records and wrap
   │   chunks in the `__pp` runtime (crates/core/src/bundle.rs) — dynamic
   │   `import()` resolves via `__pp.dyn` + `__pp_manifest.js`
   ├── Trim the runtime to the helpers some chunk calls (trim_runtime) and
   │   drop tree-shaken stub records no chunk names
   ├── Write each chunk as a content-hashed .js file
   ├── Generate index.html (with hashed asset references)
   ├── Generate manifest.json (chunk-id keyed entry-to-file mapping)
   ├── Generate source maps (per-chunk indexed maps merged from module maps)
   └── Scan emitted output for secrets (security.secretScan, on by default —
       recognized credentials fail the build)
6. Post-build steps:
   ├── Generate pledge-env.d.ts (if envDts enabled)
   ├── Process HTML entry point
   ├── Load JS plugins (buildStart hooks)
   ├── Generate edge bundle (if edgeTarget configured)
   ├── Generate service worker (if configured)
   ├── Generate Web App Manifest (if configured)
   ├── Check performance budgets (if configured)
   ├── Generate bundle size diff (if previous snapshot exists)
   ├── Multi-format output (if library mode configured — ESM/CJS/IIFE/UMD)
   ├── Check bundle size budgets (#102) — if --check-budgets flag or budgets.enabled
   ├── Lint HTML for accessibility (#108) — if a11y.enabled
   ├── Send build event webhooks (#105) — if webhooks.onBuild/onError configured
   ├── Inject SRI hashes (#81) — if security.sri enabled
   ├── Generate CSP _headers file (#82) — if security.csp == "auto"
   └── Compress output (gzip .gz + brotli .br files)
```

## Transform Optimizations Pipeline

During step 3 (transform), after the Oxc transform, `BuildEngine` applies:

```
1. i18n import transform (#106) — crate::i18n::transform_i18n_imports(): ${locale} patterns replaced with runtime locale detection shims (core feature `i18n`)
2. String obfuscation (#109) — crate::encrypt::encrypt_strings(): configured string values XOR + base64, runtime decrypt shim injected
```

`.wasm` modules go through `transform/assets.rs:transform_wasm()`. The
functions in `crates/core/src/transform_optimizations.rs`
(`shake_css`, `eliminate_dead_code`, `fold_constants`,
`optimize_optional_chaining`, `analyze_cross_chunk_hoisting`,
`ModuleTransformCache`) are not called from the build or the dev server;
dead-code elimination and constant folding in production come from the Oxc
minifier, and cross-module hoisting is `hoist.rs` (see Scope Hoisting).

## CSS Processing Pipeline

```
1. Lightning CSS — minification, nesting, autoprefixing
2. CSS Modules — scoped class names with blake3 content hashing
3. PostCSS / Tailwind — @tailwind directives, @apply expansion
4. Tailwind v4 — @theme, @utility, @variant directive processing
5. CSS-in-JS extraction — styled-components, emotion, vanilla-extract compile-time extraction
6. CSS @layer — cascade layer management and ordering
7. Container queries — polyfill for older browsers
8. Critical CSS — extract_critical_css() + inline_critical_css() for faster FCP
9. CSS source maps — generate_css_source_map() maps to original source
10. PostCSS plugin caching — blake3 content hash for incremental processing
11. RTL CSS auto-generation (#107) — if css.rtl is 'auto', generates [dir="rtl"] scoped CSS from LTR output using logical property mappings
12. Dark mode CSS (#67) — generate_dark_mode_css() auto-generates dark variants from prefers-color-scheme or custom property inversion
13. Custom property optimization (#68) — optimize_custom_properties() inlines static vars, removes unused, minifies names (production)
14. Scoped CSS for React (#69) — scope_css_with_attribute() adds data-v-xxxxx attribute selectors
15. CSS Modules composes (#66) — parse_composes() + strip_composes() for cross-file composition resolution
16. CSS-in-JS runtime tree shaking (#73) — strip_css_in_js_runtime() removes runtime imports after static extraction
```

## Asset Pipeline

```
MDX files        → compile_mdx() — Markdown + JSX with frontmatter
GraphQL files    → parse_graphql() + graphql_to_module() with TypeScript types
YAML/CSV/TSV     → transform_yaml() / transform_csv() / transform_tsv() with typed exports
Images           → select_image_format() — WebP/AVIF auto-selection, generate_picture_element()
                   Responsive srcset (#79) — image.responsiveWidths for custom breakpoints
                   Asset inlining (#80) — assets under build.assetsInlineLimit auto-inlined as base64
Audio/Video      → transform_audio_asset() / transform_video_asset() with URL exports
                   Video poster (#78) — transform_video_asset() exports poster URL alongside src
PDF              → transform_pdf_asset() with inline base64 support
SVG              → optimize_svg() + ?sprite suffix (#77) generates <symbol> sprite sheet
Fonts            → optimize_fonts() (#76) with FontSubsetConfig, enabled via build.fontSubsetting
WASM             → transform_wasm() (#74) with WebAssembly.instantiateStreaming() + SIMD auto-detection
All assets       → AssetManifest with content-hashed output paths
```

## Plugin System

```
1. Plugin discovery — scan configured plugin paths
2. Plugin loading — JS plugins via QuickJS (rquickjs 0.12.2) in `pledgepack build`;
   WASM plugins via wasmtime 48.0.2 in `pledgepack-wasm-plugin-host` (not wired into the build)
3. Hot reload — PluginHotReloader watches for file changes, reloads without restart
4. Sandboxing — SandboxLimits (memory, CPU time) + SandboxedFs (filesystem access)
5. Dependency resolution — PluginDependencyResolver with import maps for npm packages
6. Lifecycle hooks — LifecycleHookRegistry:
   ├── watchStart / watchChange / watchEnd (dev mode)
   ├── beforeTransform / afterTransform
   └── beforeBuild / afterBuild
7. Parallel execution — execute_parallel_transforms() via rayon thread pool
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
    import_source: jsx_import_source(config), // "react" for PledgeStack
  },
  typescript: {
    only_remove_type_imports: false,
  },
}
```

### JSX Runtime
- PledgePack uses the **automatic** runtime: `import { jsx } from "react/jsx-runtime"`
  (`react/jsx-dev-runtime` in development). React must be installed.
- `jsx_import_source()` still maps `framework: solid` to `solid-js` and `vue`
  to `vue`, but the CLI rejects those framework values.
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
- `sw: { cacheName: 'pledge-sw', offlineFallback: '/offline.html' }` config
- Generates `sw.js` in output directory during build

### Environment-Specific Builds (#117)
- `pledgepack build --env staging` loads `.env.staging` file
- Env vars injected as `process.env.*` defines at build time
- `NODE_ENV` resolved from env file or production flag
- Multiple environments without code changes: `.env.development`, `.env.staging`, `.env.production`

### Post-Build Optimization Hooks (#118)
- `run_post_build_hooks()` executes after build emit
- Generates `sitemap.xml` from HTML chunks
- Injects missing HTML meta tags: viewport, description, charset
- `PostBuildContext` provides output dir, HTML path, chunks, assets
- `PostBuildResult` reports sitemap generation, HTML modification, warnings

### Conditional Exports Resolution (#119)
- `exports: { conditions: ['production', 'browser'] }` config
- Custom conditions checked first, then defaults: browser > import > module > require > default
- Supports sugar form (`{ "import": "...", "require": "..." }`) and subpath patterns (`"./components/*"`)
- Wildcard `*` pattern matching in export keys
- `Resolver::with_conditions()` constructor for custom conditions

### Build Concurrency Control (#120)
- `build: { parallel: 4 }` config limits concurrent module transforms
- Auto-detects CPU cores via `std::thread::available_parallelism()` when not configured
- Capped at 16 threads maximum
- Uses dedicated rayon thread pool via `ThreadPoolBuilder::install()`
- Prevents OOM on large projects with many modules

### Dynamic Import Detection
- Oxc AST `ImportExpression` visitor for accurate detection
- String-based fallback if parsing fails
- Only relative specifiers (`./`, `../`) tracked for chunk splitting
- Stored in `TransformOutput.dynamic_imports` for optimizer use

### React Fast Refresh (Dev Mode)
- AST-based component detection using Oxc (function declarations, arrow functions with capitalized names)
- Injects `import.meta.hot.accept()` with component registration
- Component state preserved via `window.__pledge_fast_refresh` registry
- Only injected in development mode for React framework
- With the PledgeStack contract (`fast_refresh`), the dev server instead registers component-only modules with `react-refresh/runtime` (`crates/core/src/refresh.rs`, `/__pledge_refresh_runtime.js`)

### Define / Compile-Time Constants
- Replace identifiers with literal values at build time via `apply_define()`
- Config: `define: { 'process.env.NODE_ID': '"production"', '__VERSION__': '"1.0.0"' }`
- Type inference: strings wrapped in quotes, numbers/booleans preserved

### import.meta.glob
- Glob-based file imports for dynamic route/component discovery
- `import.meta.glob('./pages/*.tsx')` expanded at transform time via `expand_import_meta_glob()`
- **Lazy mode** (default): Returns `{ './pages/Home.tsx': () => import('./pages/Home.tsx'), ... }`
- **Eager mode**: `{ eager: true }` returns `{ './pages/Home.tsx': moduleObject, ... }`
- **Query support**: `?raw` returns file content as string, `import` filter for import-only
- **Recursive**: `**` wildcard for recursive directory matching (e.g., `./components/**/*.tsx`)
- Replaced at transform time in the JS transform pipeline after env variable replacement

### Node.js Polyfills
- 20 built-in module polyfills available when `nodePolyfills: true` in config
- Supports both `import 'path'` and `import 'node:path'` specifiers
- Browser-safe ESM polyfills using Web APIs (Web Crypto, TextEncoder, fetch, etc.)
- Modules: buffer, process, path, crypto, stream, util, events, url, os, fs, http, https, net, tls, zlib, querystring, string_decoder, timers, assert, child_process

## Caching

### Two-Tier Architecture
```
Request → Memory Cache (DashMap)
              Hit? → return cached output
              Miss? → Disk Cache (bincode)
                        Hit? → load into memory, return
                        Miss? → Transform
                                  → Store in memory + disk
```

### Cache Key
```rust
// crates/cache/src/lib.rs
pub struct CacheKey { content_hash: u64, function_id: String, params_hash: u64 }
// crates/core/src/engine.rs
make_key(content_hash, "transform", &(path, env_fingerprint))
```
- `content_hash`: hash of the file source (blake3-based)
- `function_id`: `"transform"` for module transforms
- `params_hash`: hash of (file path, env fingerprint)
- The in-memory cache uses `module_cache_key(content_hash, path, env_fingerprint)`,
  which also mixes in the module kind

### Cache Location
- Default: `node_modules/.pledge-cache/`
- Configurable via `pledge.config.ts`: `{ cache: { dir: '.pledge-cache', enabled: true } }`

### Cache Invalidation
- Content-based: File change → new content hash → cache miss → retransform
- Manual: `pledgepack cache clear` removes all disk cache files
- Automatic: Old entries are not garbage collected (future: TTL-based eviction)

## Production Output (`.pledge/`)

### File Structure
```
.pledge/
├── index.html            # Generated HTML shell (with hashed asset references)
├── entry-0.<hash>.js     # Wrapped chunk: __pp runtime (2 lines) + __pp.def records (one per module or hoisted tree)
├── entry-0.<hash>.js.map # Per-chunk source map (module maps merged into sections)
├── __pp_manifest.js      # Runtime manifest: module key → async chunk URL
├── manifest.json         # Chunk-id → output file mapping
└── ...                   # Vendor/shared/async chunks, CSS files, assets
```

### Compression Output
When `compressGzip` and/or `compressBrotli` are enabled in config:
```
.pledge/
├── index.html.gz           # Gzip compressed (flate2)
├── index.html.br           # Brotli compressed (brotli crate)
├── entry-0.<hash>.js.gz    # Gzip compressed chunk
├── entry-0.<hash>.js.br    # Brotli compressed chunk
└── ...
```
Compressible file types: `.js`, `.mjs`, `.css`, `.html`, `.json`, `.svg`, `.wasm`

### HTML Minification
- `minify_html()` removes HTML comments, collapses whitespace, strips redundant spaces between tags
- Applied during production builds for smaller HTML output

### Build Profiling
- Per-phase timing: Parse + Transform, Optimize, Emit phases timed individually
- Enable with `pledgepack build --profile` or `profile: true` in config
- Reports timing for each phase and total build duration

### Edge-Ready Output
When `edgeTarget` is configured, generates edge-function-compatible bundles:

| Target | Output File | Format |
|--------|-------------|--------|
| `cloudflare` | `worker.js` + `wrangler.toml` | Service Worker with `fetch` handler |
| `vercel` | `edge.js` + `vercel.json` | Edge function with `config.runtime = 'edge'` |
| `deno` | `mod.ts` + `deno.json` | `Deno.serve()` format |

### HTML Generation
The HTML processor (`crates/core/src/html.rs`) parses `index.html` as an entry point:
- Extracts `<script type="module">` src paths as entry points
- Extracts `<link rel="stylesheet">` and `<link rel="modulepreload">` hrefs
- Extracts `<title>` and `<meta>` tags
- In production: replaces script src with hashed filenames, injects CSS `<link>` tags
- HTML minification: `minify_html()` removes comments, collapses whitespace
- If no `index.html` exists, generates a default one with `generate_default_html()`

### Extension Mapping
- `.tsx` → `.js`
- `.ts` → `.js`
- `.jsx` → `.js`
- `.js` → `.js` (passthrough after transform)
- `.wc.tsx` / `.wc.jsx` → `.js` (plain TSX/JSX; web-component compilation was removed in 0.5.0)
- `.vue` / `.svelte` / `.astro` → rejected with an "unsupported" error (removed in 0.5.0)
- `.css` → `.css` (Lightning CSS processed)
- `.json` → `.js` (named + default exports)
- `.wasm` → `.js` (async instantiation wrapper)
- `.graphql` / `.gql` → `.js` (query string export)
- `.png`/`.jpg`/`.svg`/etc. → URL string export (or base64 if `?inline`)

### Asset Hashing
- Content hash (blake3) appended to filenames: `logo-a1b2c3d4.png`, `entry-0.4d2e7cdd.js`
- `manifest.json` generated mapping chunk ids to hashed output paths
- Enables long-term browser caching with cache busting

### Library Mode
- `LibraryConfig` with ESM, CJS, UMD, IIFE output formats
- External dependencies: mark packages as external (not bundled)
- Optional `.d.ts` type declarations generation
- Config: `library: { entry, formats, name, external, declarations }`

### Single-File Bundle
- `emit_single_file()` routes through the same wrapped-chunk emitter with a
  single entry chunk containing every module
- All imports inlined (no external chunk files) — `import()` targets resolve
  locally via `__pp.req` instead of loading a chunk

## Optimizer

### Tree Shaking
1. Start from entry module IDs
2. BFS through dependency graph
3. Mark all reachable modules
4. Unreachable modules are excluded from chunks

### Chunk Splitting
```
Entry chunks:  Entry module + exclusive dependencies
Vendor chunk:  All modules in node_modules/
Shared chunk:  Modules used by 2+ entry points
Route chunks:  Per-route modules (#71) — split_by_routes() extracts shared route modules
```
- **Route-based splitting (#71)**: `detect_routes()` scans app/pages directories, `split_by_routes()` creates per-route chunks with a shared chunk for modules used across routes
- **Module prefetch (#72)**: `generate_prefetch_tags()` creates `<link rel="modulepreload">` and `<link rel="prefetch">` based on route chunks and prefetch strategy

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

## Parallel Transforms

The engine supports parallel module transforms using rayon:
```rust
engine.transform_modules_parallel(modules: Vec<(ModuleId, ResolvedModule)>)
```
- Uses `rayon::par_iter` for multi-core processing
- All modules transformed in parallel
- Errors propagated (first error stops collection)
- Falls back to sequential if single module

## Dependency Pre-Bundling (dev server)

The dep bundler (`crates/core/src/dep_bundler.rs`) is used by the **dev
server** (bare imports resolve through an import map to `.pledge-deps`
URLs) — it no longer runs in the production build path, which bundles
`node_modules` deps through the normal chunk emit. It pre-bundles bare
imports:
1. Scans source files for bare (non-relative) import specifiers
2. Resolves each from `node_modules` via `package.json` `module`/`main` fields
3. Converts CJS modules to ESM with interop wrappers
4. Writes pre-bundled output to `node_modules/.pledge-deps/`

CJS → ESM interop wrapper:
```javascript
const __pledge_cjs_module = {};
const module = { exports: __pledge_cjs_module };
// ... original CJS code ...
export default module.exports;
```

## Environment Variable Injection

The env module (`crates/core/src/env.rs`) loads `.env` files and injects variables:

### File Loading Order (highest precedence last)
1. `.env`
2. `.env.local`
3. `.env.[mode]` (e.g., `.env.production`)
4. `.env.[mode].local` (e.g., `.env.production.local`)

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
The built-in test runner provides a Vitest-compatible testing experience using the **QuickJS** (rquickjs 0.12.2) embedded JS runtime. Tests are run without external dependencies (no Node.js, Jest, or Vitest required). It is built only with the CLI feature `extras` (`pledgepack-js-plugin-host/test-runner`).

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
    onError: 'https://discord.com/api/webhooks/...',
    headers: { 'Authorization': 'Bearer token' },
  },
});
```

- Auto-detects Slack vs Discord from URL format
- Slack: formatted as attachment with color-coded status, fields for duration/modules/bundle size
- Discord: formatted as embed with color, title, description, and fields
- Sent asynchronously after build completion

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

### RTL CSS Auto-Generation (#107)

```typescript
export default defineConfig({
  css: {
    rtl: 'auto',  // 'auto' | 'manual' | 'off' (default 'off'; only 'auto' generates files)
  },
});
```

When enabled, for each CSS file emitted, a corresponding `.rtl.css` file is generated:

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
    key: 'a1b2c3d4e5f6...',  // hex-encoded XOR key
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

## PledgeStack Framework Adapter

> **Boundary:** PledgePack is the bundler layer; PledgeStack is the framework
> layer. PledgePack handles route discovery and manifest generation — it does
> NOT handle SSR rendering, API route execution or middleware execution. See [CONNECTION.md](./CONNECTION.md) for the full
> responsibility split.

PledgeStack is a Next.js-like full-stack framework with a React frontend and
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

Detection walks up the directory tree looking for:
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
The dev server serves source files from `src/` with on-demand Oxc transforms. Unlike `pledgepack build` which pre-builds everything to `.pledge/`, the dev server transforms each file when requested by the browser.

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
   ├── Resolve file on disk (with extension fallback)
   │   └── /src/utils.js → tries .tsx, .ts, .jsx, .js, .mjs, .css, .json, .vue, .svelte
   ├── Read file content
   ├── Determine ModuleKind from extension
   ├── Oxc Transform:
   │   ├── Parse (SourceType from extension)
   │   ├── Semantic analysis (symbols + scopes)
   │   ├── Transform (JSX → react/jsx-dev-runtime calls, TS → strip types)
   │   └── Codegen (JavaScript output)
   ├── Rewrite imports: "./utils" → "./utils.js"
   ├── Inject HMR boundary: import.meta.hot.accept()
   └── Return with Content-Type: application/javascript
```

### Import Rewriting

The browser's ES module loader requires file extensions in import specifiers. Pledge uses Oxc AST-based rewriting with string fallback:

| Source import | Rewritten to |
|---------------|-------------|
| `import { foo } from "./utils"` | `import { foo } from "./utils.js"` |
| `import { bar } from "../helpers"` | `import { bar } from "../helpers.js"` |
| `import { x } from "@/components"` | `import { x } from "/src/components"` (alias rewriting) |
| `import React from "react"` | Resolved via import map (dep pre-bundling) |
| `import('./lazy')` | `import('./lazy.js')` (dynamic import rewriting) |

### Extension Fallback

When the browser requests `/src/utils.js` (because import rewriting added `.js`), the dev server:
1. Checks if `utils.js` exists on disk → no
2. Tries `utils.tsx` → no
3. Tries `utils.ts` → yes! Serves transformed `utils.ts`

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
- Relative specifiers get `.js` extension: `import('./lazy')` → `import('./lazy.js')`
- String-based fallback if parsing fails
- Dynamic imports collected in `TransformOutput.dynamic_imports` for future code splitting
- Async chunks can be loaded on-demand by the browser

### HTML Shell

The dev server generates HTML with:
- `<div id="root">` mount point
- `<script type="module" src="/src/index.tsx">` entry point
- WebSocket HMR client script
- **Error overlay**: Full-screen overlay with error message, file path, source context, and color-coded line numbers
- **CSS HMR**: `updatePledgeCSS()` and `fetchPledgeCSS()` functions for injecting/updating `<style>` tags
- **Auto-reconnect**: WebSocket reconnects with exponential backoff on disconnect

### React

There is no React shim. JSX compiles to `react/jsx-runtime` imports, so the
project must install `react`; bare imports resolve through the dev import map.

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
     "path": "/src/index.tsx"
   }
        │
        ▼
   Client-side: reloads the changed script tag
   with ?t=timestamp cache buster
```

### File Watcher
- **Implementation**: `crates/dev-server/src/watcher.rs` — native OS APIs, falling back to the `notify` crate
- **Scope**: Recursive watch on project root
- **Debounce**: 100ms to batch rapid saves (e.g., format-on-save + content change)
- **Filter**: `WatcherConfig::default()` watches `.ts`, `.tsx`, `.js`, `.jsx`, `.css`, `.json`, `.vue`, `.svelte`, `.scss`, `.less`, `.html`, `.astro`

### WebSocket Protocol
- **Endpoint**: `ws://localhost:3000/__pledge_hmr`
- **Connection**: Client connects on page load
- **Messages**:
  - `{ "type": "connected", "message": "Pledge HMR connected" }` — on connect
  - `{ "type": "update", "path": "/src/index.tsx" }` — on JS/TS file change
  - `{ "type": "update", "path": "/src/style.css", "css": "..." }` — on CSS file change (with content)
  - `update` messages may also carry `deps` (cascading updates), `diff` (line diff from `hmr_diff.rs`) and `moduleMap` (CSS Modules)
  - `{ "type": "error", "message": "...", "file": "...", "source": "..." }` — on transform error
  - `{ "type": "server-reload", "path": "...", "message": "Server code changed — reloading..." }` — on server-only file change
  - `{ "type": "server-reload-complete", "path": "...", "message": "Server code reloaded successfully" }` — sent 100 ms after `server-reload`
  - `pledge:`-prefixed messages (for example `pledge:update`) — PledgeStack contract events

### Client-Side HMR
Simplified; the full client is `crates/dev-server/src/hmr_client.js`. It also
runs `import.meta.hot.accept` callbacks, handles CSS Modules and cascading
`deps`, and shows the server-reload banner.
```javascript
const ws = new WebSocket('ws://' + location.host + '/__pledge_hmr');
ws.onmessage = (event) => {
    const data = JSON.parse(event.data);
    if (data.type === 'update') {
        if (data.css) {
            // CSS HMR: update <style> tag in-place
            updatePledgeCSS(data.path, data.css);
        } else {
            // JS HMR: reload the changed script
            const links = document.querySelectorAll('script[src="' + data.path + '"]');
            links.forEach(link => {
                const newLink = document.createElement('script');
                newLink.type = 'module';
                newLink.src = data.path + '?t=' + Date.now();
                link.replaceWith(newLink);
            });
        }
    } else if (data.type === 'error') {
        // Show error overlay with source context
        showPledgeError(data.message, data.file, data.source);
    }
};
```

### HMR Boundary Injection

For `.ts`, `.tsx`, `.js`, `.jsx` files, the dev server appends:
```javascript
// HMR boundary
if (import.meta.hot) {
    import.meta.hot.accept();
}
```

This allows modules to accept updates without full page reloads.

### React Fast Refresh

For React components in development mode, there are two paths:

1. **PledgeStack contract (`fast_refresh`)**: `crates/core/src/refresh.rs`
   decides whether a `.tsx`/`.jsx` module is a refresh boundary (it exports
   only PascalCase components). Boundary modules register their components
   with `react-refresh/runtime`, loaded from `/__pledge_refresh_runtime.js`.
   React Refresh keeps component state. Other modules trigger a full reload.
2. **Otherwise**: `transform/js.rs` appends a hook that, on update, calls
   `window.__pledge_fast_refresh(name, reload)`, and `reload` re-imports the
   module. This path does not preserve component state.

```javascript
// Appended by crates/core/src/transform/js.rs (path 2)
if (import.meta.hot) {
  import.meta.hot.accept(() => {
    if (typeof window !== 'undefined' && window.__pledge_fast_refresh) {
      window.__pledge_fast_refresh('App', () => import(import.meta.url));
    }
  });
}
```

### Framework-Specific Dev Support

| Framework | Dev Features |
|-----------|-------------|
| **React** | Fast Refresh, AST-based component detection, automatic JSX runtime (`react/jsx-dev-runtime`) |

Solid, Vue, Svelte and Astro are not supported (removed in 0.5.0).

## Error Overlay

The dev server includes an in-browser error overlay for transform errors and runtime errors:

### Transform Errors
- **Source context**: Shows the error line with surrounding code (5 lines before/after)
- **Color-coded**: Line numbers in gray, error line highlighted in red
- **File path**: Full file path displayed at top of overlay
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
  "message": "Unexpected token in expression: '...'",
  "file": "/src/index.tsx",
  "source": "line 1\nline 2\nline 3 (error)\nline 4\nline 5"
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
2. CSS content is read and included in the HMR WebSocket message
3. Client-side `updatePledgeCSS(path, css)` function:
   - Finds the existing `<style id="__pledge_style_<path>">` tag (non-alphanumerics in the path become `_`)
   - If found: replaces its `textContent` with new CSS
   - If not found: creates a new `<style>` tag and appends to `<head>`
4. No page reload needed — styles update instantly

## Server-Only Hot Reload

When `serverEntry` is set in config, or a common server directory exists, the dev server classifies changes to server-only files and shows a reload banner in connected clients. It only sends two WebSocket messages; it does not start, stop or restart any server process. This is separate from the PledgeStack route manifest, whose `server_entry` field is always `null`.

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

When HTTPS is configured, the dev server serves over TLS, enabling testing of Secure Context APIs (Service Workers, Web Crypto, etc.).

## Import Map Injection

Bare specifiers (e.g., `import React from 'react'`) are resolved via import maps:
- Dep pre-bundler scans source files for bare imports
- Resolves from `node_modules` via `package.json` `exports`/`module`/`main` fields
- Generates import map injected into HTML `<script type="importmap">`
- Pre-bundled deps written to `node_modules/.pledge-deps/`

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
- Hop-by-hop headers are stripped from the proxy response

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
- **No line limit**: Previous 200-line LCS cap removed — `similar` handles any file size efficiently
- **`is_small()` heuristic**: Only sends diff for small changes, falls back to full replacement for large changes
- **WebSocket transport**: Diff sent as the `diff` field (`LineDiff { ops, old_lines, new_lines }`) of an `update` message
- **Reduced bandwidth**: Only changed lines transmitted instead of full module

### Cold Boot Optimization (`crates/dev-server/src/lazy_pipeline.rs`)
- **Deferred initialization**: Oxc parser and Lightning CSS only initialized on first request
- **Dirty dependency tracking**: Only re-transforms modules whose dependencies changed
- **Lazy pipeline**: Transform pipeline components loaded on-demand

### HTTP Compression
- `tower-http` `CompressionLayer` with gzip and Brotli at the `Fastest` quality level, for HTTP responses
- The HMR WebSocket has no per-message-deflate (axum's upgrade API does not negotiate it; see STATUS.md)

### Multi-Entry Dev Server
- `detect_entries()` uses `htmlEntry` from config, or auto-detects HTML files in the project root and `src/`
- Each HTML entry gets independent HMR context
- Per-entry routes registered dynamically

### Middleware Chain (`crates/dev-server/src/middleware.rs`)
- Configurable middleware pipeline for request processing
- `MiddlewareFn` parsed from config (auth, logging, headers, CORS, rewrites)
- Middleware executed before module serving
- CORS and rewrite helpers built-in

### On-Demand Dependency Optimization
- Import patterns tracked per-module in `DevServerState`
- Re-optimizes dependencies only when import patterns change
- Not on every server start — faster cold boots

## Network URL Display

The dev server displays the local network URL alongside localhost, so you can test on other devices:

```
  → Local:    http://localhost:3000
  → Network:  http://192.168.1.42:3000
```

- Uses `local-ip-address` crate to detect the machine's network IP
- Shown for both HTTP and HTTPS dev servers
- Useful for testing on mobile devices, other machines, or VMs on the same network
