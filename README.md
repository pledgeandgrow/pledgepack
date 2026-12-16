<div align="center">

<picture>
  <source media="(prefers-color-scheme: dark)" srcset="docs/assets/logo-dark.svg">
  <img src="docs/assets/logo-light.svg" alt="PledgePack" width="96" height="96">
</picture>

# PledgePack

**The Rust + Zig build engine of PledgeStack.**

Incremental builds, signed plugins, and output that is checked against a security policy:<br>
capabilities, secrets, CSP, SRI and per-route JS budgets.

[![npm](https://img.shields.io/npm/v/pledgepack?color=111&label=npm)](https://www.npmjs.com/package/pledgepack)
[![Rust](https://img.shields.io/badge/Rust-stable%20·%202024-111)](rust-toolchain.toml)
[![Zig](https://img.shields.io/badge/Zig-%E2%89%A50.16-111)](build.zig.zon)
[![License: MIT](https://img.shields.io/badge/license-MIT-111)](LICENSE)

[Install](#install) · [Usage](#usage) · [Policy checks](#policy-checks) · [Architecture](#architecture) · [Status](docs/STATUS.md) · [Roadmap](ROADMAP.md)

</div>

<br>

## What it is

PledgePack bundles and serves React and TypeScript apps. It does two jobs:

- **Plain bundler.** `pledgepack dev` and `pledgepack build` handle TS/TSX, CSS, assets and code splitting for any React project.
- **PledgeStack's build engine.** With `--framework pledgestack --policy <file>`, it reads a build policy from the [PledgeStack](https://github.com/pledgeandgrow/pledgejs) framework. It enforces the policy on the module graph, writes a route manifest (signed when you set a key) and fails with exit code 3 when the policy is broken.

It's built on [Oxc](https://oxc.rs) for JS/TS, [Lightning CSS](https://lightningcss.dev) for styles, [Axum](https://github.com/tokio-rs/axum) for the dev server, and Zig behind a C ABI for hot-path file I/O, hashing and SIMD scanning.

> PledgePack makes **no speed claims**. The benchmark harness is in [`bench/`](bench/README.md), and dated results with machine details are committed under [`docs/benchmarks/`](docs/benchmarks/) ([ROADMAP](ROADMAP.md) goal 66). On that synthetic fixture pledgepack builds slower than esbuild and Vite. See [docs/BENCHMARK.md](docs/BENCHMARK.md).

## Install

```bash
npm install --save-dev pledgepack     # or: npm install -g pledgepack
```

The npm package is a launcher. `postinstall` downloads the native binary for your platform and checks its SHA-256 checksum, failing closed on a mismatch. To build from source instead, see [Building from source](#building-from-source).

### Optional features

The default binary leaves out features most PledgeStack apps don't use. A project that needs one gets an error naming the feature. To get them, build from source:

| Feature | Adds |
|---|---|
| `sass` | `.scss` / `.sass` files |
| `images` | Image optimization (`image.enabled`: resizing, WebP, srcset) |
| `js-plugins` | Vite-style JS plugins (`plugins`, the `plugins/` folder), run in QuickJS |
| `remote-cache` | The shared HTTP build cache (`cache.remote`). Without it, a build warns and runs without the cache. |
| `full` | All four |
| `extras` | The playground, visual regression, i18n and `pledge test` |

```bash
cargo install pledgepack-cli --features full
```

## Usage

```bash
pledgepack dev                 # dev server with HMR and React Fast Refresh (port 3000)
pledgepack build               # production build into .pledge/
pledgepack preview             # check a build locally (not a production server)
pledgepack create react my-app # new project: create [template] [name] (templates: pledge, react, vanilla)
```

<details>
<summary><b>All commands</b></summary>

| Command | What it does |
|---|---|
| `pledgepack dev` · `build` · `preview` · `serve` | Develop, build, preview a build |
| `pledgepack create` · `init` · `migrate` | Scaffold, add to an existing project, migrate a Vite/webpack/CRA/Next.js config |
| `pledgepack doctor` · `config` · `schema` | Diagnose problems, validate config, generate a JSON Schema for the config |
| `pledgepack analyze` · `why` · `explain` | Bundle treemap; why a module is in the bundle; which chunk a module lands in, and why |
| `pledgepack verify-dist` | Recompute every file hash and check the Ed25519 signature of a build |
| `pledgepack env` · `hooks` | Audit environment variables; install a pre-commit secret scanner |
| `pledgepack plugin` | Search, install, create, sign and document plugins |
| `pledgepack test` | Run tests with a Vitest-compatible API |
| `pledgepack cache` · `clean` · `update` | Cache stats and clearing, cleanup, self-update |
| `pledgepack bench` · `playground` | Benchmarks, a transform REPL |
| `pledgepack generate-env-types` · `completions` · `manpages` | Typed env vars, shell completions, man pages |

Add `--help` to any command to see its flags. The help text is snapshot-tested, and every command named in these docs is checked against the real CLI ([`cli_help_docs.rs`](crates/cli/tests/cli_help_docs.rs)).

</details>

### Configuration

```ts
// pledge.config.ts
import { defineConfig } from 'pledgepack';

export default defineConfig({
  entry: ['src/index.tsx'],
  appDir: 'app',
  sourceMaps: true,
  strict: true,                 // unknown or misspelled keys are errors
  build: { scopeHoist: true },  // the default; `false` keeps one record per module
  security: {
    sri: true,                  // integrity="sha384-…" on script and link tags
    csp: 'auto',                // generate a CSP from the build output
    secretScan: true,           // refuse to emit credentials or private .env values
  },
  devServer: { port: 3000 },
  proxy: [{ path: '/api', target: 'http://localhost:8080' }],
});
```

Keys are camelCase; a snake_case key such as `app_dir` is reported as unknown, with a did-you-mean. The binary never runs this file. It reads literal values statically, so `path.resolve()` and other calls are ignored. `defineConfig` only gives you typed autocompletion. The supported config files are `pledge.config.ts` and `pledge.json` (the same object as JSON). `pledge.config.js`, `pledge.config.mjs`, `pledge.config.json` and `.pledge.json` still load, with a deprecation warning; `pledgepack migrate` renames them. `pledgepack config` validates the config, and `pledgepack schema` prints every key (also in [`.pp-schema.json`](.pp-schema.json) and [`index.d.ts`](index.d.ts)).

## Policy checks

When PledgeStack drives the build, each policy rule maps to a diagnostic code. Every code has its own page:

| Code | Fails the build when… |
|---|---|
| [`PP-CAP-001`](docs/diagnostics/PP-CAP-001.md) | a module or package uses a capability it wasn't granted (`db`, `net:<host>`, `fs`, `env`, …) |
| [`PP-SEC-001`](docs/diagnostics/PP-SEC-001.md) · [`002`](docs/diagnostics/PP-SEC-002.md) · [`003`](docs/diagnostics/PP-SEC-003.md) | a secret module, a private env var or a secret-looking token reaches client output |
| [`PP-BND-001`](docs/diagnostics/PP-BND-001.md) · [`002`](docs/diagnostics/PP-BND-002.md) | client code imports server-only code |
| [`PP-BUD-001`](docs/diagnostics/PP-BUD-001.md) | a route ships more JS than its budget (a warning unless the policy's `mode` is `strict`) |
| [`PP-CSP-001`](docs/diagnostics/PP-CSP-001.md) | output needs an inline script the CSP forbids (a warning unless `mode` is `strict`) |
| [`PP-INT-001`](docs/diagnostics/PP-INT-001.md) | a `node_modules` package doesn't match its lockfile integrity (`integrity.node_modules`: `warn` or `error`) |
| [`PP-ENT-001`](docs/diagnostics/PP-ENT-001.md) · [`PP-POL-001`](docs/diagnostics/PP-POL-001.md) | a build entry or the policy itself is invalid |

Diagnostics go to `.pledge/build-diagnostics.json`, with file, line, column and a code frame. PledgeStack shows them in its CLI and its dev overlay. Exit codes: [docs/EXIT-CODES.md](docs/EXIT-CODES.md).

## Architecture

```mermaid
flowchart LR
  CLI["pledgepack CLI"] --> Core
  subgraph Rust
    Core["core<br/>engine · Oxc · Lightning CSS · policy"]
    Core --- Res["resolver"]
    Core --- Opt["optimizer"]
    Core --- Cache["cache<br/>memory · disk · signed remote"]
    Dev["dev-server<br/>Axum · HMR"] --> Core
    Plug["js-plugin-host (QuickJS)<br/>wasm-plugin-host"] --> Core
    Ad["adapter-pledgestack<br/>routes · manifest"] --> Core
  end
  Core -- "C ABI" --> Zig["native-sys (Zig)<br/>file I/O · hashing · SIMD scan"]
```

```
crates/
├── cli/                   the `pledge` binary (clap)
├── core/                  build engine, transforms, policy, diagnostics
├── resolver/              Node resolution: exports/imports, tsconfig paths, pnpm layouts
├── optimizer/             tree shaking, vendor and shared chunks
├── cache/                 two-tier cache plus a signed, authenticated remote cache
├── dev-server/            Axum dev server, HMR WebSocket, error overlay
├── js-plugin-host/        Vite-style plugin hooks on embedded QuickJS
├── wasm-plugin-host/      WASM component plugins (see wit/)
├── adapter-pledgestack/   PledgeStack route discovery and manifest
├── task-system/           incremental task graph (+ task-system-macros)
└── extras/                optional side features, kept out of the core binary
native-sys/                Zig hot paths behind a C ABI
```

Deep dive: [docs/ARCHITECTURE.md](docs/ARCHITECTURE.md) · How it connects to PledgeStack: [docs/CONNECTION.md](docs/CONNECTION.md) · Contract: [docs/CONTRACT.md](docs/CONTRACT.md) · Plugins: [docs/PLUGINS.md](docs/PLUGINS.md)

## Supply chain

- Release binaries are verified at install against SHA-256 checksums, failing closed.
- Release artifacts carry Sigstore/cosign keyless signatures, with a CycloneDX SBOM per release.
- The npm package is published with `--provenance`.
- Plugins are signed with Ed25519 (`pledgepack plugin keygen`, `plugin sign`).
- Remote cache entries are Ed25519-signed and Bearer-authenticated over HTTPS. The cache turns itself off rather than use unverified entries.

Details: [docs/SECURITY.md](docs/SECURITY.md). To report a vulnerability, see [SECURITY.md](SECURITY.md).

## Building from source

Requires [Rust](https://rustup.rs/) (edition 2024; `rust-toolchain.toml` pins 1.100.1, the minimum is 1.95) and [Zig](https://ziglang.org/) ≥ 0.16.0. `bash scripts/setup` installs both when missing.

```bash
git clone https://github.com/pledgeandgrow/pledgepack
cd pledgepack
zig build -Doptimize=ReleaseFast    # Zig native library
cargo build --release               # → target/release/pledge
cargo test --workspace
```

To test a local build with PledgeStack, point `PLEDGEPACK_BINARY` at it.

The Rust crates aren't published to crates.io (`publish = false`). npm is the only distribution channel. See [CONTRIBUTING.md](CONTRIBUTING.md).

## Status

**0.5.0** in this repo implements contract v3 with PledgeStack (`CONTRACT-V3.md`, kept in the parent `pledgestack/` workspace; [docs/CONTRACT.md](docs/CONTRACT.md) is the v2 contract it extends), and isn't on npm yet; the latest npm release is 0.4.x. Contract v3 covers per-route and island entries, a manifest with sizes and preload order, server bundles, and the dev server with live diagnostics.

- [ROADMAP.md](ROADMAP.md) and [ROADMAP-2.md](ROADMAP-2.md) list the goals. A goal is ticked only when a named test proves it.
- [docs/STATUS.md](docs/STATUS.md) has generated counts and the known limitations.
- Output format: production builds are scope-hoisted by default (`build.scopeHoist`). The ES modules of a chunk are folded into as few records as evaluation order allows, exports nothing uses are dropped, and minified builds get short names. Chunks still link through the small `__pp` runtime, which keeps only the helpers a build calls, and CommonJS modules stay as their own records. It is not runtime-free ESM.
- Supported: React and TypeScript. Vue, Svelte, Astro and Solid sources are rejected as unsupported.

## License

[MIT](LICENSE)

<div align="center">
<sub>Built by <a href="https://github.com/pledgeandgrow">Pledge and Grow</a></sub>
</div>
