# PledgePack ↔ PledgeJS — Architecture Connection

## Project Split

### PledgePack (Bundler / Build Tool)
- **Role:** Framework-agnostic bundler, dev server, and build tool (like Turbopack/esbuild/SWC)
- **Repository:** `https://github.com/pledgeandgrow/pledgepack`
- **npm package:** `pledgepack` (repo version <!-- pkg-version -->`0.6.1`<!-- /pkg-version -->)
- **Binary:** Native Rust binary (`pledge.exe` / `pledge`) distributed via GitHub Releases + postinstall download
- **Language:** Rust and Zig (Oxc parser, Lightning CSS; QuickJS for JS plugins and `pledgepack test` only in builds with the `js-plugins` / `extras` Cargo features, which the npm binary leaves out; the wasmtime WASM plugin host is a library crate the CLI does not load yet, see [PLUGINS.md](PLUGINS.md))
- **CLI:** `pledgepack dev`, `pledgepack build`, `pledgepack serve`, `pledgepack preview`, `pledgepack test`, `pledgepack analyze`, `pledgepack init`, `pledgepack migrate`, `pledgepack doctor`, `pledgepack bench`, `pledgepack cache`, `pledgepack clean`, `pledgepack config`, `pledgepack update`, `pledgepack why`, `pledgepack schema`, `pledgepack generate-env-types`, `pledgepack completions`, `pledgepack manpages`, `pledgepack playground`, `pledgepack explain`, `pledgepack verify-dist`, `pledgepack env` (`audit`/`example`), `pledgepack hooks` (`install`/`run`), `pledgepack plugin` (`create`/`docs`/`install`/`keygen`/`list`/`lock`/`revoke`/`search`/`sign`)

### PledgeJS (React Framework)
- **Role:** Opinionated React framework with SSR/SSG/RSC, file-based routing, API routes (like Next.js is to Turbopack)
- **Repository:** `https://github.com/pledgeandgrow/pledgejs` (monorepo; local checkout `pledgestack/pledgejs`)
- **npm packages:** `pledgestack` (version `0.6.0`) and `create-pledge-app` (`0.4.0`). The other packages under `packages/` (31 in all) are private and are bundled into `pledgestack`, which exposes them as subpaths such as `pledgestack/kit`
- **Language:** TypeScript/JavaScript (depends on pledgepack binary)
- **CLI:** `pledge dev`, `pledge build`, `pledge start`, plus `init`, `add`, `verify`, `doctor`, `typecheck`, `typegen`, `upgrade`, `deploy`, `clean` and more (`pledge --help` lists all). `dev`/`build` spawn the compiled `pledgepack` binary directly by resolved path, not via a shell command (see "CLI Command Mapping" below)

---

## Dependency Relationship

```
User installs pledgestack (framework)
  └── pledgestack depends on pledgepack (bundler)
       └── pledgepack postinstall downloads native binary from GitHub Releases
```

**pledgestack `package.json`:**
```json
{
  "dependencies": {
    "pledgepack": "^0.6.1"
  }
}
```

> **Contract v3** (`CONTRACT-V3.md` in the parent `pledgestack/` workspace:
> policy v2, manifest v3, diagnostics v2) needs pledgepack 0.5.0 or later.
> PledgeJS refuses an older package or binary (`MIN_PLEDGEPACK_VERSION` in
> `packages/bundler-pledgepack/src/binary-resolver.ts`). PledgePack still
> accepts a v1 policy and then writes manifest v2
> ([docs/CONTRACT.md](CONTRACT.md)).
>
> `PLEDGEPACK_BINARY` makes PledgeJS use another binary, for example a local
> build; `PLEDGEPACK_BINARY_SHA256` pins its digest. The range above is
> checked against `package.json` by `connection_doc_matches_package_version`.

---

## Responsibility Split

| Concern | PledgePack | PledgeJS |
|---------|-----------|----------|
| Module bundling | Yes | |
| Tree shaking / code splitting | Yes | |
| Dev server (HTTP, WebSocket, HMR) | Yes | |
| Transform pipeline (JS/TS/JSX/CSS) | Yes | |
| Asset pipeline (images, fonts, SVG; image encoders need the `images` feature) | Yes | |
| Plugin system (JS via QuickJS, `js-plugins` feature; WASM host as a library, not loaded by the CLI) | Yes | |
| Output formats (ESM, CJS, IIFE, edge) | Yes | |
| Source maps | Yes | |
| CSS processing (CSS Modules, Lightning CSS; Sass needs the `sass` feature) | Yes | |
| Tailwind and MDX of a PledgeJS app (compiled before the bundler runs) | | Yes |
| Test runner (Vitest-compatible, `extras` feature) | Yes | |
| Bundle analyzer | Yes | |
| Cache (memory, disk; remote needs the `remote-cache` feature) | Yes | |
| File-based routing (`app/` directory) | | Yes |
| Layouts, error boundaries, loading states | | Yes |
| SSR / SSG / ISR rendering | | Yes |
| React Server Components (RSC) | | Yes |
| Data fetching (`cachedFetch`, `serverCachedFetch`, `unstable_cache`) | | Yes |
| API routes (`app/api/*/route.ts`) | | Yes |
| Server actions (`serverAction()`) | | Yes |
| Head / metadata management | | Yes |
| `<Link>` (`pledgestack/client`) and `<Image>` (`pledgestack/image`) components | | Yes |
| Instrumentation lifecycle hooks (`loadInstrumentation`) | | Yes |
| Static export mode (`generateStaticExport`) | | Yes |
| Framework conventions and types | | Yes |
| Production SSR server | | Yes |

---

## What PledgePack MUST NOT Handle (leave to PledgeJS)

PledgePack is a **dumb bundler** — it transforms files and serves them. It does NOT know about React, routing semantics, or server rendering:

- **DO NOT** implement React-specific rendering logic (JSX → HTML string, hydration scripts)
- **DO NOT** implement route matching or route params (PledgePack scans `app/` for files, but route matching at runtime is PledgeJS)
- **DO NOT** implement SSR server (Node.js HTTP server that renders React on request)
- **DO NOT** implement SSG page generation (calling React `renderToString` per route)
- **DO NOT** implement ISR (re-validation logic, stale-while-revalidate cache)
- **DO NOT** implement React Server Components protocol (RSC payload serialization/deserialization)
- **DO NOT** implement API route handlers (PledgePack provides the mechanism, PledgeJS provides the handler)
- **DO NOT** implement server actions (`serverAction()` function — PledgeJS only)
- **DO NOT** implement data fetching patterns (`cachedFetch`, `serverCachedFetch`, `unstable_cache` — PledgeJS only)
- **DO NOT** implement `<Link>`, `<Image>` or error boundary components
- **DO NOT** implement metadata/SEO management (`<meta>` tag injection, Open Graph, sitemaps)
- **DO NOT** implement i18n routing (locale detection, locale-prefixed routes)
- **DO NOT** implement authentication middleware (session, cookies, JWT)
- **DO NOT** implement production Node.js server (`pledge start` — this is PledgeJS only)
- **DO NOT** implement framework-specific config (PledgePack reads only its own keys from `pledge.config.ts` or `pledge.json`)
- **DO NOT** implement Next.js-compatible APIs (`getStaticProps`, `getServerSideProps` — PledgeJS wraps these)
- **DO NOT** implement HTML template generation for SSR (PledgeJS provides the HTML shell, PledgePack just processes it)
- **DO NOT** implement instrumentation lifecycle hooks (`loadInstrumentation` — PledgeJS only)
- **DO NOT** implement static export mode (`generateStaticExport` — PledgeJS only)

**What PledgePack DOES provide for PledgeJS to build on:**
- `appDir` config field → scans `app/` directory, writes `.pledge/gen/__pledge_router.tsx` with the route table; the dev server also answers `/__pledge_router`
- `--framework pledgestack` / `--policy` → the PledgeJS adapter: route manifest, policy checks and diagnostics (CONTRACT §2–§5, CONTRACT-V3 §2–§4)
- Plugin hooks (`resolveId`, `load`, `transform`, `transformIndexHtml`, `renderChunk`, `handleHotUpdate`, `configureServer`, `buildStart`, `buildEnd`, `generateBundle`) — see [PLUGINS.md](PLUGINS.md)
- `serverEntry` config field → the server entry built for SSR
- HTML processing (`crates/core/src/html.rs`) → processes `<script>` and `<link>` tags in HTML entry
- Edge bundle generation (`edgeTarget`) → outputs edge-compatible bundle for Cloudflare/Vercel/Deno

---

## What PledgeJS MUST NOT Handle (leave to PledgePack)

PledgeJS is a **framework layer** — it orchestrates React rendering and routing. It does NOT do bundling or file transformation:

- **DO NOT** implement module bundling (concatenating modules, resolving imports, chunk splitting)
- **DO NOT** implement JS/TS/JSX transformation (Oxc parser, syntax lowering, JSX → JS)
- **DO NOT** implement CSS processing (Lightning CSS, CSS Modules, SCSS/SASS/LESS). Exception: PledgeJS compiles Tailwind itself and hands over the result with `css.precompiledDir`
- **DO NOT** implement tree shaking (dead code elimination, side-effect detection)
- **DO NOT** implement code splitting (chunk graph, shared chunks, dynamic imports)
- **DO NOT** implement source map generation
- **DO NOT** implement asset pipeline (image optimization, font subsetting, SVG sprites). Exception: PledgeJS compiles the MDX pages of an app to server entries in `.pledge/gen/server`
- **DO NOT** implement HMR WebSocket (PledgePack handles WebSocket, HMR diff, module invalidation)
- **DO NOT** implement file watcher (PledgePack uses native inotify/FSEvents/ReadDirectoryChangesW)
- **DO NOT** implement build cache (memory cache, disk cache, remote cache, git-based invalidation)
- **DO NOT** implement test runner (PledgePack has a Vitest-compatible runner with a QuickJS engine, `extras` feature)
- **DO NOT** implement bundle analyzer (PledgePack generates interactive HTML treemap)
- **DO NOT** implement output format conversion (ESM → CJS/IIFE)
- **DO NOT** implement compression (gzip/brotli output generation)
- **DO NOT** implement plugin sandboxing (JS plugin limits, filesystem access control)
- **DO NOT** implement dependency pre-bundling (DepBundler in PledgePack handles this)
- **DO NOT** implement polyfills (PledgePack has 20 built-in Node.js polyfills)
- **DO NOT** implement define/compile-time constants (PledgePack handles `define` config)
- **DO NOT** implement binary distribution (PledgePack handles its own native binary via postinstall)
- **DO NOT** implement migration tooling (`pledgepack migrate` converts Vite/webpack/CRA/Next.js configs)

**What PledgeJS DOES provide on top of PledgePack:**
- `pledge.config.ts` → user-facing framework config (rendering, i18n, security, output mode; `packages/shared/src/config.ts`)
- React components: `<Link>`, `<Image>`, `pledge()` for partly hydrated components; `error`, `loading` and `head` are file conventions in `app/`
- Server runtime: Node.js HTTP server for `pledge start` (production SSR via `startNodeServer`)
- Edge runtime: `createEdgeHandler` for Cloudflare Workers / Vercel Edge / Deno Deploy
- Route matching: scans `app/` itself and matches URLs to route components; its server answers `/__pledge_router` with its own module instead of PledgePack's
- SSR rendering: `renderSSR`, `renderSSRStream` with layout chains, error boundaries, Suspense
- RSC rendering: `renderRSCToHTML`, `renderRSCStream` (no `renderRSC` — removed)
- SSG generation: `generateStaticExport` (full export mode), `generateStaticPages` (incremental SSG)
- API routes: resolves `app/api/*/route.ts` files, calls handlers for matching requests
- Server actions: `serverAction()` function with automatic client→server RPC via POST endpoint
- Data fetching: `cachedFetch`, `serverCachedFetch`, `unstable_cache`, `revalidateTag`, `revalidatePath`
- Instrumentation: `loadInstrumentation` loads `instrumentation.ts` at server startup, calls `register()`
- Server utilities: `cookies()`, `headers()`, `searchParams()`, `params()`, `redirect()`, `notFound()`, `draftMode()`, `after()`, `connection()`, `serverFetch()`

---

## Integration Points

### 1. PledgeJS calls PledgePack via CLI

PledgeJS's private `pledgestack-bundler-pledgepack` package resolves the native
binary and spawns it (`runPledgepack` in its `src/binary-resolver.ts`; the
`pledgepack` npm package itself exports only `defineConfig`):

```typescript
// pledgestack-bundler-pledgepack (simplified)
// dev: global flags first, then the subcommand
spawn(binary, ['--framework', 'pledgestack', '--policy', policyPath, 'dev', '--port', String(port), '--host', hostname]);

// build
await runPledgepack(['--framework', 'pledgestack', '--policy', policyPath, 'build', '--out-dir', outDir]);
```

`pledgepack build` has no SSG flag; SSG runs in PledgeJS after the build.

### 2. What PledgeJS writes for PledgePack

PledgeJS does not generate a `pledge.config.ts`. Before it spawns the binary
it writes:

- `.pledge/build-policy.json`: the build policy (version 2) with the client
  entries, the server entries, capabilities and budgets, passed with
  `--policy`;
- the generated entry files the policy names, in `.pledge/gen/client` and,
  for MDX pages, `.pledge/gen/server`;
- `.pledge-cache/pledgepack.alias.config.json`, only when the app has import
  aliases or compiled Tailwind CSS: the project's `pledge.json`, if any, plus
  `resolve.alias` and `css.precompiledDir`. It is passed with
  `--root <root> --config <file>`.

`security: 'strict'` in the PledgeJS config reaches PledgePack as
`PLEDGE_SECURITY_PRESET=strict`. `pledge build` first builds the stylesheets
in a separate run into `.pledge-cache/styles`, then the app.

PledgePack's own config (`plugins` is a list of plugin file paths and needs
the `js-plugins` feature) looks like this:

```typescript
import { defineConfig } from 'pledgepack';

export default defineConfig({
  entry: ['app/entry.tsx'],
  framework: 'pledge',
  appDir: 'app',
  devServer: {
    port: 3000,
    hmr: true,
  },
  plugins: ['./plugins/example-plugin.js'],
});
```

#### Shared config file contract

PledgeJS and PledgePack read the same `pledge.config.ts` (unless PledgeJS
passes the alias config above). PledgePack reads the object literal and never
runs the file. It validates the file against its generated schema and warns on unknown fields —
to keep framework-level keys (e.g. `rsc`, `tailwind`, `ppr`, `rateLimit`,
`cors`, `rootDir`, `output`) legal in the shared file, PledgePack
treats them as a reserved extension namespace (`PLEDGESTACK_FIELDS` in
`crates/core/src/config_validate.rs`) and never warns on them, whatever
`framework` is set to (`pledge`, `react`, `vue`, … or unset).

When PledgeJS adds a new top-level config field, add the key to
`PLEDGESTACK_FIELDS` (single source of truth for the contract) — do not add it
to `PledgeConfig`. Newer PledgeJS keys (`render`, `hydration`, `capabilities`,
`jsBudgets`, `egress` and others) are not in the list yet, so PledgePack warns
on them when it reads the file itself.

### 3. PledgePack plugin hooks for PledgeJS

PledgePack exposes these plugin hooks (full list and semantics in
[PLUGINS.md](PLUGINS.md)):

```
buildStart          — called before first transform
resolveId           — intercept import resolution (virtual modules)
load                — provide virtual module content
transform           — modify source code
transformIndexHtml  — modify index.html
renderChunk         — modify chunk content before hashing and emit
generateBundle      — called after files are emitted
handleHotUpdate     — dev only, custom HMR update handling
```

There is no `writeBundle` hook.

### 4. Virtual modules

PledgePack generates these for PledgeJS:

| Name | Purpose |
|---------------|---------|
| `__pledge_router` | Router for plain PledgePack apps, not used by PledgeJS; generated from `app/` (`.pledge/gen/__pledge_router.tsx`; dev endpoint `/__pledge_router`) |
| `__pledge_ps_manifest.json` | Route manifest (schema version 2, or 3 with a v2 policy) |

Plugins can add more virtual modules with `resolveId` + `load`.

### 5. PledgePack config fields for app projects

PledgeJS passes entries through the build policy, so an app needs none of
these. They matter to projects that use PledgePack directly.

```typescript
{
  appDir: 'app',              // file-based routing directory
  framework: 'react',         // JSX transform mode
  entry: ['app/entry.tsx'],   // entry points
  htmlEntry: 'index.html',    // HTML template
  sourceMaps: true,           // source maps for dev
  plugins: [...],             // plugin file paths
  serverEntry: 'app/entry.server.tsx', // server entry
  edgeTarget: 'cloudflare',   // edge deployment
}
```

---

## Binary Distribution

### PledgePack binary
- Built in Rust, cross-compiled for 6 platform targets via CI (Windows x64, Linux x64/arm64, macOS x64/arm64, Windows ARM64)
- Distributed via GitHub Releases: `https://github.com/pledgeandgrow/pledgepack/releases/download/v{version}/pledge-{target}.{ext}` (`PLEDGE_DOWNLOAD_BASE` overrides the base URL)
- `postinstall.js` downloads the correct binary automatically
- JS shim (`bin/pledge.js`) resolves binary from:
  1. `target/release/` (dev mode)
  2. `target/debug/` (dev mode)
  3. `bin/{platform-key}/` (downloaded by postinstall)
  4. `bin/platform/{platform-key}/` (CI staged)
  5. `bin/` (direct install)

### PledgeJS does NOT have its own binary
- PledgeJS is pure TypeScript/JavaScript
- It spawns the `pledge` binary (from PledgePack) for all build operations
- PledgeJS adds framework middleware on top of PledgePack's dev server

---

## Package Structure

### PledgePack (published from pledgepack repo)
```
pledgepack/
├── bin/
│   ├── pledge.js          # CLI shim (resolves native binary)
│   └── postinstall.js     # Downloads binary from GitHub Releases
├── index.js               # JS entry — exports `defineConfig` (typed config helper only)
├── index.d.ts             # Generated config types (`npm run gen:types`, from `pledgepack schema`)
├── client.d.ts            # Types for client code
├── platforms.json         # Supported platforms and their release targets
├── package.json           # name: "pledgepack", version: "0.6.1"
├── README.md
└── LICENSE
```

### PledgeJS (published from pledgeandgrow/pledgejs)
```
pledgestack/
├── packages/
│   ├── cli/                       # Main framework package — published as `pledgestack` on npm
│   │   ├── src/
│   │   │   ├── commands/          # CLI commands (dev, build, start, verify, doctor, add, …)
│   │   │   ├── config-loader.ts   # Loads pledge.config.ts
│   │   │   ├── index.ts           # Re-exports all sub-packages
│   │   │   └── ...
│   │   ├── scripts/build.mjs      # esbuild bundler (bundles all sub-packages into dist/)
│   │   ├── package.json           # name: "pledgestack", deps: { pledgepack: "^0.6.1" }
│   │   └── README.md
│   ├── create-pledge-app/         # Published as `create-pledge-app`: scaffolds an app
│   ├── shared/                    # Private (`pledgestack-shared`) — bundled into CLI
│   ├── core/                      # Private (`pledgestack-core`) — bundled into CLI
│   ├── server/                    # Private (`pledgestack-server`) — bundled into CLI
│   ├── client/                    # Private (`pledgestack-client`) — bundled into CLI
│   ├── auth/                      # Private (`pledgestack-auth`) — bundled into CLI
│   ├── state/                     # Private (`pledgestack-state`) — bundled into CLI
│   ├── api/                       # Private (`pledgestack-api`) — bundled into CLI
│   ├── a11y/                      # Private (`pledgestack-a11y`) — bundled into CLI
│   ├── overlay/                   # Private (`pledgestack-overlay`) — bundled into CLI
│   ├── seo/                       # Private (`pledgestack-seo`) — bundled into CLI
│   ├── bundler-pledgepack/        # Private (`pledgestack-bundler-pledgepack`) — spawns the pledgepack binary
│   ├── bundler-vite/              # Private (`pledgestack-bundler-vite`) — the `bundler: 'vite'` option
│   └── ...                        # 31 packages; only `pledgestack` and `create-pledge-app` are published
```

---

## Config Flow

```
User writes pledge.config.ts
         │
         ├─► PledgeJS reads it and writes .pledge/build-policy.json + generated entries
         │
         ▼
PledgePack runs build/dev with --policy (and reads its own keys from the
project config, or the alias config PledgeJS passes)
```

### pledge.config.ts (user-facing, framework-specific)
```typescript
import { defineConfig } from 'pledgestack';

export default defineConfig({
  render: 'react',
  hydration: 'islands',
  i18n: {
    locales: ['en', 'fr'],
    defaultLocale: 'en',
  },
  output: 'standalone',
});
```

### pledge.config.ts (consumed by PledgePack)
```typescript
import { defineConfig } from 'pledgepack';

export default defineConfig({
  entry: ['app/entry.tsx'],
  framework: 'pledge',
  appDir: 'app',
  devServer: { port: 3000, hmr: true },
  sourceMaps: true,
  plugins: ['./plugins/example-plugin.js'],
});
```

---

## Dev Server Integration

PledgeJS runs the Node HTTP server the browser talks to. It spawns
`pledgepack dev` on a loopback address and proxies bundler traffic (modules,
HMR WebSocket) to it. The port is a free one, unless
`pledgepack.devServer.port` is set in the PledgeJS config:

```
HTTP Request
  → PledgeJS Node server (SSR, RSC, API routes)
    → proxy to PledgePack dev server (axum), with X-Pledge-Token
      → PledgePack module transform (Oxc)
        → Response (module / HMR payload)
```

PledgeJS passes a per-session token in `PLEDGEPACK_DEV_TOKEN`; PledgePack
requires it on every request. The dev server behaviour with a v2 policy is
fixed by CONTRACT-V3 §6.

A JS plugin's `configureServer(server)` can call `server.use(fn)`, but the
dev server only records and logs the registered middleware. It does not run
it. PledgeJS does not use this hook.

---

## CLI Command Mapping

> **Note (2026-09-15):** PledgePack's npm package used to also register a
> `pledge` bin alias, identical to PledgeJS's own command name — removed
> because the two packages claiming the same global bin name made which one
> actually ran non-deterministic (see `PR-100`).
> PledgePack's commands are `pledgepack dev`/`pledgepack build`/etc. below;
> PledgeJS's own top-level command is still `pledge` (unaffected — it's a
> separate package with its own, non-colliding bin registration). The
> "internally" column was never a literal shell invocation of a `pledge`
> command anyway — `bundler-pledgepack` resolves and spawns the compiled
> `pledgepack` binary directly via `require.resolve('pledgepack/...')`, not
> via a PATH lookup — so this table's *behavior* was never affected by the
> alias; only the labels below are corrected for clarity.

| PledgeJS command | What it does internally |
|-----------------|----------------------|
| `pledge dev` | Spawns the `pledgepack` binary's `dev` command + injects framework middleware |
| `pledge build` | Spawns the `pledgepack` binary's `build` command (stylesheets first, then the app with a v2 policy) + runs SSG post-build |
| `pledge start` | Starts production SSR server (Node.js, not PledgePack) |

PledgeJS has no `test`, `analyze` or `migrate` command; run `pledgepack analyze`, `pledgepack migrate` or, in a binary built with the `extras` feature, `pledgepack test` directly.

---

## GitHub Release Binary Naming Convention

PledgePack postinstall expects binaries at:
```
https://github.com/pledgeandgrow/pledgepack/releases/download/v{version}/pledge-{target}.{ext}
```

Each archive has a `.sha256` sidecar that postinstall checks, and the signature
files `.sig`, `.pem`, `.sigstore.json` and `.intoto.bundle` (see
[SECURITY.md](SECURITY.md)).

| Platform | Target | Extension | Filename |
|----------|--------|-----------|----------|
| Windows x64 | `x86_64-pc-windows-msvc` | `.zip` | `pledge-x86_64-pc-windows-msvc.zip` |
| Windows ARM64 | `aarch64-pc-windows-msvc` | `.zip` | `pledge-aarch64-pc-windows-msvc.zip` |
| macOS arm64 | `aarch64-apple-darwin` | `.tar.gz` | `pledge-aarch64-apple-darwin.tar.gz` |
| macOS x64 | `x86_64-apple-darwin` | `.tar.gz` | `pledge-x86_64-apple-darwin.tar.gz` |
| Linux x64 | `x86_64-unknown-linux-gnu` | `.tar.gz` | `pledge-x86_64-unknown-linux-gnu.tar.gz` |
| Linux arm64 | `aarch64-unknown-linux-gnu` | `.tar.gz` | `pledge-aarch64-unknown-linux-gnu.tar.gz` |

Inside each archive: a single binary named `pledge` (Unix) or `pledge.exe` (Windows).

---

## Key Files Reference

### PledgePack (pledgepack repo)
- `crates/cli/src/main.rs` — CLI entry point, all commands
- `crates/core/src/config.rs` — PledgeConfig struct, all config fields
- `crates/core/src/config_validate.rs` — Config validation with "Did you mean?" suggestions
- `crates/core/src/engine.rs` — Build engine (resolve → transform → graph → emit)
- `crates/core/src/pipeline.rs` — Pipeline stages
- `crates/core/src/transform/` — Oxc-based JS/TS/JSX transform (`mod.rs`, `js.rs`, `css.rs`, …)
- `crates/core/src/module_graph.rs` — Module dependency graph
- `crates/core/src/router.rs` — File-based routing scanner (`scan_app_dir`)
- `crates/core/src/plugin_system.rs` — Plugin hot reload, lifecycle hooks, parallel execution
- `crates/js-plugin-host/src/lib.rs` — JS plugin host (QuickJS via rquickjs) with Vite-compatible hooks
- `crates/core/src/html.rs` — HTML entry processing
- `crates/core/src/edge.rs` — Edge bundle generation
- `crates/adapter-pledgestack/src/lib.rs` — PledgeJS adapter (route manifest v2/v3)
- `crates/core/src/policy.rs` — Build policy, diagnostics and `PP-*` codes
- `bin/pledge.js` — JS shim that resolves and spawns native binary
- `bin/postinstall.js` — Downloads binary from GitHub Releases
- `package.json` — npm package definition (version `0.6.1`)

### PledgeJS (pledgeandgrow/pledgejs repo)
- `packages/cli/` — Main framework package (published as `pledgestack` on npm)
- `packages/bundler-pledgepack/` — Spawns pledgepack, reads the manifest and diagnostics
- `packages/core/` — Core rendering (SSR, RSC, SSG, static export)
- `packages/server/` — Node.js + edge server runtime, instrumentation, HMR, server utilities
- `packages/shared/` — Shared types and config
- `packages/client/` — Client-side hydration and state
- `packages/auth/` — Authentication middleware
- `packages/state/` — Client state management
- `packages/api/` — API route helpers
- `packages/seo/` — SEO and metadata
- `packages/a11y/` — Accessibility utilities
- `packages/overlay/` — Dev overlay UI

---

## Versioning Strategy

- **PledgePack** and **PledgeJS** version independently
- PledgeJS `package.json` specifies `pledgepack: "^0.6.1"`; 0.5.0 is the oldest version it accepts
- Breaking changes in PledgePack require PledgeJS to update its dependency range
- PledgeJS can pin PledgePack version for stability: `pledgepack: "0.6.1"` (exact)

---

## Compatibility Matrix

PR-100 goal 86. This is the actual mechanism, and the
actual verified-together versions as of this writing — **not** a claim that
every listed PledgePack version has been tested against every listed
PledgeJS version. The cross-repo CI jobs (see "Cross-Repo CI" below)
test the current heads of both repos, not the older rows; treat this table
as "these were the versions in each repo's `package.json` on the date
shown," not as independently verified compatibility.

| PledgePack | `bundler-pledgepack` | PledgeJS (`pledgestack` CLI) | Manifest schema version | Date | Verified together? |
|---|---|---|---|---|---|
| 0.6.1 | 0.2.0 | 0.6.0 | 3 | 2026-12-25 | Not recorded here; versions from each repo's `package.json`. |
| 0.5.0 (published 2026-12-17) | contract v3 | contract v3 | 3 (manifest v3, CONTRACT-V3 §4; 2 with a v1 policy) | 2026-12-12 | Before release: pledgejs's `contract-e2e.mjs` passed against this repo's binary on 2026-12-13 (ROADMAP-2 goal 101). |
| 0.5.0 (before release) | contract v2 | contract v2 | 2 (manifest v2, CONTRACT §5) | 2026-12-11 | Pending — cross-repo `contract-e2e.mjs` (CONTRACT §9). |
| 0.4.0 | 0.2.0 | 0.2.0 | 1 (`RouteManifest::SCHEMA_VERSION`) | 2026-09-23 | No — versions recorded from each repo's package.json, not cross-tested. pledgejs's `^0.4.0` range resolves against published `pledgepack@0.4.0`. |
| 0.3.3 | 0.1.4 | 0.1.12 | 1 (`RouteManifest::SCHEMA_VERSION`, added 2026-09-15) | 2026-09-17 | No — versions recorded, not cross-tested. See goal 87. |

**How compatibility is actually checked at runtime** (goal 81, implemented
2026-09-15): every PledgePack dev-server response carries an
`X-Pledgepack-Schema-Version` header, and `__pledge_ps_manifest.json` carries
a `schema_version` field, both sourced from
`pledgepack_core::PLEDGESTACK_MANIFEST_SCHEMA_VERSION` (2), or
`PLEDGESTACK_MANIFEST_SCHEMA_VERSION_V3` (3) with a v2 policy. `pledge build`
is strict: it fails when the binary is older than 0.5.0, or when the manifest
is invalid or not version 3. In dev and at production start `bundler-pledgepack`
checks both (`waitForServer` for the header, `loadManifest` for the manifest
field — see `packages/bundler-pledgepack/src/index.ts`) and **warns**, rather
than hard-fails, on a version outside 2 to 3 — an older PledgeJS talking to a newer
PledgePack (or vice versa) keeps working as long as the fields it actually
reads are still present; the warning is what tells you it might not be safe
to assume so.

To update this table: bump the row whenever you deliberately test a new
PledgePack/PledgeJS pairing together (a real dev server run, not just
"the versions happened to both be installed"), and bump
`RouteManifest::SCHEMA_VERSION` / `PLEDGESTACK_MANIFEST_SCHEMA_VERSION`
together (they're the same constant, re-exported) whenever `RouteManifest`'s
shape changes in a way a consumer should know about.

---

## Integration Failure Modes

PR-100 goal 88. The exact, current user-facing
behavior for each way this integration can fail — so failures are
predictable and testable, not "whatever the stack trace happens to say."
Message text below is quoted from the actual source as of 2026-12-26; if
you change the code, keep this table in sync (nothing enforces that
automatically — see goal 92's per-crate-test-count check for the closest
existing analogue, which doesn't cover this specific kind of drift).

| Failure | Where it's detected | User-facing message | Recovery |
|---|---|---|---|
| PledgePack binary not found/not built | `startDevServer`, before spawning | `PledgePack binary not found. Run "cargo build --release" in the pledgepack package.` | Reinstall the `pledgepack` npm package, or build the binary in a source checkout. |
| `runPledgepack()` binary not found (build path) | `binary-resolver.ts`'s `runPledgepack` | "pledgepack binary not found. The native binary may not have been downloaded. Try running 'pnpm rebuild pledgepack' or install the platform-specific package." | Same as above. |
| Installed package older than 0.5.0 | `resolveBinary` | `pledgepack@{version} is below the minimum trusted version 0.5.0. Upgrade the pledgepack dependency — refusing to execute a known-vulnerable binary.` | Upgrade `pledgepack`. |
| Binary older than 0.5.0 (through `PLEDGEPACK_BINARY`) | `build`, before spawning | "pledgepack {version} is too old: pledgestack builds need pledgepack >= 0.5.0 (…)" | Point `PLEDGEPACK_BINARY` at a newer binary, or unset it. |
| `PLEDGEPACK_BINARY` names a missing file, or its digest differs from `PLEDGEPACK_BINARY_SHA256` | `resolveBinary` | `PLEDGEPACK_BINARY is set to "{path}" but that file does not exist.` / `PLEDGEPACK_BINARY sha256 mismatch — expected …, got …. Refusing to execute an unverified bundler binary.` | Fix the path or the digest. |
| Build refused by the policy (exit code 3) | `runPledgepack` | The diagnostics of `.pledge/build-diagnostics.json`, formatted | Fix what each `PP-…` code names (see [diagnostics](diagnostics/README.md)). |
| Bundler stopped by a signal | `runPledgepack` | "pledgepack was stopped by {signal}", with a hint for `SIGILL` (wrong processor) and `SIGKILL` (probably out of memory) | Follow the hint. |
| Manifest invalid or not version 3 after a build | `build` | "pledgepack manifest rejected: …" / "pledgepack wrote manifest v{N}; CONTRACT-V3 requires v3 (pledgepack >= 0.5.0)" | Upgrade whichever side is behind and rebuild. |
| Configured dev port already in use | `startOnBundlerPort` (`packages/shared/src/dev-port.ts`) | `Port {port} on {hostname} is already in use. It is set as pledgepack.devServer.port in pledge.config.ts: stop the program that uses it, choose another, or remove the setting to use a free port.` | As the message says. Without the setting a free port is taken. |
| Configured dev port is the app's own port | `startOnBundlerPort` | `Port {port} is both the app's port and pledgepack.devServer.port in pledge.config.ts. Change one, or remove devServer.port: a free port is then used.` | As the message says. |
| Spawn itself fails (binary exists but can't exec — wrong arch, corrupted download, permissions) | `proc.on('error', ...)` during startup (goal 78) | `Failed to launch the PledgePack dev server binary ({path}): {os error}` | Re-download/rebuild the binary; check it's executable and matches the host architecture. |
| Process exits before ever responding | `proc.on('exit', ...)` during startup (goal 78) | `PledgePack dev server process exited before it started responding (code={code}, signal={signal}). Check its output above for the real cause.` | The binary's own stdout/stderr (inherited to the parent process) has the real error — read it. |
| Dev server never becomes reachable within 5s, no process-exit signal (hung, or genuinely slow to bind) | `waitForServer` timeout (goal 79) | `PledgePack dev server did not start within 5000ms` + a reason suffix when the retry loop has a consistent error (`ECONNREFUSED`/`ECONNRESET` explained inline) | Check the binary's own output; a persistent `ECONNREFUSED` suffix means the process is alive but never opened the port. |
| Dev server crashes *after* successfully starting | `attachCrashHandler`'s `exit` listener (goal 83) | Logged, not thrown: `[pledgepack] dev server crashed (code=..., signal=...) — restarting in {delay}ms (attempt N/5)` (or `failed to launch (…)` instead of `crashed (…)`), then after 5 attempts: `...and has exceeded 5 restart attempts — giving up. Run "pledge dev" directly to see the underlying error.` | Automatic up to 5 attempts (exponential backoff, capped at 30s); after that, run `pledge dev` directly to see what's actually failing. |
| `stop()` called but the process doesn't exit from SIGTERM | `stopProcessGracefully` (goal 84) | Logged: `[pledgepack] dev server did not exit within 5000ms of SIGTERM — sending SIGKILL` | Automatic — escalates to SIGKILL. |
| Route manifest missing entirely | `loadManifest` | Silent — `resolveProductionPath` falls through to its other path-guessing strategies. This is intentional (the manifest not existing yet, e.g. before the first build, is a normal state, not an error). | Run `pledge build`. |
| Route manifest present but malformed/unparseable | `loadManifest` (goal 82) | `[pledgepack] Route manifest at {path} is not valid JSON ({error}) — falling back to path-guessing. This usually means the manifest was read mid-write; if it persists, re-run "pledge build".` | Re-run the build; if it persists, the manifest generation itself may be broken (check the PledgePack binary's own output). |
| Route manifest schema version mismatch | `loadManifest` / dev-server response header (goal 81/82) | `[pledgepack] Route manifest at {path} has schema_version {N}, {older,newer} than this adapter {expects,understands} ({M})...` | Upgrade whichever side is behind. Not fatal — proceeds with a warning either way. |
| Route manifest without `schema_version` | `loadManifest` | `[pledgepack] Route manifest at {path} has no schema_version field …` | Not fatal. Upgrade PledgePack and rebuild. |
| Production module genuinely not found after a real build | `resolveProductionPath`: the manifest's `server.entries`, then 4 path strategies, all exhausted | `Production module not found: {sourcePath}\nExpected bundled output at: {directPath}\nTried alternatives: ...\nDid you run "pledge build" first?` | Run `pledge build`; if it still fails, the route/file may not exist or the build itself failed. |

The `.psx`/`.ps` Rust addon rows were removed on 2026-12-12 with the feature
(CONTRACT §8). Native route handlers (`route.rs`/`route.zig`) are only a
proposal (CONTRACT-V3 §9).

---

## Cross-Repo CI

PledgePack's CI (`.github/workflows/ci.yml`) has three jobs that check out
pledgejs:

- `contract` (ROADMAP goal 98): runs the contract tests and golden-file
  parsers, then, when the pledgejs checkout succeeds, builds a release
  binary and runs pledgejs's `scripts/contract-e2e.mjs --require-binary`
  against it (manifests v2/v3, SRI, CSP hashes, reproducibility, server
  bundles). The pledgejs checkout step is `continue-on-error`, so the
  cross-repo half is skipped, not failed, when the sibling repo cannot be
  checked out.
- `verify-default-template` (ROADMAP-2 goal 183): scaffolds pledgejs's
  default template, builds it with this repo's binary and runs
  `scripts/verify-default-template.mjs` (`pledge verify` cold and warm, and
  a failure after one built chunk is changed).
- `contract-v3-golden` (ROADMAP-2 goal 196): checks that pledgejs's copies of
  the contract v3 golden files are byte for byte the same.

The pledgejs repository has `.github/workflows/contract.yml`, which builds
PledgePack's `main` and runs its contract tests, `contract-e2e.mjs` and a new
app from each starter (dev, build, start) against it.

None of the PledgePack jobs runs a live `pledge dev` session; the pledgejs
workflow does. The compatibility matrix above and the schema-version checks
(goal 81) remain the runtime safety net for a mismatch that ships anyway.

---

## Publishing Flow

```
1. Release PledgePack:          push tag vX.Y.Z (release.yml builds, signs, creates the GitHub Release, publishes to npm)
2. Update PledgeJS dependency:  pledgestack package.json → pledgepack: "^X.Y.Z"
3. Publish PledgeJS to npm:     from the pledgejs repo
```

See [CONTRIBUTING.md](../CONTRIBUTING.md#cutting-a-release) for the PledgePack steps.

---

## What PledgeJS Agent Needs to Know

1. **PledgePack is the bundler** — don't reimplement bundling, transforming, or dev server in PledgeJS
2. **PledgeJS wraps PledgePack** — `pledgestack-bundler-pledgepack` spawns the native binary (`runPledgepack()` in its `binary-resolver.ts`) with `--framework pledgestack --policy <path>`
3. **Contract files** — PledgeJS writes the build policy and reads the route manifest and diagnostics (CONTRACT.md, CONTRACT-V3.md)
4. **Virtual modules** — plugins can add them with `resolveId` + `load`; PledgeJS serves its own `__pledge_router`
5. **Config** — both read `pledge.config.ts`; what PledgePack needs from PledgeJS goes through the build policy
6. **No Rust needed** — PledgeJS is pure TypeScript/JavaScript
7. **Binary is automatic** — `npm install pledgepack` handles binary download via postinstall
8. **Dev server** — PledgeJS runs the Node server and proxies bundler traffic to `pledgepack dev`
9. **SSR server** — PledgeJS runs its own Node.js server for production SSR (`pledge start` via `startNodeServer`)
10. **Edge server** — PledgeJS provides `createEdgeHandler` for Cloudflare/Vercel/Deno
11. **Test runner** — `pledgepack test` (Vitest-compatible API) needs a binary built with the `extras` feature; PledgeJS has no `test` command
12. **React only** — PledgeJS supports React only
13. **No Rust backend** — `.psx`/`.ps` and the `server/` Rust backend were removed; the manifest keeps `backend: []` and `server_entry: null` for compatibility
