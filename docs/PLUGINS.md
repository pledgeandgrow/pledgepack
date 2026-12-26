# Writing PledgePack plugins

PledgePack has two plugin hosts. Both implement the same hook contract
(defined in [`wit/world.wit`](../wit/world.wit), currently frozen at
**v0.1.3**) and, as of this document, both genuinely execute every hook —
see [Hook support matrix](#hook-support-matrix) below for how that's
verified, not just claimed. See PR-100 goal 48.

| | `wasm-plugin-host` | `js-plugin-host` |
|---|---|---|
| Runtime | `wasmtime` (WASM Component Model) | QuickJS (via `rquickjs`) |
| Sandboxing | Yes — no filesystem/network by default, CPU fuel limit, 128 MiB memory cap, 64 MiB per-hook output cap | No OS sandbox; resource limits only (30 s hook deadline, 512 MiB heap, 64 MiB output — ROADMAP-2 goal 173). Trust comes from signing (below) |
| Plugin format | A compiled `.wasm` component implementing the `pledgepack-plugin` world | A `.js`/`.ts` file exporting a plugin object (Vite/Rollup-shaped). `import`/`export` syntax is stripped, but types are not: a `.ts` plugin must be valid JavaScript |
| Loaded by the `pledge` CLI | No (library crate only, see below) | Yes, with the `js-plugins` feature |
| Recommended for | New plugins, anything untrusted or third-party | Fast local iteration, porting an existing Vite/Rollup plugin |

**What the `pledge` binary loads today: JS plugins only**, and only in a
binary built with the `js-plugins` feature (`--features js-plugins` or
`full`). The default npm binary leaves it out: `build` fails on a config that
lists `plugins` and names the feature, `dev` skips plugins with a warning.

- `pledgepack build` loads the paths listed in `plugins`.
- `pledgepack dev` loads the `.js`, `.ts`, `.mjs` and `.cjs` files in
  `<root>/plugins/`, sorted by name. It does not read `plugins` from the config.
  If one fails the trust check, all of them are skipped with a warning.

The `pledgepack-wasm-plugin-host` crate is a library: no other workspace crate
depends on it, so the CLI does not load `.wasm` components. The WASM host
is the long-term target (see "Which host should I target?" below), but a
WASM plugin cannot be used from `pledgepack build` or `dev` yet.

The WASM host is tested in its own crate only (62 unit and 32 end-to-end
tests, wasmtime 48). The end-to-end tests run real guest components, including
a plugin that never stops, one that imports an undeclared filesystem and one
whose bytes were changed. It has had no outside security review.

## Hook reference

| Hook | Signature | Ordering | Notes |
|---|---|---|---|
| `resolveId` | `(source, importer, isEntry, kind) -> id?` | Sequential, first non-null wins | JS host: called as `(source, importer)`; may return a string, `{ id, external }`, or `false` (= external). A non-file id is a virtual module that `load` must provide. |
| `load` | `(id) -> code?` | Sequential, first non-null wins | JS host: string or `{ code, map }`. Runs before the file is read. |
| `transform` | `(code, id) -> code?` | Sequential chain — each plugin sees the previous plugin's output | JS host: runs on the loaded source **before** the built-in TS/JSX/CSS transform (see below). |
| `transformIndexHtml` | `(html, path) -> html?` | Sequential chain | JS host: called as `(html, "index.html")`; may return a string, a tag array, or `{ html, tags }`. Runs before `index.html` is written. |
| `renderChunk` | `(code, filename, chunkType) -> code?` | Sequential chain | Runs after code splitting, **before** content hashing and writing, so file-name hashes reflect the final code. `chunkType` is `"entry"` or `"chunk"`. Added to the WIT contract in v0.1.2. |
| `handleHotUpdate` | `(file, timestamp) -> moduleIds?` | Sequential, first non-null wins | Dev mode only. Returning `none` defers to the next plugin (or the host's default HMR resolution if none handle it); returning an *empty* `moduleIds` list means "I handled this, suppress HMR for it" — those are different outcomes, pick deliberately. Added to the WIT contract in v0.1.3 — previously absent from both hosts. |
| `buildStart` | `()` | All plugins called; order not guaranteed | |
| `buildEnd` | `()` | All plugins called; order not guaranteed | |
| `generateBundle` | `()` | All plugins called; order not guaranteed | |
| `configureServer` | `() -> middleware?` | All plugins called, results collected | Dev mode only. The dev server logs the returned middleware and does not run it. |

**JS host per-module hooks.** `resolveId`, `load`, `transform`,
`renderChunk` and `transformIndexHtml` run in the production build through the core
`PluginHooks` bridge, with the ordering above; `resolveId`, `load` and `transform` also run
per module in `pledgepack dev`, in the same order. Any exception or promise rejection
aborts the build with a message of the form
``plugin '<name>' failed in `<hook>` hook for <file>: <message>``.
`async` hooks are awaited (microtasks only). `transform` sees the *source* module text
(TypeScript/JSX included) because hooks run before the built-in transform; that keeps
dependency discovery and every cache keyed on what the plugin produced. Plugin
`transform` results are re-computed each build unless every plugin with a (non-post)
`transform` opts in with `cacheable: true`; then the chain's output is cached under a
fingerprint of each plugin's name, `version`, full source and config, so editing or
reconfiguring a plugin invalidates it. A `map` returned by `transform` is composed with the maps of
the plugins before it and with the built-in transform's map; if any plugin in
the chain changes the code without returning a map, no map is reported for
that module. Plugin paths in `plugins` are resolved against the project root
(`--root`); a configured plugin that does not exist is an error.

**JS host lifecycle semantics.** `buildStart`, `buildEnd` and `generateBundle` run in
plugin load order; `async` hooks are awaited (microtasks only — QuickJS has no timers or
I/O); a throwing/rejecting hook does not stop later plugins but makes `pledgepack build` fail.
`generateBundle` is called as `generateBundle({}, {})` (files are already emitted to the
output directory). `handleHotUpdate` runs in the dev server for files changed under the
project root.

**Trust policy.** Every plugin must carry a `<file>.sig.json` Ed25519 sidecar from a signer
listed in `pluginSecurity.trustedKeys` (default: `requireSigned: true`; set it to `false`
only for local development). `pledgepack plugin keygen` makes a key pair, `plugin sign`
writes the sidecar and `plugin revoke` adds a key to the revocation list
(`~/.pledge/keys/revoked`). `pledgepack plugin lock` pins the configured plugins by hash in
`pledge-plugins.lock`; when that file exists, `pledgepack build` refuses a plugin that
changed or is not listed (`dev` does not read the lockfile). See [STATUS.md](STATUS.md#known-limitations).

The signature covers everything the sidecar grants, not just the plugin bytes. Sidecars
written by `pledgepack plugin sign` use `format_version: 2`: the Ed25519 signature is over a
deterministic encoding of the blake3 hash, plugin name, version, signer identity, the
declared `capabilities` (sorted, de-duplicated) and the `wasm` policy (`preopens` and
`limits`). Adding `fs:write` or a WASI preopen to a signed sidecar makes verification fail.
Older sidecars (`format_version: 1` or no `format_version`) signed only the hash; they still
load when they declare no capabilities and no `wasm` policy, and are otherwise refused with
a message to re-sign the plugin with `pledgepack plugin sign`.

**Plugin ordering** (`enforce`): for **WASM** plugins a plugin can declare
`enforce: "pre"` to run before PledgePack's built-in transform, or
`enforce: "post"` (the default) to run after. This only affects `transform`'s
position relative to the built-in transform pipeline — it doesn't reorder
plugins relative to each other within the "pre" or "post" group.
For **JS** plugins the default is the other way round: a plugin
without `enforce` (or with `enforce: "pre"`) has its `transform` run on the source,
before the built-in transform, and `enforce: "post"` runs it on the compiled
JavaScript after it. Any other value is a load error. Post transforms are not
cached, and imports they add are not followed (STATUS.md, goal 68).

**Batch-load failure semantics differ between hosts** — worth knowing if
you're loading several plugins at once:
- `wasm-plugin-host`'s `load_plugins()` is fail-fast: the first plugin that
  fails to load aborts the whole call, and no later plugins in the batch
  are loaded either.
- `js-plugin-host`'s `load_plugins()` skips a plugin that fails to
  evaluate (logging a loud `error!`, not a `warn!`) and continues loading
  the rest of the batch. A failed trust check stops the call. `pledgepack build`
  then refuses to run when fewer plugins loaded than were configured.

Neither silently registers a broken plugin as loaded (see
PR-100 goal 49) — but if you're loading plugins in
bulk and want "one bad plugin doesn't stop the others" behavior specifically,
that's `js-plugin-host`'s behavior today, not `wasm-plugin-host`'s.

## Hook support matrix

Both hosts expose a `hook_support_matrix()` function (and the underlying
`host_supports_hook(name)` check) returning, for every hook name in
`pledgepack_core::plugin_system::PLUGIN_HOOK_NAMES` (the canonical list,
kept in sync with `wit/world.wit` by hand), whether that host actually
executes it. Both crates' test suites assert the matrix has no gaps —
`hook_support_matrix_has_no_gaps` in each of `wasm-plugin-host`'s and
`js-plugin-host`'s `#[cfg(test)]` modules. That test is the thing that would
have caught the `buildStart`/`buildEnd`/`generateBundle` bug (hooks that
were *detected* on a plugin but never actually *executed*) before it
shipped — call `hook_support_matrix()` yourself if you want to verify this
for your own build rather than trusting this document.

## Which host should I target?

PledgePack is consolidating on `wasm-plugin-host` (the WASM Component Model
host) as the primary target, because:
- It has stronger sandboxing by design.
- It had full hook parity with `js-plugin-host` first, and both hosts'
  parity is now mechanically checked (see above) rather than hoped for.

`js-plugin-host` isn't deprecated or scheduled for removal — it remains a
real, fully-functional path, useful for fast local iteration or porting an
existing Vite/Rollup plugin without a WASM toolchain. Don't assume it will
be removed; if that changes, this document (and `wit/world.wit`'s
changelog) will say so explicitly.

## Porting a JS plugin to WASM

`pledgepack_js_plugin_host::advanced::generate_wasm_skeleton()` generates a
**signature scaffold**, not a working port — note this is a **library API
only**: no `plugin migrate` subcommand is wired into the CLI yet, so call it
from a Rust integration (or ask for one to be added). It looks for `transform`,
`resolveId` and `load` in your JS plugin (no other hooks) and emits a matching
Rust function signature for each, with a `todo!()` body. It does not, and cannot in general, translate your JS
hook logic into Rust automatically — the generated file's own header
comment says so, and every stub panics via `todo!()` rather than silently
compiling as a no-op, specifically so an unfinished port fails loudly the
moment it's exercised instead of shipping as "migrated" while actually
doing nothing.
