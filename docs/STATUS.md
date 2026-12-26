# PledgePack status

The one status page (ROADMAP goal 20). Goals and their proofs live in
[../ROADMAP.md](../ROADMAP.md); the security register is
[SECURITY-100.md](SECURITY-100.md); the PledgeJS contract is
[CONTRACT.md](CONTRACT.md). This page replaces the former `ANALYSIS.md` and
`LIMITATIONS.md` (their unverified "Done" tables were dropped — ROADMAP
goal 16) and the status notes that used to head `ARCHITECTURE.md`.

## Generated counts

The block below is generated (ROADMAP goal 19), never hand-edited:
`scripts/update-status.sh` regenerates it, and the test
`status_page_counts_are_current` (`crates/cli/tests/cli_help_docs.rs`) fails
in CI when it is stale.

<!-- generated:counts -->
| Measure | Value |
|---|---|
| Workspace crates | 13 |
| Workspace dependencies (`[workspace.dependencies]`) | 68 |
| Rust source files under `crates/` | 186 |
| Non-blank Rust lines under `crates/` | 130059 |
| `#[test]` / `#[tokio::test]` functions | 1567 |
| Version | 0.6.1 |
<!-- /generated:counts -->

## Binary size (2026-12-14, Windows x86_64)

| Build | Size |
|---|---|
| `target/release/pledge.exe`, default features (fat LTO, stripped) | 35.0 MB (was 41.8 MB) |
| `target/debug/pledge.exe` (line-tables-only) | 91.3 MB (was 100.3 MB) |

## Known limitations

Each entry is current as of 0.6.1. When one is fixed, delete it here and
cite the fixing test in ROADMAP.md.

- **Output format.** Production output is a module registry
  (`__pp.def`/`__pp.req` wrapped in the `__pp` runtime,
  `crates/core/src/bundle.rs`), not runtime-free ESM. `build.scopeHoist`
  (on by default) folds the ES modules of a chunk into as few records as
  evaluation order allows; chunks, and CommonJS modules, still link
  through the registry (ROADMAP goal 61).
- **Published benchmarks are local runs.** `bench/` holds the harness; results
  from one Windows machine are committed under `docs/benchmarks/`, without
  rolldown or rspack. The weekly job has run once with all five tools
  (2026-12-21); its results are not committed yet (ROADMAP goal 66,
  partial). In every run esbuild builds faster: PledgePack makes no speed
  claim.
- **The weekly comparison with esbuild has not been green yet.** Its only run
  (2026-12-21, PledgePack 0.5.0) found 16 of 212 packages that differ or fail.
  Checked again on 2026-12-26: 10 were fixed by 0.6.1, 5 are fixed on `main`
  (two of them in the comparison itself), and `formik` differs only in a
  shortened function name. The other 196 were not run again (ROADMAP-2 goal
  155).
- **Optional features.** The npm binary has no Sass, image encoding, JS
  plugins or remote cache. They need a build with the Cargo features `sass`,
  `images`, `js-plugins` or `remote-cache`.
- **JS plugin hooks** (feature `js-plugins`).
  - `enforce: "post"` transforms run on compiled JavaScript and are not
    cached; imports they add are not followed (goal 68).
  - QuickJS has no timers or I/O: an `async` hook waiting on anything but
    already-resolved promises is reported as "did not settle".
  - `generateBundle` receives `({}, {})`; the files are already on disk.
- **WASM plugin host.** `WasmPluginHostBridge` serializes calls through one
  `Mutex`. The CLI does not load WASM plugins: no other crate depends on
  `crates/wasm-plugin-host`.
- **Frameworks.** PledgeJS is React-only. Vue, Svelte, Astro and Solid
  sources are rejected with an "unsupported" error (ROADMAP goal 24); the
  React/Solid/Next/TanStack adapter crates were removed (goals 21–23).
- **Dev server.** HMR WebSocket has no per-message-deflate (axum's upgrade
  API does not negotiate it).
- **`pledgepack test --visual`** (feature `extras`) needs a local Chrome/Chromium/Edge
  (`PLEDGE_CHROME`) and a server already running on `devServer.port`.
- **Resolved paths** are canonicalized (verbatim `\\?\` prefix on Windows)
  inside the engine. Dev error messages (`pledge:error` and the legacy
  `error` update) give project-relative paths
  (`v3_dev_error_message_has_no_absolute_paths`). Other dev log lines may
  still show absolute paths. Production output is checked for absolute
  paths (`production_output_has_no_source_maps_or_absolute_paths`).

## Accepted dependency risks

- **lightningcss 1.0.0-alpha.72**: no stable release exists. Built with
  `default-features = false`, which keeps `parcel_sourcemap` and its
  vulnerable `rkyv 0.7` (RUSTSEC-2026-0235) out of the tree. Re-reviewed
  2026-12-12; next review date is the `review-by` marker in the workspace
  `Cargo.toml`, enforced by `lightningcss_risk_review_is_not_overdue` and
  `scripts/check-stale-ignores.sh`.
- Audit ignores (unmaintained crates, no CVE; each with a review-by date):
  `bincode` 2.0.1, `paste`, `fxhash` — see `.cargo/audit.toml` and
  `deny.toml`.
