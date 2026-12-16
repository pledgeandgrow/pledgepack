# PledgePack Benchmarks

> **2026-09-15 correction — the previous version of this document has been
> removed.** It presented specific, precise-looking comparative numbers
> against Vite, Turbopack, esbuild, and webpack (e.g. "cold start ~45ms vs
> Vite's ~320ms", "HMR latency ~8ms") formatted as measured results, with a
> methodology section claiming "5 runs, median reported" on specific
> hardware. **These numbers were not produced by any benchmark tooling that
> exists in this codebase.** The only real benchmark tooling here —
> `pledgepack bench` (measures PledgePack's own build time against its own
> previous runs) and `zig build bench` (Zig-side micro-benchmarks of the
> native module graph, SIMD scanning, and file I/O) — has no code path that
> invokes or measures Vite, Turbopack, esbuild, or webpack; nothing in this
> repository could have produced a Vite-vs-PledgePack comparison. The
> document also contradicted itself on which version was tested ("PledgePack
> v0.2.8" in the header, "v0.1.8" in the methodology section) — real
> measured data doesn't have that inconsistency. Given this, and separately,
> that the compiled `pledge` binary segfaulted on every invocation until a
> fix landed in this same session (see
> [ROADMAP](../ROADMAP.md) (retired PR-100 register)'s "Known
> blockers"), there is no realistic way those specific numbers were measured
> on a working build recently. Treating fabricated numbers as real
> comparative data is worse than having no benchmark doc at all, so it's
> been deleted rather than kept or "corrected" — there's nothing accurate
> underneath it to correct.

## What's real

Four runnable benchmark tools exist in this codebase today:

- **`pledgepack bench`** — runs the current project's build 5 times and reports
  min/max/avg/median wall-clock time. Each run is recorded under the current
  git commit; `--baseline <ref>` compares against a recorded run and
  `--threshold <pct>` sets the regression threshold (default 10). This measures PledgePack's own build
  performance over time (e.g. did a change regress build speed), not a
  comparison against other tools.
- **`zig build bench`** — the Zig-side micro-benchmark suite
  (`native-sys/zig/bench.zig`) for the module graph, SIMD source scanning,
  and batch file I/O implemented in Zig. Also internal-only, no comparative
  numbers against other tools.
- **`cargo bench -p pledgepack-core`** — criterion benchmarks for the core
  transform pipeline (`crates/core/benches/transform_bench.rs`), added
  2026-09-15 (`PR-100` Phase 9 goal 98). `cargo bench -p pledgepack-optimizer`
  runs `crates/optimizer/benches/demand_bench.rs`. CI does not run either.
  Also internal-only.
- **`bench/run.mjs`** — the comparative harness. It builds one synthetic
  TypeScript project with pledgepack, esbuild, rolldown, rspack and vite and
  reports build time, output size and output correctness. See
  [../bench/README.md](../bench/README.md) for how to run it and its known
  limits.

The comparative harness is the only one that measures other tools. It does
not cover Turbopack or webpack, CSS, JSX, dev-server start or HMR. Dated
results with machine details are committed under
[benchmarks/](benchmarks/) (for example
[bench-2026-12-13-windows.md](benchmarks/bench-2026-12-13-windows.md),
against esbuild 0.28.1 and Vite 7.3.6). On that synthetic fixture
pledgepack is slower than both and, in that run, its output was larger.
Read the harness's known limits before quoting any of it.

## Output size and scope hoisting (ROADMAP goal 61)

`build.scopeHoist` is on by default since 2026-12-15. It folds the ES
modules of a chunk into as few `__pp.def` records as evaluation order
allows, drops declarations that only unused exports need, and gives
folded top-level names short names in minified builds. Module records
write the `__pp_meta` object only when the module reads `import.meta`,
ES modules are marked with one `__pp.E(module)` call, and the runtime
prelude is written on one line and keeps only the helpers the build's
chunks call. Chunks still link through the `__pp` runtime, and CommonJS
modules stay as their own records.

On the `bench/` fixture at 2,000 modules (all JS chunks, 2026-12-15, one
machine):

| Output | JS | brotli |
|---|---|---|
| pledgepack before these changes | 975.6 KB | 30.6 KB |
| pledgepack with scope hoisting | 118.5 KB | 15.4 KB |
| esbuild 0.28.1 | 113.4 KB | 13.7 KB |

These are size numbers only, from one run, measured the way the harness does (each file compressed on its own at brotli quality 11, KB = 1,024 bytes; the esbuild row is the committed run); the dated files under
`benchmarks/` predate them. `"build": { "scopeHoist": false }` gives
every module its own record again.

## Compile time of pledgepack itself (ROADMAP goal 28)

Measured with `cargo build -p pledgepack-cli --offline --timings` into an
empty target directory (debug profile, Windows 11, rustc 1.97), with no
other build running. One machine, one run each: these are this machine's
numbers, not a benchmark.

| Change | Cold build | Units |
|---|---|---|
| Baseline (goal text) | 6m44s | — |
| Before the cuts, 2026-12-12 | 7m24s | 630 |
| After the cuts, 2026-12-12 | **5m36s** | 578 |

The cuts:

- `image` without its default features: only the JPEG, PNG, WebP, GIF, BMP
  and ICO codecs the image pipeline and favicons use. The defaults pulled
  AVIF encoding (`rav1e` 19.7s, `ravif` 18.7s), OpenEXR (`exr` 14.3s), TIFF
  and HDR — about a minute of compile for formats the pipeline skips.
- Unused dependencies removed: `chrono` and `miette` from core; `serde`,
  `rayon`, `schemars` and `pledgepack-resolver` from the CLI; `oxc` from the
  dev server; `serde` from the optimizer; `tracing` from the PledgeStack
  adapter. `workspace_has_no_unused_dependencies` keeps them out.
- The playground, visual-regression, i18n and test runner moved behind
  the `extras` feature (goal 25), so the default binary does not compile
  them. The telemetry dashboard was removed in 0.5.0.

Slowest units after the cuts: `pledgepack-core` 73.6s, `lightningcss`
67.0s, the `pledge` binary 28.0s, `pledgepack-dev-server` 25.4s,
`grass_compiler` 20.5s, then the oxc parser, AST, transformer and minifier
(16–19s each). Reproduce with the command above and open the report under
`target/cargo-timings/`.

## Large app, memory and scaling (ROADMAP-2 goals 146, 151, 152)

`crates/cli/tests/scale_bench.rs` generates a 1,000-route, 10,000-module
dashboard and builds it with every route as an entry. CI job `perf-gates`
runs it in release (`PLEDGE_SCALE_BENCH=1`) with a 60 s build limit and a
3,072 MB peak-memory limit per 10,000 modules.

Measured 2026-12-13 (release, Windows, 16 logical cores): 24.3 s and a
2,200 MB peak. Speedup with `build.parallel` = 1, 2, 4, 8 is in
[benchmarks/scaling-windows.md](benchmarks/scaling-windows.md): x1.64 at 8
threads, because the graph walk's dependency scans and resolution still
run on one thread.

The dev server serves a 1,000-module page from a cold start in 0.60 s
(release, six connections, `crates/dev-server/tests/dev_cold_start.rs`)
when its global rate limit is raised; at the default 500 requests/s the
limit alone takes about 1.4 s.

## Architectural characteristics (verifiable from source, not measurements)

These are real, source-verifiable design choices — worth stating on their
own terms, without attaching fabricated timing numbers to them:

- **No Node.js runtime in the built binary** — `pledge` is a native
  Rust+Zig binary; there's no V8/Node.js boot cost paid at startup the way
  a Node-hosted bundler pays it.
- **Zig for hot paths** — file I/O, the module graph, and SIMD-accelerated
  import scanning are implemented in Zig and called via a C ABI from Rust
  (`native-sys/`), rather than in JavaScript or pure Rust.
- **Arena-allocated module graph** — the Zig module graph
  (`native-sys/zig/graph.zig`) uses arena allocation rather than per-node
  heap allocation with reference counting.
- **Oxc for JS/TS/JSX** — parsing, transformation, and codegen go through
  `oxc`, a Rust-native toolchain, avoiding a Rust↔JS boundary for the
  transform hot path.
- **Content-hash-based caching** — `crates/cache/` keys cache entries by
  content hash (via `blake3`) rather than file-modification timestamps.

None of these claims are, on their own, a performance number — they're
structural facts about how the code is built. Whether they add up to
"faster than Vite" in practice is an empirical question. This document does
not claim an answer; `bench/run.mjs` is the tool for measuring it.
