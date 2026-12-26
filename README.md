<div align="center">

<picture>
  <source media="(prefers-color-scheme: dark)" srcset="https://raw.githubusercontent.com/pledgeandgrow/pledgepack/main/docs/assets/logo-dark.svg">
  <img src="https://raw.githubusercontent.com/pledgeandgrow/pledgepack/main/docs/assets/logo-light.svg" alt="PledgePack" width="96" height="96">
</picture>

# PledgePack

**The bundler that refuses to ship insecure code.**

The Rust + Zig build engine of PledgeJS. It checks its own output against a security policy:<br>
capabilities, secrets, the server/client boundary, CSP, SRI and per-route JS budgets.

[![CI](https://github.com/pledgeandgrow/pledgepack/actions/workflows/ci.yml/badge.svg)](https://github.com/pledgeandgrow/pledgepack/actions/workflows/ci.yml)
[![npm](https://img.shields.io/npm/v/pledgepack?color=111&label=npm)](https://www.npmjs.com/package/pledgepack)
[![Rust](https://img.shields.io/badge/Rust-stable%20·%202024-111)](rust-toolchain.toml)
[![Zig](https://img.shields.io/badge/Zig-%E2%89%A50.16-111)](build.zig.zon)
[![License: MIT](https://img.shields.io/badge/license-MIT-111)](LICENSE)

[Install](#install) · [Usage](#usage) · [Policy checks](#policy-checks) · [Architecture](#architecture) · [Supply chain](#supply-chain) · [Docs](#documentation) · [Status](#status)

</div>

<br>

<table>
<tr>
<td valign="top" width="33%">

**No leaked secrets**

A secret module, a private env var or a secret-looking token in client output stops the build.

</td>
<td valign="top" width="33%">

**No rogue dependencies**

A package that touches the network, the file system or the environment without a grant stops the build.

</td>
<td valign="top" width="33%">

**No surprises in the browser**

Server code in a client chunk, an inline script the CSP forbids or a page over its JS budget is reported with file and line.

</td>
</tr>
</table>

> [!NOTE]
> This README describes the `main` branch. The version on npm can be slightly behind it. See [Status](#status).

## What it is

PledgePack bundles and serves React and TypeScript apps. It does two jobs:

- **Plain bundler.** `pledgepack dev` and `pledgepack build` handle TS/TSX, CSS, assets and code splitting for any React project.
- **PledgeJS's build engine.** With `--framework pledgestack --policy <file>`, it reads a build policy from the [PledgeJS](https://github.com/pledgeandgrow/pledgejs) framework. It enforces the policy on the module graph, writes a route manifest (signed when you set a key) and fails with exit code 3 when the policy is broken.

The second job is the reason it exists. A bundler already holds the whole module graph, so it is the one place that can prove a secret never reaches the browser, that a dependency never opens a socket it wasn't granted, and that a page stays inside its JavaScript budget.

It's built on [Oxc](https://oxc.rs) for JS/TS, [Lightning CSS](https://lightningcss.dev) for styles, [Axum](https://github.com/tokio-rs/axum) for the dev server, and Zig behind a C ABI for file I/O, dependency graphs and SIMD scanning.

> PledgePack makes **no speed claims**. The benchmark harness is in [`bench/`](bench/README.md), and dated results with machine details are committed under [`docs/benchmarks/`](docs/benchmarks/) ([ROADMAP](ROADMAP.md) goal 66). On that synthetic fixture pledgepack builds slower than esbuild and Vite. See [docs/BENCHMARK.md](docs/BENCHMARK.md).

## Install

```bash
npm install --save-dev pledgepack     # or: npm install -g pledgepack
```

Requires Node.js ≥ 18. The npm package is a launcher. `postinstall` downloads the native binary for your platform and checks its SHA-256 checksum, failing closed on a mismatch.

Prebuilt binaries: Linux (x64, arm64; glibc), macOS (x64, arm64) and Windows (x64, arm64). On anything else, [build from source](#building-from-source).

Most people don't install PledgePack directly. [PledgeJS](https://github.com/pledgeandgrow/pledgejs) depends on it and runs it for you.

### Optional features

The prebuilt binary leaves out features most PledgeJS apps don't use, to keep it small. A project that needs one gets an error naming the feature.

| Feature | Adds |
|---|---|
| `sass` | `.scss` / `.sass` files |
| `images` | Image optimization (`image.enabled`: resizing, WebP, srcset) |
| `js-plugins` | Vite-style JS plugins (`plugins`, the `plugins/` folder), run in QuickJS |
| `remote-cache` | The shared HTTP build cache (`cache.remote`). Without it, a build warns and runs without the cache. |
| `full` | All four |
| `extras` | The playground, visual regression, i18n and the `pledgepack test` runner |

To get them, build from a clone of this repository (the crates aren't on crates.io):

```bash
cargo install --path crates/cli --features full
```

This installs the binary as `pledge`. The npm launcher is what names it `pledgepack`.

## Usage

```bash
pledgepack dev                 # dev server with HMR and React Fast Refresh (port 3000, or the next free one)
pledgepack build               # production build into .pledge/
pledgepack preview             # check a build locally (not a production server)
```

Pledgepack does not scaffold apps. For a new PledgeJS app, run
`npm create pledge-app@latest`.

The module scripts of `index.html` are what gets built; `entry` in `pledge.json` or `pledge.config.ts` is only needed without a page. Files in `public/` are copied as they are.

```ts
import logo from './logo.svg'            // its address in the output
import text from './notes.md?raw'        // its text
import styles from './card.module.css'   // scoped class names
const pages = import.meta.glob('./pages/*.tsx')
const api = import.meta.env.PLEDGE_API   // from .env; only PLEDGE_ names reach the page
```

For the types, add `/// <reference types="pledgepack/client" />` to a `.d.ts` file. In HTML, `%PLEDGE_API%` is replaced.

### As PledgeJS's build engine

PledgeJS's `pledge build` writes a policy file and then runs:

```bash
pledgepack --framework pledgestack --policy .pledge/build-policy.json build
```

PledgePack checks every rule in the policy against the module graph. On success it writes the route manifest. On a violation it writes `.pledge/build-diagnostics.json` and exits with 3.

| Exit code | Meaning |
|---|---|
| 0 | Success |
| 1 | The command failed: build or transform error, missing file, I/O error |
| 2 | Usage error: unknown command or flag |
| 3 | Refused by the build policy. The diagnostics file has been written |

The codes are stable: [docs/EXIT-CODES.md](docs/EXIT-CODES.md). The policy, manifest and diagnostics formats are specified in [docs/CONTRACT.md](docs/CONTRACT.md).

<details>
<summary><b>All commands</b></summary>

| Command | What it does |
|---|---|
| `pledgepack dev` · `build` · `preview` · `serve` | Develop, build, preview a build |
| `pledgepack init` · `migrate` | Add to an existing project, migrate a Vite/webpack/CRA/Next.js config |
| `pledgepack doctor` · `config` · `schema` | Diagnose problems, validate config, generate a JSON Schema for the config |
| `pledgepack analyze` · `why` · `explain` | Bundle treemap; why a module is in the bundle; which chunk a module lands in, and why |
| `pledgepack verify-dist` | Recompute every file hash and check the Ed25519 signature of a build |
| `pledgepack env` · `hooks` | Audit environment variables; install a pre-commit secret scanner |
| `pledgepack plugin` | Search, install, create, sign and document plugins |
| `pledgepack test` | Run tests with a Vitest-compatible API (needs the `extras` feature) |
| `pledgepack cache` · `clean` · `update` | Cache stats and clearing, cleanup, self-update |
| `pledgepack bench` · `playground` | Benchmarks; a transform REPL (the REPL needs the `extras` feature) |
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
  sourceMaps: true,             // a production build writes none without this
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

When PledgeJS drives the build, each policy rule maps to a diagnostic code. Every code has its own page:

| Code | Fails the build when… |
|---|---|
| [`PP-CAP-001`](docs/diagnostics/PP-CAP-001.md) | a module or package uses a capability it wasn't granted (`db`, `net:<host>`, `fs`, `env`, …) |
| [`PP-SEC-001`](docs/diagnostics/PP-SEC-001.md) · [`002`](docs/diagnostics/PP-SEC-002.md) · [`003`](docs/diagnostics/PP-SEC-003.md) | a secret module, a private env var or a secret-looking token reaches client output |
| [`PP-BND-001`](docs/diagnostics/PP-BND-001.md) · [`002`](docs/diagnostics/PP-BND-002.md) | client code imports server-only code |
| [`PP-BUD-001`](docs/diagnostics/PP-BUD-001.md) | a route ships more JS than its budget (a warning unless the policy's `mode` is `strict`) |
| [`PP-CSP-001`](docs/diagnostics/PP-CSP-001.md) | output needs an inline script the CSP forbids (a warning unless `mode` is `strict`) |
| [`PP-INT-001`](docs/diagnostics/PP-INT-001.md) | a `node_modules` package doesn't match its lockfile integrity (`integrity.node_modules`: `warn` or `error`) |
| [`PP-ENT-001`](docs/diagnostics/PP-ENT-001.md) · [`PP-POL-001`](docs/diagnostics/PP-POL-001.md) | a build entry or the policy itself is invalid |

Each diagnostic carries the file, line, column and a code frame. PledgeJS shows them in its CLI and its dev overlay, and the dev server reruns the checks on every save.

To find out why something is in a bundle, ask: `pledgepack why <module>` shows the import chain, and `pledgepack explain <module>` shows which client chunk it lands in. `explain` reads the build policy, so pass `--policy <file>` with a version 2 policy.

## Architecture

```mermaid
flowchart LR
  CLI["pledgepack CLI"] --> Core
  subgraph Rust
    Core["core<br/>engine · Oxc · Lightning CSS · policy"]
    Core --- Res["resolver"]
    CLI --> Opt["optimizer"]
    Opt --> Core
    Core --- Cache["cache<br/>memory · disk · optional remote"]
    Dev["dev-server<br/>Axum · HMR"] --> Core
    Plug["js-plugin-host (QuickJS)<br/>wasm-plugin-host"] --> Core
    Ad["adapter-pledgestack<br/>routes · manifest"] --> Core
  end
  Core -- "C ABI" --> Zig["native-sys (Zig)<br/>file I/O · graphs · SIMD scan"]
```

```
crates/
├── cli/                   the `pledge` binary (clap)
├── core/                  build engine, transforms, policy, diagnostics
├── resolver/              Node resolution: exports/imports, tsconfig paths, pnpm layouts
├── optimizer/             tree shaking, vendor and shared chunks
├── cache/                 memory and disk cache, plus a signed remote cache (feature `remote-cache`)
├── dev-server/            Axum dev server, HMR WebSocket, error overlay
├── js-plugin-host/        Vite-style plugin hooks on embedded QuickJS (feature `js-plugins`)
├── wasm-plugin-host/      WASM component plugins (see wit/); the CLI does not use it yet
├── adapter-pledgestack/   PledgeJS route discovery and manifest
├── task-system/           incremental task graph (+ task-system-macros)
└── extras/                optional side features, kept out of the core binary
native-sys/                Zig hot paths behind a C ABI
```

Deep dive: [docs/ARCHITECTURE.md](docs/ARCHITECTURE.md)

## Supply chain

- Release binaries are verified at install against SHA-256 checksums, failing closed.
- Release artifacts carry Sigstore/cosign keyless signatures, with a CycloneDX SBOM per release.
- The npm package is published with `--provenance`.
- A build can be signed with Ed25519 and checked later with `pledgepack verify-dist`, which recomputes every file hash. `--against <dir>` compares two builds byte for byte.
- Plugins are signed with Ed25519 (`pledgepack plugin keygen`, `plugin sign`).
- Remote cache entries (feature `remote-cache`) are Ed25519-signed and Bearer-authenticated over HTTPS. The cache turns itself off rather than use unverified entries.
- Dependencies are checked with `cargo deny` and `cargo audit`. Each accepted risk has a review-by date that a test enforces.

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

To use a local build with PledgeJS, point the `PLEDGEPACK_BINARY` environment variable at `target/release/pledge`.

The Rust crates aren't published to crates.io (`publish = false`). npm is the only distribution channel. Setup details, tests and the pull request checklist are in [CONTRIBUTING.md](CONTRIBUTING.md).

## Documentation

| | |
|---|---|
| **Use it** | [Diagnostics](docs/diagnostics/README.md) · [Exit codes](docs/EXIT-CODES.md) · [Plugins](docs/PLUGINS.md) · [CLI JSON output](docs/cli-json/README.md) |
| **With PledgeJS** | [Contract](docs/CONTRACT.md) · [How the two connect](docs/CONNECTION.md) |
| **Understand it** | [Architecture](docs/ARCHITECTURE.md) · [Security](docs/SECURITY.md) · [Security register](docs/SECURITY-100.md) · [Benchmarks](docs/BENCHMARK.md) |
| **Follow it** | [Status](docs/STATUS.md) · [Roadmap](ROADMAP.md) · [Roadmap 2](ROADMAP-2.md) · [Roadmap 3](ROADMAP-3.md) · [1.0 readiness](docs/READINESS-1.0.md) · [Changelog](docs/CHANGELOG.md) |

## Status

**0.6.2** implements contract v3 with PledgeJS (`CONTRACT-V3.md`, kept in the parent `pledgestack/` workspace; [docs/CONTRACT.md](docs/CONTRACT.md) is the v2 contract it extends). Contract v3 covers per-route and island entries, a manifest with sizes and preload order, server bundles, and the dev server with live diagnostics.

- [ROADMAP.md](ROADMAP.md), [ROADMAP-2.md](ROADMAP-2.md) and [ROADMAP-3.md](ROADMAP-3.md) list the goals. A goal is ticked only when a named test proves it.
- [docs/STATUS.md](docs/STATUS.md) has generated counts and the known limitations.
- Output format: production builds are scope-hoisted by default (`build.scopeHoist`). The ES modules of a chunk are folded into as few records as evaluation order allows, exports nothing uses are dropped, and minified builds get short names. Chunks still link through the small `__pp` runtime, which keeps only the helpers a build calls, and CommonJS modules stay as their own records. It is not runtime-free ESM.
- Supported: React and TypeScript. Vue, Svelte, Astro and Solid sources are rejected as unsupported.

## License

[MIT](LICENSE)

<div align="center">
<sub>Built by <a href="https://github.com/pledgeandgrow">Pledge and Grow</a></sub>
</div>
