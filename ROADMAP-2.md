# PledgePack Roadmap 2: goals 101–200

The next 100 goals after [ROADMAP.md](ROADMAP.md) (goals 1–100). That file
still tracks its open and partial goals (cache hardening 56–60, output
format 61–68, supply chain 79–90 and others); this one holds only new work.
Cross-repo rules: [../CONTRACT.md](../CONTRACT.md).

**Rules** (same as ROADMAP.md):
- `[x]` only when a named test or command proves it in CI.
- `[~]` when partly done: say what is left.
- `↔ PJ-nnn` marks a goal that a pledgejs goal depends on
  ([../pledgejs/ROADMAP-2.md](../pledgejs/ROADMAP-2.md)). Land both sides
  together; interface changes need a CONTRACT bump (manifest v3, policy v2).

**Where this list comes from** (2026-12-12): the open goals in ROADMAP.md,
"Known limitations" in docs/STATUS.md, the CONTRACT-NOTES entries from
2026-12-11 and 2026-12-12, and what PledgeStack needs next.

**Biggest gaps today:**
- PledgeStack's served client and server bundles are built by esbuild:
  pledgepack's chunks, budgets, SRI and capability reports cover files the
  browser does not load.
- Production mangling and dead-`require` pruning only started working on
  2026-12-12, and nothing measures output quality against other bundlers.
- The dev server is not PledgeStack's default (Vite is, until 2027-06-30).

---

## A. Be PledgeStack's only client build (101–112)

101. [~] **Build the client PledgeStack serves.** Take the route map and hydration entry from pledgejs and emit the files the HTML loads. *Done when:* `contract-e2e.mjs` asserts every script a page loads is in the manifest. ↔ PJ-101 **Status:** pledgepack side done: a v2 policy builds the files the HTML loads (`v3_build_writes_manifest_v3_with_entries_preload_and_sizes`, `v3_chunks_execute_in_node`). Left: pledgejs's `contract-e2e.mjs` assertion (PJ-101).
102. [x] **One entry chunk per route**, plus shared chunks, from the route list in the build policy. *Done when:* a 20-route fixture shows no route loads another route's code. ↔ PJ-102 **Status:** chunks are grouped by the exact set of entry points that reach each module: `v3_twenty_routes_never_load_each_others_code`, `twenty_routes_never_load_each_others_code`.
103. [x] **Island entries.** Each interactive component marked by PledgeStack becomes its own lazily hydrated entry. *Done when:* a page with one island loads one island chunk plus the runtime. ↔ PJ-103 **Status:** `island` entries get their own chunk: `v3_island_page_loads_runtime_and_its_island_only`, `islands_are_their_own_entries`.
104. [x] **Manifest v3 with transfer sizes.** Gzip and brotli sizes per asset and per route, with precompressed `.br` and `.gz` files emitted. *Done when:* golden files for manifest v3 are shared with pledgejs. ↔ PJ-105 **Status:** manifest v3 with gzip/brotli per entry and per route, `.gz`/`.br` siblings over 1 kB; golden files in `tests/fixtures/contract-v3/`: `contract_v3_golden_manifest_matches_types`, `built_manifest_has_golden_shape`, `v3_build_writes_manifest_v3_with_entries_preload_and_sizes`.
105. [x] **Preload graph.** For each route, the manifest lists the chunks to `modulepreload`, in order. *Done when:* the contract test checks that the graph covers every static import. ↔ PJ-108 **Status:** `routes[].preload`, dependencies first; the e2e test parses every chunk's static imports and checks coverage and order: `v3_build_writes_manifest_v3_with_entries_preload_and_sizes`.
106. [x] **Budgets on transfer size.** PP-BUD-001 compares brotli bytes and also reports raw bytes. *Done when:* `js_budget_*` tests use the compressed sizes. **Status:** `js_budgets.measure` (raw/gzip/brotli); the message reports all three sizes: `v3_js_budget_uses_brotli_and_reports_raw`.
107. [ ] **CSS split by route and island**, ordered by import order, with no cascade change against a single bundle. *Done when:* a visual fixture renders the same in split and single modes.
108. [x] **A small runtime.** The `__pp` runtime is under 1 kB brotli and has no unused paths in production. *Done when:* a size test pins it. **Status:** `runtime_prelude_v3(server, lazy)`: client chunks get no host-`require` fallback and builds without `import()` get no lazy loader; every variant parses and is under 1 kB brotli (the client one without lazy loading under 512 B): `v3_runtime_is_under_1kb_brotli_without_unused_paths`.
109. [x] **Dynamic `import()` with SRI.** Lazily loaded chunks are integrity-checked (import map `integrity`, or a verified loader). *Done when:* a tampered lazy chunk fails to load in the browser test. **Status:** the lazy loader preloads each chunk with `integrity` before `import()` (CONTRACT-NOTES handoff 1). In Chromium the route's lazy chunk loads, and after tampering the `import()` rejects with an integrity error and the tampered code never runs: `v3_tampered_lazy_chunk_is_refused_in_the_browser`. Browser tests run `tests/browser/harness.mjs` (Playwright from `$PLEDGE_PLAYWRIGHT` or the sibling pledgejs checkout, with Chromium, Chrome or Edge) and skip when none is available, as in pledgepack's CI today.
110. [x] **Trusted Types in the runtime.** Every DOM sink the runtime and HMR client use goes through the `pledge` policies. *Done when:* a browser test with `require-trusted-types-for 'script'` sees no violations. **Status:** production chunks and the lazy loader run under `require-trusted-types-for 'script'; trusted-types pledge` with no violation (`v3_runtime_runs_under_trusted_types_without_violations`); the dev page (HMR client, refresh runtime, pre-bundled React) loads and hot-updates under `trusted-types pledge pledge#hmr` with none either (`dev_page_hot_updates_under_trusted_types_without_violations`). Browser tests run `tests/browser/harness.mjs` (Playwright from `$PLEDGE_PLAYWRIGHT` or the sibling pledgejs checkout, with Chromium, Chrome or Edge) and skip when none is available, as in pledgepack's CI today.
111. [x] **Asset pipeline for apps.** Images and fonts hashed, sized and listed per route in the manifest. *Done when:* manifest tests cover image and font entries. **Status:** v3 client builds copy every asset module (images, fonts, media) and every relative `url()` in CSS to `client/<stem>.<hash>.<ext>` byte for byte; the JS value is `new URL("./<file>", import.meta.url).href` and the CSS points at the copy; manifest v3 `assets` lists each with integrity, bytes and the routes whose preloaded chunks use it: `v3_images_and_fonts_are_hashed_and_listed_per_route`. Binary assets were read as lossy UTF-8 and inlined as corrupt data URIs (or as absolute paths of the build machine); the transform now reads their bytes (`TRANSFORM_REVISION` 4). Assets reached only through a lazy chunk list no route; server bundles still export the old URL form.
112. [ ] **Remove the dead path.** Once PJ-101 lands, delete the code paths that only existed for builds PledgeStack no longer uses. *Done when:* the coverage report shows no unreachable emit modes.

## B. Server bundles (113–122)

113. [~] **Emit server bundles for Node.** Route modules, API routes and server actions are built for Node with ESM output. *Done when:* the default template runs `pledge start` on pledgepack's server output. ↔ PJ-109 **Status:** `server.entries` are built for Node as ES modules under `server/` that re-export the entry module's exports (`v3_server_bundles_run_in_node_with_externals_and_private_maps` imports and calls them in node). Left: the default template running `pledge start` on this output (PJ-109).
114. [x] **Externals policy.** Decide which packages stay in `node_modules` and which are bundled; native addons are always external. *Done when:* tests cover native, ESM-only and CJS-only packages. **Status:** `server.externals`: native addons (`binding.gyp`, `gypfile`, `.node` files) and install scripts stay external with `auto`, plus `always`; ESM-only and CJS-only packages are bundled and run: `externals_policy_detects_native_and_install_script_packages`, `v3_server_bundles_run_in_node_with_externals_and_private_maps`.
115. [ ] **Server/client split from one graph.** A server-only module reached from a client entry is PP-BND-001 in the same pass that builds the server output. *Done when:* the boundary tests run on combined builds.
116. [x] **Capability report for server code.** Capabilities of server modules (fs, net, process, env, db) are in the manifest, per route. *Done when:* the report matches a fixture's declared grants. ↔ PJ-146 **Status:** manifest v3 `server.entries[id].capabilities` is the policy graph's capability set for each server entry; the e2e test checks it against the fixture's grants: `v3_server_bundles_run_in_node_with_externals_and_private_maps`.
117. [x] **Server source maps kept private.** Server maps are emitted for error reporting and never written to the public directory. *Done when:* a test checks the public tree has no maps. **Status:** server builds always write source maps, under `server/` only; the client tree has none: `v3_server_bundles_run_in_node_with_externals_and_private_maps`.
118. [x] **Reproducible server output**, covered by `verify-dist` the same way as client output. *Done when:* the real-app reproducibility test includes server files. **Status:** v3 output (client and server) is byte-identical across builds: `v3_build_is_reproducible`; the real-shaped app built through a v2 policy is identical cold, warm and relocated, client chunks, server bundles, server maps and manifest included (`v3_client_and_server_output_of_a_real_shaped_app_is_identical`). That test found absolute `\\?\C:\…` paths in server source maps; map `sources` are now relative to the map.
119. [ ] **Fast server rebuilds in dev.** A change to one route rebuilds only that route's server bundle. *Done when:* a dev test counts rebuilt modules.
120. [ ] **Node target versions** from `engines.node`, with syntax lowered to match. *Done when:* tests build for the oldest supported Node and run the output.
121. [x] **Server code never shipped to the client**, proven by scanning every client chunk for server-only module keys. *Done when:* the contract test runs the scan. **Status:** every v3 build with server entries scans every client chunk for server-only module keys (`server_only.patterns` matches and non-route server entries, minus client entry files); a hit is PP-BND-001 naming the module and chunk. The scan runs in every server build of `contract_v3_e2e`; a forced hit: `server_only_key_in_a_client_chunk_is_bnd_001`. (The scan used to skip every key that was also in the client graph, so it could never fire; fixed.)
122. [ ] **Server bundle size and cold start.** Report server bundle size and module count per route; keep cold start for the default template under a threshold. *Done when:* both are CI metrics.

## C. Output quality (123–132)

123. [x] **Stable chunk hashes.** Editing one module changes only the chunks that contain it and the manifest. *Done when:* a two-build test counts changed files. ↔ PJ-110 **Status:** opt-in with policy `chunk_imports: "import_map"` (additive, CONTRACT-NOTES 2026-12-12): chunks import each other as `@pp-chunk/<name>` and manifest v3 `import_map` maps the specifiers to files with integrity, so editing a shared module changes only the shared chunk: `v3_import_map_mode_keeps_importer_hashes_stable` (which also shows the default relative imports change the importers), `v3_import_map_mode_runs_in_the_browser`. Until pledgejs renders the import map, its builds keep relative imports.
124. [ ] **Tree-shaking across CommonJS.** Unused exports of CJS packages (the React and lodash pattern) are dropped where it is safe. *Done when:* a fixture shows the size drop with behaviour unchanged.
125. [ ] **Measure against other bundlers.** Compare output size (raw and brotli) with esbuild and rolldown on the default template and two large npm apps. *Done when:* results are committed with machine details and a regression threshold.
126. [x] **Licence comments in one file.** Strip licence banners from chunks into `LICENSES.txt` with every package's licence. *Done when:* chunks have no banners and the file lists every bundled package. **Status:** v3 builds drop legal comments (`/*!`, `@license`, `@preserve`, `//!`) from client and server chunks (`build.strip_legal_comments`) and write `client/LICENSES.txt` with every bundled package's version and licence plus the stripped banners: `v3_licence_banners_move_from_chunks_to_licenses_txt`, `legal_comments_are_found_outside_strings`.
127. [ ] **Deduplicate packages.** Identical package versions reached through different paths are bundled once; different versions are reported. *Done when:* a pnpm fixture with a duplicated dependency bundles it once.
128. [ ] **Downlevel per browserslist** with tests that the output parses in the oldest supported browser engine. *Done when:* the test runs the output in the oldest target.
129. [ ] **CSS minify and dedupe** across chunks, with unused-selector removal kept opt-in and documented as risky. *Done when:* tests cover dedupe and that the opt-in removal is off by default.
130. [ ] **Define and env folding** for `import.meta.env` and `process.env.*` with dead-branch removal before graph building. *Done when:* a fixture shows a disabled feature's modules are absent.
131. [ ] **Mangling safety suite.** Property tests that mangled output behaves like unmangled output on a corpus (follows the 2026-12-12 fix). *Done when:* the corpus runs both and compares results.
132. [ ] **Source maps that point to the right line.** Accuracy tests for TSX, minified and mangled output. *Done when:* the map-accuracy test passes at 100% for its samples.

## D. Dev server (133–144)

133. [ ] **Ready to be PledgeStack's default dev server**: the full pledgejs dev contract passes on pledgepack with no Vite fallback. *Done when:* pledgejs's dev-proxy and HMR tests pass against it. ↔ PJ-113
134. [x] **React Fast Refresh.** Component edits keep state; non-component edits fall back to a reload. *Done when:* a browser test keeps a counter's state across an edit. ↔ PJ-114 **Status:** with `dev.fast_refresh` the dev server injects the React Refresh runtime and registers every export of component-only `.tsx`/`.jsx` modules; edits send `pledge:update` `refresh`, other modules `reload` (`only_component_modules_are_refresh_boundaries`, `v3_dev_pushes_pledge_update_error_and_diagnostics_messages`). In Chromium a React counter clicked to 2 keeps its state across an edit of its component, on the same page: `fast_refresh_keeps_counter_state_in_the_browser`. That test found React could not run in `pledge dev` at all: CommonJS deps were wrapped file by file (React and ReactDOM failed to load or loaded twice from esm.sh) and the import map came after the refresh runtime's module script, so the browser ignored it. Dev pre-bundling now bundles each CommonJS dep with what it requires into one shared registry (`cjs_prebundles_share_one_instance_and_export_names`), includes the JSX and refresh runtimes, and the import map is the first thing in `<head>`. Left: no hook signatures, so a hook-order change refreshes instead of remounting. Browser tests run `tests/browser/harness.mjs` (Playwright from `$PLEDGE_PLAYWRIGHT` or the sibling pledgejs checkout, with Chromium, Chrome or Edge) and skip when none is available, as in pledgepack's CI today.
135. [ ] **Per-module plugin hooks in dev** (`resolveId`, `load`, `transform`), finishing old goal 67 for PledgeStack's plugins. *Done when:* the plugin e2e tests run in dev and build.
136. [ ] **Persistent dev cache.** Restarting the dev server reuses transforms safely (keyed as in the 2026-12-12 cache fix). *Done when:* a warm restart test shows cache hits and identical output.
137. [ ] **Dev cold start under 1 s** for 1,000 modules on a CI runner. *Done when:* the startup metric has a failing threshold.
138. [~] **Diagnostics with code frames and docs links** for every PP code, as JSON for the PledgeStack overlay. *Done when:* each code has a docs page and a JSON fixture. ↔ PJ-118 **Status:** every code has `docs/diagnostics/<code>.md` (`every_diagnostic_code_has_a_docs_page`) and diagnostics v2 carry `docs`, `file`, `line`, `column`, `frame` (`code_frame_marks_line_and_column`, `contract_v3_golden_diagnostics_round_trip`). Left: code frames for graph diagnostics (they have no source position yet) and one JSON fixture per code (the golden file covers the v3 codes and PP-CAP-001).
139. [~] **Live policy checks in dev.** Capability, secret and boundary checks run incrementally on each change. *Done when:* a dev test introduces and fixes a violation and sees both events. ↔ PJ-119 **Status:** with `dev.live_diagnostics`, `pledge dev` reruns PP-ENT-001 and the graph checks after each change (`contract::dev_diagnostics`) and pushes `pledge:diagnostics` when the set changes; a dev test sees the violation appear and disappear (`v3_dev_pushes_pledge_update_error_and_diagnostics_messages`, with a stub checker). Left: the checks are a full rerun, not incremental, and no test drives the real checker through `pledge dev`.
140. [ ] **Reliable watching on Windows**: renames, editor atomic saves, case-only renames and long paths. *Done when:* a Windows CI watcher suite covers each case.
141. [~] **The dev server serves only allowed paths.** No files outside the project root, `node_modules` reads limited to resolved modules, no dotfiles. *Done when:* path-escape tests (including `\\?\` and encoded separators) are refused. **Status:** path-escape tests (`\\?\`, device paths, encoded separators, dotfiles, symlinks) are refused: `windows_path_tricks_are_refused_on_a_real_filesystem`, `adversarial_corpus_refused`, `denies_dotfiles_and_secrets`; `.pledge/gen/` (pledgejs's generated entries) is the one servable dot-directory (`pledge_gen_is_servable_but_the_rest_of_dot_pledge_is_not`). Left: limiting `node_modules` reads to resolved modules.
142. [x] **Host and origin checks in dev** against DNS rebinding, and the HMR socket accepts only the dev origin. *Done when:* tests with a foreign Host and Origin are refused. **Status:** with a v2 policy `Host` must be in `dev.allowed_hosts` on any bind and the HMR socket's `Origin` must be too; foreign Host and Origin are refused: `contract_allowed_hosts_gate_host_and_websocket_origin`, `v3_dev_refuses_hosts_and_origins_outside_allowed_hosts` (v1 keeps the loopback rules: `loopback_policy`).
143. [ ] **Remove `\\?\` paths from dev diagnostics** (STATUS known limitation). *Done when:* a Windows diagnostics test shows only project-relative paths.
144. [ ] **Dev memory cap.** Memory stays flat over 1,000 edits. *Done when:* a scripted edit loop measures memory under a threshold.

## E. Performance and footprint (145–154)

145. [ ] **Incremental production builds.** Unchanged modules are reused from the cache, and output stays byte-identical to a cold build. *Done when:* the real-app reproducibility test also times the warm build.
146. [ ] **Large-app benchmark.** A generated 1,000-route, 10,000-module dashboard fixture with a build-time threshold. *Done when:* the benchmark runs in CI with a threshold.
147. [ ] **`--profile` trace output** (Chrome trace format) for every build phase. *Done when:* a test loads the trace and finds each phase.
148. [ ] **Binary under 20 MB.** Today it is 42 MB; feature-gate wasmtime and QuickJS, and strip unused features. *Done when:* a size check in release CI enforces it.
149. [ ] **Release build of pledgepack under 15 minutes** on CI (it took 20 to 37 minutes locally on 2026-12-11/12). *Done when:* the CI job duration is tracked against a threshold.
150. [ ] **Fix the intermittent rustc crash.** `STATUS_STACK_BUFFER_OVERRUN` and "invalid metadata" failures under parallel builds on Windows: find the cause (memory, AV, linker) and document or fix it. *Done when:* 20 consecutive Windows CI builds pass with the default jobs setting.
151. [ ] **Memory per module.** Peak memory per 10,000 modules is measured and capped. *Done when:* the metric has a threshold in CI.
152. [ ] **Parallel graph walk measured.** Graph building scales with cores up to 8. *Done when:* a scaling benchmark is committed.
153. [ ] **No quadratic paths.** Audit and benchmark chunk assembly, export-demand analysis and HTML injection on big inputs. *Done when:* each has a 10× input benchmark with linear growth.
154. [ ] **Fewer workspace dependencies.** Cut workspace dependencies from 70 by removing unused ones. *Done when:* `cargo machete` (or equivalent) passes in CI and the count is lower.

## F. Correctness (155–166)

155. [ ] **Differential testing against esbuild.** Run the 200 most-downloaded browser packages through both bundlers and compare runtime behaviour. *Done when:* the corpus job runs weekly and failures are triaged.
156. [ ] **CommonJS interop conformance**: `__esModule`, default and namespace interop, `module.exports` reassignment. *Done when:* a conformance suite matching Node's semantics passes.
157. [ ] **Circular dependencies and top-level await** ordering matches ESM semantics. *Done when:* the spec-derived fixtures pass.
158. [ ] **`exports` and `imports` conditions** conformance against Node's resolver tests. *Done when:* the ported conformance suite passes.
159. [ ] **`browser` field and `sideEffects`** handling verified on real packages. *Done when:* fixtures from real packages pass.
160. [ ] **Import attributes and JSON modules** (`with { type: 'json' }`). *Done when:* tests cover JSON, CSS and unknown types (refused).
161. [ ] **Dynamic `import()` with template strings** limited to declared globs. *Done when:* tests cover allowed and refused patterns.
162. [ ] **Workers** bundled with their own graph, SRI and CSP. *Done when:* a browser test loads a worker under strict CSP.
163. [ ] **Unicode and long file paths** on Windows, macOS and Linux. *Done when:* the cross-OS fixture with such names builds identically.
164. [ ] **The `require` pruning stays safe.** The 2026-12-12 dead-`require` pruning never drops a live dependency. *Done when:* property tests on generated CJS find no runtime "module not found".
165. [ ] **Error recovery.** A syntax error in one module reports all errors in the build, not just the first, and never panics. *Done when:* a multi-error fixture shows every error.
166. [ ] **No panics on any input.** Every parser and every public CLI path returns an error instead of panicking. *Done when:* a fuzz job over the CLI entry points runs in CI with no panics.

## G. Security (167–180)

167. [x] **Host-level `net` capabilities.** Report which hosts each module contacts (from literal URLs) so PledgeStack can enforce egress at runtime. *Done when:* the capability report lists hosts for a fixture. ↔ PJ-146 **Status:** with a v2 policy `net` is reported as `net:<host>` per literal URL given to `fetch`/`new WebSocket` (strings, templates, concatenation, same-file consts, `new URL`), plus bare `net` when some target is unknown; in `capabilities_report` and `server.entries[*].capabilities` (CONTRACT-NOTES "§4 host qualifiers"): `net_capabilities_carry_hosts_from_literal_urls`, `url_target_reads_hosts_from_literal_urls`, `v3_capability_report_lists_contacted_hosts`.
168. [ ] **New-package capability gate.** A package whose capabilities exceed its grant fails the build with the package, the capability and the import chain. *Done when:* the contract test adds such a package. ↔ PJ-152
169. [x] **Detect hidden code execution**: `Function(...)`, `setTimeout(string)`, `import(variable)` and encoded `eval`. *Done when:* each pattern triggers PP-CAP-001 `eval` in tests. **Status:** `Function(...)`, `new Function`, `setTimeout`/`setInterval` with a string, template or concatenation, `import(variable)`, `globalThis.eval`, `window['ev'+'al']`, `window[atob(...)]` and `x.constructor.constructor` are the `eval` capability (PP-CAP-001 unless granted); shadowed names and plain `window[name]` are not: `hidden_code_execution_patterns_need_eval`.
170. [x] **Scan output for secrets.** Look for high-entropy tokens and known key formats (AWS, Stripe, GitHub) in every emitted file. *Done when:* a seeded key fails the build with PP-SEC-003 (CONTRACT bump). **Status:** PP-SEC-003 with file/line/column and a redacted message, entropy tier with `secrets.scan_output`: `v3_seeded_key_in_output_is_sec_003`.
171. [x] **node_modules integrity.** Package contents are checked against the lockfile integrity hashes before bundling. *Done when:* a modified package fails the build in strict mode. **Status:** `integrity.node_modules` (`warn`/`error`): every bundled package must be in `package-lock.json` at its install path with the locked version, and its installed files must hash the same as the first time that locked integrity was seen (the lockfile hash is of the tarball, which is gone after install, so contents are pinned on first use in `<cache>/integrity.json`). A modified package fails the build: `v3_modified_package_is_int_001`, `modified_unlocked_and_mismatched_packages_are_int_001`. pnpm and yarn lockfiles are not read yet.
172. [x] **Install-script report.** List packages with install scripts and native binaries in the capabilities report. *Done when:* fixture packages show up in the report. **Status:** manifest v3 `install_report` (additive; not in `capabilities_report`, whose names pledgejs validates against the contract vocabulary — CONTRACT-NOTES 2026-12-12) lists bundled and external packages with install scripts or native code: `v3_install_report_lists_install_script_and_native_packages`.
173. [ ] **Plugin resource limits.** WASM and QuickJS plugins get memory, time and output-size limits. *Done when:* tests show a runaway plugin is stopped with a clear error.
174. [ ] **Manifest signing-key rotation and revocation**, with a key ID in the signature envelope. *Done when:* tests verify with a rotated key and refuse a revoked one.
175. [ ] **Transparency log for releases.** Release signatures are recorded in Rekor and `pledge update` checks inclusion. *Done when:* the update test checks an inclusion proof (mocked offline).
176. [ ] **Fuzz the resolver and the `.env` parser** (beyond old goal 70). *Done when:* both targets run in the fuzz CI job.
177. [ ] **`strict-dynamic` CSP support.** Nonce or hash bootstrapping that lets the preload graph load without listing every file. *Done when:* a browser test under `strict-dynamic` loads every route.
178. [ ] **Supply-chain policy for the Zig toolchain and native code**: pinned versions, verified downloads, a documented build. *Done when:* CI verifies the Zig toolchain hash.
179. [ ] **Security regression corpus.** Every fixed security bug has a named test in one corpus, listed in SECURITY.md. *Done when:* a checker links SECURITY.md entries to tests.
180. [ ] **Threat model for the new surfaces**: server bundles, the dev server as default, and island loading. *Done when:* docs/SECURITY.md §8 covers each, with a mitigating test per threat.

## H. Reproducibility and supply chain (181–190)

181. [ ] **Identical output on Linux, macOS and Windows** for the same sources. *Done when:* the cross-OS CI job compares hashes and fails on any difference.
182. [ ] **Reproducible pledgepack binaries.** Two builds of the same commit give the same binary on Linux. *Done when:* CI builds twice and compares.
183. [ ] **`pledge verify` on a real app in CI.** The default template, cold and warm. *Done when:* the job runs on every pull request in both repos.
184. [ ] **Plugin lockfile.** Installed plugins are pinned by hash in a lockfile checked at build time. *Done when:* a modified plugin fails the build.
185. [ ] **`cargo vet` (or equivalent) audits** for all dependencies, with exemptions reviewed. *Done when:* the vet job is required in CI.
186. [ ] **Replace unmaintained crates** (`bincode`, `paste`, `fxhash`) or record why each stays. *Done when:* `.cargo/audit.toml` has no ignore without a dated decision.
187. [ ] **Get off the lightningcss alpha** once a stable release exists, or vendor-pin it with a review. *Done when:* the accepted-risk entry is removed or re-dated with a reason.
188. [ ] **MSRV policy.** A minimum Rust version, tested in CI. *Done when:* the MSRV job passes.
189. [ ] **Publish 0.6.0 with everything above that is done.** npm and crates.io releases with provenance, SBOM and signatures. *Done when:* a release exists and `pledge update` verifies it. (Needs a maintainer.)
190. [ ] **pledgejs depends on the published version.** pledgejs bumps its `pledgepack` range to the published release, and `PLEDGEPACK_BINARY` is no longer needed in CI. *Done when:* pledgejs CI runs on the published binary.

## I. Tooling and operations (191–200)

191. [ ] **`pledge explain <module>`** shows why a module is in a chunk, with the import chain. *Done when:* tests cover a vendor and an island module.
192. [ ] **Bundle analyzer.** A treemap HTML report built from manifest v3, raw and brotli. *Done when:* a golden test covers the report data.
193. [ ] **JSON output for every command** with a documented schema. *Done when:* each command's `--json` output validates against its schema.
194. [ ] **Stable exit codes**, documented, with tests per code. *Done when:* the exit-code table in docs matches the tests.
195. [ ] **Crash reports with redaction.** Panics write a local report without paths, env values or source text. *Done when:* a forced panic yields a redacted report.
196. [ ] **Contract v3 tests from both repos.** Manifest v3 and policy v2 golden files shared and checked byte for byte in both CIs. *Done when:* the cross-repo job is required in both repos.
197. [ ] **Deprecation process.** Every removed flag or config key gets a warning release and a `migrate` rule first. *Done when:* `migrate` tests cover each removal since 0.5.0.
198. [x] **Docs for every PP diagnostic code** with cause, fix and example. *Done when:* a test checks every code in the source has a docs entry. **Status:** `docs/diagnostics/` has cause, fix and example per code; `every_diagnostic_code_has_a_docs_page` also fails on any `PP-XXX-NNN` in the sources that is not a known code.
199. [ ] **Single-command contributor setup.** `scripts/setup` installs Zig, Rust and the test tools and checks versions. *Done when:* a clean-container CI job runs setup and the tests.
200. [ ] **1.0 readiness review**, together with pledgejs goal 200: every goal in both roadmaps done or decided, and STATUS.md matches reality. *Done when:* the review is recorded with sign-off.
