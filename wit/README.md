# PledgePack Plugin ABI — WIT Contract v0.1.3

> **FROZEN**: This contract is frozen at v0.1.3 (`package pledgepack:plugin@0.1.3`). Breaking changes require a new world (`pledgepack-plugin-v1`). Additive changes (new hooks, new optional fields) are allowed within v0.1.x.

## What This Is

The WIT (WASM Interface Type) contract defines the plugin ABI for PledgePack. This is the **one-way door** — once plugins are written against this contract, breaking it nukes the ecosystem. It deserves 10x the design care of anything else.

## Two-Tier Plugin System

| Tier | ABI | Cache | Sandbox | Target |
|---|---|---|---|---|
| **First-class** | WASM component (this WIT contract) | Fine-grained — hook output is a cached task node | Yes (WASM sandbox) | Plugin authors who want speed + cache + portability |
| **Second-class** | JS shim (QuickJS via rquickjs) | Coarse — opaque blob cached at module level | No (JS runtime) | Existing Vite/Rollup plugin ecosystem |

Both tiers implement the same hook shapes. The JS shim wraps Vite/Rollup plugins and translates their output to the WIT contract's types.

The `pledge` CLI loads only the JS tier today (`plugins` in config, with the `js-plugins` feature). The WASM host (`crates/wasm-plugin-host`) implements this world and is tested against guest components, but no other workspace crate depends on it, so `pledgepack build` and `dev` do not load `.wasm` plugins yet. See [docs/PLUGINS.md](../docs/PLUGINS.md).

## Hooks

### Module Pipeline (sequential)

| Hook | Input | Output | Semantics |
|---|---|---|---|
| `resolve-id` | source, importer, is-entry, kind | id, external, cache-key | First non-null wins |
| `load` | id | code, source-map, cache-key | First non-null wins |
| `transform` | code, id, ast-json? | code, source-map, cache-key | Chain — each plugin sees previous output |

### HTML Transform (sequential)

| Hook | Input | Output | Semantics |
|---|---|---|---|
| `transform-index-html` | html, path | html, tags[], cache-key | Chain |

### Render Chunk (sequential)

| Hook | Input | Output | Semantics |
|---|---|---|---|
| `render-chunk` | code, filename, chunk-type | code, source-map, cache-key | Chain — each plugin sees previous output |

### Lifecycle (parallel)

| Hook | Input | Output | Semantics |
|---|---|---|---|
| `build-start` | — | void | All plugins called |
| `build-end` | — | void | All plugins called |
| `generate-bundle` | — | void | All plugins called |

### Dev Server (dev mode only)

| Hook | Input | Output | Semantics |
|---|---|---|---|
| `configure-server` | — | server-middleware? | Returns middleware to register |
| `handle-hot-update` | file, timestamp | module-ids? | Custom HMR update handling (added in v0.1.3) |

### Metadata

`plugin-metadata` returns the plugin name, ABI version, `hook-flags` (which
hooks the plugin implements), and optional `apply` and `enforce` fields.

### Host imports

Plugins can call three functions the host provides:

| Import | Signature | Purpose |
|---|---|---|
| `get-config` | `() -> string` | The PledgePack config as JSON |
| `emit-file` | `(name, content) -> bool` | Write an extra file to the output directory |
| `resolve-import` | `(specifier, importer) -> option<string>` | Resolve a specifier through the host's module graph |

## Cache Contract

Every hook output includes a `cache-key: string` field. This is a hash of all inputs that affect the result. The host uses this to cache the hook output as a task graph node (`Task<T>`).

- **WASM plugins**: The plugin computes the cache key from its inputs. The host trusts this key for caching.
- **JS shim plugins**: The host cannot see what a JS plugin reads, so its `transform` output is not cached unless the plugin opts in with `cacheable: true`. Then the key is a blake3 fingerprint of the plugin's name, `version`, full source and config (`crates/js-plugin-host`), and the plugin is trusted to be a pure function of `(code, id)`.
- **Cache key format**: Hex-encoded blake3 hash (64 chars). The host may use a different hash internally but the contract specifies blake3 for cross-plugin consistency.

## AST Access (Phase 0/2 Extension)

The `transform` hook includes an optional `ast-json` field in its input. This is the pre-parsed AST as ESTree-compatible JSON. Present only if:
1. The plugin declares `needs-ast: true` in a future metadata extension, AND
2. The host supports AST serialization (requires `oxc/serde` or an ESTree converter)

Plugins **must** handle `ast-json: none` gracefully (fall back to parsing the code themselves).

In v0.1.x, `ast-json` is always `none`. This field is a forward-compatible extension point.

## Versioning Policy

### v0.1.3 (this version) — FROZEN

- 10 hooks: resolve-id, load, transform, transform-index-html, render-chunk, handle-hot-update, build-start, build-end, generate-bundle, configure-server
- 3 host imports: get-config, emit-file, resolve-import (added in v0.1.1)
- Code-producing outputs include cache-key and `schema-version`
- AST access via `ast-json` field (always `none` in v0.1.x)
- v0.1.1 added the optional `enforce` field on `plugin-metadata`
- v0.1.2 added `render-chunk`; v0.1.3 added `handle-hot-update` (both additive)
- `schema-version: option<u32>` field on output records (G7.6)

### Additive changes allowed in v0.1.x

- New hooks (e.g., `write-bundle`, `close-bundle`)
- New optional fields on existing records
- New hook flags in `hook-flags`

### Breaking changes require v1

- Removing or renaming a hook
- Changing a field type
- Changing hook semantics (e.g., from first-wins to chain)
- Removing a field from a record

## Mapping to Vite/Rollup

| Vite/Rollup Hook | WIT Hook | Notes |
|---|---|---|
| `resolveId(source, importer, options)` | `resolve-id(input)` | `options.isEntry` → `is-entry`, `options.kind` → `kind` |
| `load(id)` | `load(input)` | Same semantics |
| `transform(code, id)` | `transform(input)` | Added `ast-json` extension |
| `transformIndexHtml(html)` | `transform-index-html(input)` | Added `tags` in output |
| `renderChunk(code, chunk, outputOptions)` | `render-chunk(input)` | Added in v0.1.2 — `chunk.name` → `filename`, `chunk.type` → `chunk-type` |
| `buildStart()` | `build-start()` | Same |
| `buildEnd()` | `build-end()` | Same |
| `generateBundle()` | `generate-bundle()` | Same |
| `configureServer(server)` | `configure-server()` | Returns middleware source (no server object passed) |
| `handleHotUpdate(ctx)` | `handle-hot-update(input)` | Added in v0.1.3 — `ctx.file` → `file`, returns affected module ids |

### Intentional differences from Vite

1. **No `config`/`configResolved` hooks** — PledgePack config is resolved before plugins load. Plugins read config through the `get-config` host import.
2. **No `writeBundle`/`closeBundle`** — deferred to v0.1.x (additive). `renderChunk` was added in v0.1.2.
3. **No `watchChange`** — HMR is handled by PledgePack's dev server. `handle-hot-update` (v0.1.3) is the one plugin HMR hook.
4. **`configure-server` returns middleware source** — instead of receiving a server object to mutate, the plugin returns middleware source code. This is sandbox-friendly (no object references cross the WASM boundary).
5. **`cache-key` in every output** — Vite/Rollup don't have this. It's the PledgePack moat: every hook output is a cacheable task node.

## File Structure

```
wit/
  world.wit          — the world definition (all hooks + types inline)
  README.md          — this file
```

Future structure (when splitting into interfaces):
```
wit/
  pledgepack/
    plugin/
      world.wit      — world definition (imports interfaces)
      types.wit      — shared types
      transform.wit  — transform interface
      resolve.wit    — resolve-id interface
      load.wit       — load interface
      hooks.wit      — lifecycle + dev server hooks
```

## Validation

The WIT contract can be validated with:
```bash
wasm-tools component wit wit/
```

To wrap a core module as a component:
```bash
wasm-tools component new plugin.wasm -d wit/ --output plugin-component.wasm
```
