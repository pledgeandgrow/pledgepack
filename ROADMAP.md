# PledgePack: 100 Goals

> Created 2026-12-11. PledgePack had no roadmap file: the README pointed to a
> missing `docs/ROADMAP.md`, and 41 files cite a missing
> `PRODUCTION-READINESS-100.md`. This file replaces both. Direction:
> PledgePack is the build engine of PledgeStack
> ([../pledgejs/VISION.md](../pledgejs/VISION.md)). Security goal register
> (goal IDs cited in code): [docs/SECURITY-100.md](docs/SECURITY-100.md).
> Next goals (101–200): [ROADMAP-2.md](ROADMAP-2.md).
>
> Rule: a goal is `[x]` only when it is verified by a command or a named test
> that runs in CI. Legend: `[ ]` open · `[~]` partial · `[x]` done.

## Current state (verified 2026-12-11, Windows x86_64, cargo 1.97.0, zig 0.16.0)

Branch `vision-100`, version 0.5.0 (unpublished). "PR-100 #N" in code
comments cites the retired production-readiness register (in git history,
see commit `2fa4aa1` and earlier); current goal IDs are this file and
[docs/SECURITY-100.md](docs/SECURITY-100.md).

| Check | Result |
|---|---|
| `cargo build --workspace --release` | passes, 0 warnings (37m24s from clean with `-j 2`, fat LTO); `target/release/pledge.exe` 42.1 MB |
| `cargo test --workspace -j 2` | 1192 passed, 0 failed, 6 ignored (45 suites; the 31 WASM e2e tests run because the guests are built) |
| `cargo clippy --workspace --all-targets -- -D warnings` | passes |
| Debug `pledge.exe` | 91.3 MB (was 100.3 MB) |
| pledgejs contract | v2: `--framework`/`--policy`, diagnostics + exit 3, manifest `schema_version` 2; golden files in `tests/fixtures/contract/` |
| Counts | generated in [docs/STATUS.md](docs/STATUS.md) |
| Goals | 62 done, 21 partial, 17 open |

Open problems that matter most: output is still the `__pp` module
registry, not scope-hoisted ESM (61); no published benchmarks (66); cache
integrity section E (56–60) untouched; release-pipeline goals need a real
release to prove.

---

## A. Fix what is broken now (1–20)

1. [x] **Fix HTML injection without `<head>`.** Synthesize `<head>` or insert after `<html>`/doctype. *Done when:* a fixture without `<head>` produces valid HTML, checked by a parser in a test. — Fixed by `crates/core/src/html_doc.rs` (all injectors). Tests: `html_without_head_gets_one_and_stays_valid`, `html_without_head_builds_valid_document`.
2. [x] **Align SRI hash with its test.** Decide sha384 (recommended) and update `build_output_e2e.rs`. — sha384 is the default (`security.sriAlgorithm`). Test: `sri_integrity_attributes_are_injected_into_index_html`.
3. [x] **Regenerate `--help` snapshots.** `cli_help_docs.rs` passes. — Test: `help_output_matches_snapshots`.
4. [x] **Remove the `security init` doc reference** or implement it (goal 92 of SECURITY-100, goal 74 here). — `security init` dropped (goal 92). Test: `docs_only_reference_real_commands`.
5. [x] **Fix the clippy error** at `plugin_registry.rs:775`. *Done when:* `cargo clippy --workspace --all-targets -- -D warnings` passes for every crate. — Fixed; `cargo clippy --workspace --all-targets -- -D warnings` passes.
6. [x] **Make `cargo test --workspace` self-sufficient.** Build the guest component in a build script, or mark the 31 WASM e2e tests `#[ignore]` with a dedicated CI job that builds it first. *Done when:* a clean checkout's default `cargo test` is green. — `crates/wasm-plugin-host/build.rs` enables the 31 e2e tests only when the guest artifacts exist; CI builds both guests first, so every e2e test runs there. Proof: `cargo test --workspace` green on a clean checkout.
7. [x] **Land the WASM sandbox work.** Commit the 9-file diff once goals 1–6 pass. — Landed as the first commit on `vision-100`. Tests: `undeclared_filesystem_import_fails_instantiation`, `sidecar_limits_cannot_exceed_host_ceiling`.
8. [~] **Fix test memory use.** Set `jobs` / test-thread limits in `.cargo/config.toml` or reduce test binary count. *Done when:* `cargo test --workspace` completes on a 16 GB machine without flags. — `.cargo/config.toml` sets `jobs = 4`; `[profile.dev]` uses line-tables-only debug info (debug `pledge.exe` 100.3 MB → see goal 27). Remaining: confirm an unflagged `cargo test --workspace` on a 16 GB machine (this machine has 32 GB and the run used `-j 2`).
9. [x] **Repoint 41 references to `PRODUCTION-READINESS-100.md`** to this file or SECURITY-100 (SECURITY-100 #96). — All references point to `PR-100` (the retired register, kept in git history) or this file. Test: `no_references_to_deleted_production_readiness_register`.
10. [x] **Fix the README.** Point to `ROADMAP.md`; remove the `docs/ROADMAP.md` tree entry. — README points to ROADMAP.md and docs/STATUS.md. Test: `docs_relative_links_resolve`.
11. [x] **Fix `CONNECTION.md`.** Version range `^0.4.2`, generated from `package.json`. — Versions come from `package.json` (`<!-- pkg-version -->` marker). Test: `connection_doc_matches_package_version`.
12. [x] **Fix the missing-entry error.** Say where the entry default comes from when no config file exists. — Test: `missing_entry_without_config_names_the_default`.
13. [x] **Plain apps default to no framework.** PledgeStack adapter runs only when detected or configured. — Default `framework` is `auto`; the PledgeStack adapter runs only with `--framework pledgestack` or `--policy` (CONTRACT §2). Test: `plain_build_writes_no_pledgestack_artifacts`.
14. [x] **Remove the "Rollup-quality output" claim** until goal 61 lands. — Removed from `package.json` and the CLI `about`. Test: `no_unproven_marketing_claims`.
15. [x] **Remove the "faster than Vite" claim** until goal 66 publishes results. — Removed. Test: `no_unproven_marketing_claims`.
16. [x] **Re-verify or prune "Done" tables** in `docs/ANALYSIS.md` and `docs/ARCHITECTURE.md`. Every remaining "Done" links to a test. — `docs/ANALYSIS.md` (unverified "Done" scorecard) deleted; ARCHITECTURE.md makes no status claims. Test: `no_unproven_marketing_claims`.
17. [x] **lightningcss re-review (due 2026-12-15).** Re-assess the alpha.72 accepted risk in `docs/LIMITATIONS.md`. — Re-reviewed 2026-12-11: still no stable release, no advisory; next review 2027-03-15. Test: `lightningcss_risk_review_is_not_overdue`.
18. [x] **Repoint "roadmap" comments in code.** `core/src/advanced.rs`, `asset_pipeline.rs`, `css_features.rs` cite numbered items of a roadmap that no longer exists. — Test: `no_source_comments_cite_a_missing_roadmap`.
19. [x] **Generated counts.** Test and LOC counts in docs come from a script, not hand edits. — `scripts/update-status.sh` regenerates the counts block of docs/STATUS.md. Test: `status_page_counts_are_current`.
20. [x] **One status page.** `ANALYSIS.md`, `LIMITATIONS.md` and the status parts of `ARCHITECTURE.md` collapse into a generated status page plus this file. — `docs/STATUS.md` replaces ANALYSIS.md and LIMITATIONS.md. Test: `status_page_counts_are_current`.

## B. Focus on PledgeStack (21–30)

21. [x] **Remove `adapter-react`.** Dead code: built and discarded. — Crate removed (decision: React-only per VISION). Test: `framework_deps_maps_known_templates_to_their_packages`.
22. [x] **Remove `adapter-solid`.** Same. — Crate removed. Test: `framework_deps_maps_known_templates_to_their_packages`.
23. [x] **Decide `adapter-next` and `adapter-tanstack`.** PledgePack serves PledgeStack; move these out unless there is a user. — Decided: removed. No PledgeStack user; a config naming `next`/`tanstack` is an error. Test: `framework_deps_maps_known_templates_to_their_packages`.
24. [x] **Decide Vue/Svelte SFC transforms.** PledgeStack is React-only; remove partial Svelte SFC support or label it unsupported. — Decided: removed. `.vue`/`.svelte`/`.astro` imports fail with an "unsupported" error; `transform/sfc.rs` deleted. Test: `sfc_sources_are_rejected_as_unsupported`.
25. [~] **Move side features out of the core binary.** Telemetry dashboard, playground, i18n, built-in test runner and visual regression become optional crates or are removed. — Unused `presets.rs` and the non-React presets removed. Remaining: telemetry dashboard, playground, i18n, test runner and visual regression are still in core.
26. [~] **Audit `core/src/advanced.rs` ("roadmap v2" items).** Keep what PledgeStack uses, delete the rest. — Post-build sitemap/meta hooks now run only in PledgeStack mode; the fake `description` meta tag is gone. Remaining: delete the unused web-component/federation/GraphQL items.
27. [x] **Shrink the debug binary.** From ~100 MB; record release and debug sizes in the status page. — Debug `pledge.exe`: 100.3 MB → 91.3 MB; release: 42.1 MB (recorded in docs/STATUS.md). Proof: `cargo build --workspace --release`.
28. [ ] **Cut cold build time.** From 6m44s; measure per-crate compile time and drop unused dependencies.
29. [x] **Measure the shrink.** Record LOC, crate count and dependency count before and after section B. — Before section B (`2fa4aa1`): 16 crates, 73 workspace deps, 744 locked packages, 143 Rust files, 95,687 non-blank lines, 1,154 tests. After: see the generated block in docs/STATUS.md and 740 locked packages. Test: `status_page_counts_are_current`.
30. [ ] **Single supported config surface.** One config file format, one schema (`.pp-schema.json`), generated types.

## C. Build engine for the secure core (31–45)

These are the PledgePack halves of PledgeStack's secure-core goals.

31. [x] **Capability graph check.** Given capability manifests, fail the build when an ungranted module reaches `node:fs`, `child_process`, `net`, `fetch`. npm packages get none by default. — `crates/core/src/policy_graph.rs`, PP-CAP-001. Tests: `capability_violation_exits_3_with_diagnostics`, `capability_check_reports_ungranted_fs_with_import_chain`, `packages_get_no_capabilities_by_default`.
32. [x] **Client-bundle secret leak check.** Fail the build if a module marked secret or server-only is reachable from a client entry. — PP-SEC-001/PP-SEC-002. Tests: `client_env_leak_exits_3`, `secret_checks_report_marker_and_env`.
33. [x] **Server/client boundary check.** Client graph reaching a server-only effect is an error with the import chain printed. — PP-BND-001 with `import_chain`. Tests: `boundary_violation_exits_3`, `boundary_check_reports_server_only_module_in_client_graph`.
34. [x] **No inline scripts.** Emitted HTML uses external scripts only, or nonce/hash-ready inline code. — PP-CSP-001 under `inline_scripts: forbid`; the dev HMR client is an external script. Tests: `inline_script_is_csp_001_and_styles_are_hashed`, `hmr_client_is_external_and_trusted_types_safe`.
35. [x] **CSP hash manifest.** Emit the hashes PledgeStack needs for a strict CSP. — `csp.script_hashes`/`csp.style_hashes` in manifest v2. Test: `inline_script_is_csp_001_and_styles_are_hashed`.
36. [x] **Trusted-Types-compatible output.** The runtime and HMR client never assign raw strings to DOM sinks. — HMR client writes DOM only via textContent/createElement and the `pledge#hmr` policy; the `__pp` runtime uses no DOM sink. Tests: `hmr_client_is_external_and_trusted_types_safe`, `runtime_prelude_uses_no_dom_sinks`.
37. [x] **SRI on by default** for every emitted script and stylesheet. — On by default (sha384, `crossorigin`). Test: `framework_flag_writes_manifest_v2_with_matching_sri`.
38. [~] **Reproducible builds.** Same inputs give byte-identical output across machines and runs. *Done when:* CI builds twice on two OSes and compares hashes. — Same sources in two directories give byte-identical trees (`SOURCE_DATE_EPOCH` honoured, config hash machine-independent). Real-shaped apps too: out dir `.pledge/` with no build history in it, vendor modules in path order, aliases sorted, transform cache keyed on version/mode/env, so cold, warm-cache and relocated builds match. Tests: `reproducible_build_and_verify_dist_against`, `cold_warm_and_relocated_builds_of_a_real_shaped_app_are_identical`. CI jobs `reproducible` (Linux + Windows) and `reproducible-compare` exist. Remaining: their first CI run.
39. [x] **`verify` support.** A signed build manifest PledgeStack's `pledge verify` can check against a deployment. — `pledge verify-dist <dir> --against <dir2>` plus the signed `.pledge-manifest.json`. Tests: `reproducible_build_and_verify_dist_against`, `dist_manifest_signature_verifies`.
40. [ ] **Offline builds.** No network access during `build`; any fetch is a declared, cached input.
41. [x] **Dependency capability report.** List which packages use fs, net, eval or child processes. — `capabilities_report` in manifest v2. Test: `granted_capabilities_pass_and_are_reported`.
42. [x] **Taint-friendly source maps.** Production source maps off or private by default; no absolute paths. — Production builds emit no maps unless `sourceMaps` is set; no absolute paths. Test: `production_output_has_no_source_maps_or_absolute_paths`.
43. [~] **Production error sanitization (SECURITY-100 #70).** No absolute paths or stack traces in emitted output. — No absolute paths in output (`production_output_has_no_source_maps_or_absolute_paths`). Remaining: stack traces/env names in error output (SECURITY-100 #70).
44. [x] **Hydration serialization parity (SECURITY-100 #71).** One audited serializer for the PledgeStack adapter. — Handed to pledgejs per CONTRACT §8: the PledgeStack adapter serializes no hydration data.
45. [x] **Adapter codegen escaping sweep (SECURITY-100 #77).** Escaping audit applied to all generated router code. — Router codegen and `js_str` run over the adversarial corpus. Tests: `router_codegen_parses_with_hostile_route_files`, `js_str_round_trips_every_hostile_name`.

## D. WASM plugin sandbox (46–55) — SECURITY-100 section E

46. [x] **Manifest-driven WASI linking (#41).** — Tests: `sidecar_capability_maps_to_filesystem_linkage`, `undeclared_filesystem_import_fails_instantiation`.
47. [x] **Per-plugin resource limits (#42).** Fuel, memory and table caps from config, never above the host ceiling. — Tests: `sidecar_fuel_limit_traps_exhausted_hook`, `sidecar_limits_cannot_exceed_host_ceiling`.
48. [x] **Opt-in preopened dirs (#43).** — Tests: `declared_fs_capability_links_filesystem_with_confined_preopens`, `preopens_without_fs_capability_refused`.
49. [x] **Instance-pool hygiene (#44).** — Test: `instance_pool_pins_to_first_plugin_identity`.
50. [x] **WASM signature parity test (#45).** — Tests: `signed_wasm_plugin_loads_through_sig_sidecar`, `tampered_wasm_plugin_bytes_fail_hash_check`.
51. [x] **WIT world minimization (#46).** — Test: `wit_world_declares_only_three_host_imports`.
52. [x] **Host-side result validation (#47).** — Tests: `emit_file_refuses_traversal_names`, `output_id_validation_matches_js_path_guard`.
53. [x] **Trap sanitization (#48).** — Tests: `trap_error_does_not_leak_host_paths_or_backtrace`, `wasm_error_is_length_bounded`.
54. [x] **Unsafe WASM features audit (#49).** — Tests: `engine_rejects_shared_memory_modules`, `engine_rejects_relaxed_simd`, `engine_rejects_memory64`.
55. [x] **Malicious-guest e2e (#50).** — Tests: `undeclared_filesystem_import_fails_instantiation`, `unimplementable_capability_refuses_load`.

## E. Cache integrity (56–60) — SECURITY-100 section F

56. [ ] **Remote cache TLS pinning (#51).**
57. [ ] **Remote response caps and streaming verification (#52).**
58. [ ] **Signed entry expiry and signer identity (#53, #54).**
59. [ ] **`cache rotate-key` and cache dir permissions (#55, #56).**
60. [ ] **Graph cache freshness, OSV cache integrity, atomic publish, format floor (#57–#60).**

## F. Output quality and performance (61–68)

61. [ ] **Scope-hoisted ESM output.** Replace the `__pp.def/__pp.req` registry for production builds.
62. [ ] **Tree-shaking measurement.** Fixtures with known dead code; output size asserted.
63. [~] **Chunking strategy.** Shared-chunk splitting for multi-island dashboard pages, with a JS budget report per route. — Per-route JS bytes are reported in manifest v2 (`js_bytes`). Remaining: shared-chunk splitting for multi-island pages.
64. [x] **Per-route JS budget enforcement.** Fail or warn when a route exceeds its budget (PledgeStack islands). — PP-BUD-001 (error in strict, warning in standard). Test: `js_budget_is_error_in_strict_and_warning_in_standard`.
65. [ ] **CSS per route.** Only the CSS a route uses ships with it.
66. [ ] **Publish benchmarks.** Run `bench/run.mjs` against esbuild, rolldown, rspack and Vite in CI; commit results with machine details.
67. [ ] **Dev server per-module plugin hooks** (LIMITATIONS: not run in dev today).
68. [ ] **`enforce: post` plugin ordering** (LIMITATIONS: transform runs before the TS transform).

## G. Input validation and hardening (69–78) — SECURITY-100 sections G–H

69. [x] **Escaping property tests (#61).** — Adversarial corpus plus a property test over arbitrary strings. Tests: `js_str_round_trips_every_hostile_name`, `js_str_never_breaks_out_of_a_literal`.
70. [~] **Fuzz the new parsers (#62).** HTML tag scanner and the others, run in CI. — Fuzz targets `html_doc` and `build_policy` added (run by the `fuzz-smoke` CI job) plus `html_doc_never_panics_and_always_injects`. Remaining: fs_guard lexer, `.env` parser, import-map builder, CSP analyzer.
71. [ ] **Router pattern ReDoS audit (#63).**
72. [ ] **Service-worker pattern validation (#64).**
73. [x] **`define` value restriction and prototype-key guard (#65, #66).** — Test: `config_rejects_prototype_keys_and_non_json_defines`.
74. [~] **Scaffold, sitemap, i18n and `base` validation (#67–#69).** — Scaffold names and sitemap done: `create_rejects_path_like_project_names`, `sitemap_escapes_hostile_page_names`. Remaining: i18n containment (#68), `base` validation (#69).
75. [x] **PledgeStack request limits and CSRF helper (#72, #73)** — or explicitly hand them to pledgejs and close here. — Handed to pledgejs per CONTRACT §8 (request limits and CSRF are runtime concerns).
76. [x] **Session helper and server-action endpoint hardening (#74, #78)** — same decision. — Handed to pledgejs per CONTRACT §8.
77. [x] **`.psx` route codegen validation (#75)** — or remove with PSX. — Removed with PSX (CONTRACT §8): no `.psx`/`.ps` discovery, copying or module kind. Tests: `test_backend_ext_from_str`, `psx_is_not_a_module_kind`.
78. [~] **Client-router DOM audit and middleware trust docs (#79, #80).** — Client-router DOM audit done: `router_codegen_parses_with_hostile_route_files`. Remaining: middleware trust docs (#80).

## H. Supply chain and release (79–90) — SECURITY-100 section I

79. [~] **SLSA provenance (#81).** — `scripts/slsa-provenance.sh` + a release step attach a cosign-signed SLSA v1 attestation per archive. Remaining: a real release run (needs publishing).
80. [~] **npm `--provenance` with sigstore bundle (#82).** — `npm publish --provenance` is in release.yml. Remaining: a real publish.
81. [~] **crates.io trusted publishing (#83).** — `scripts/crates-io-trusted-token.sh` (OIDC → short-lived token). Remaining: configure the trusted publisher on crates.io and publish.
82. [~] **Signed SBOM attached to releases (#84).** — The SBOM is generated and cosign-signed with the other release artifacts. Remaining: a real release run.
83. [x] **Zig dependency pinning check (#85).** — Test: `zig_dependencies_are_hash_pinned`.
84. [~] **Minimum release-age policy for new dependencies (#86).** — `scripts/check-dependency-age.sh` runs in CI on pull requests (7 days). Remaining: its first PR run (needs network).
85. [x] **Deterministic plugin installs (#87).** — Installs pin exact versions and print a lockfile diff. Test: `plugin_install_pins_exact_versions_and_summarizes_lockfile`.
86. [x] **Verified self-update (#88).** — `pledge update` sets `PLEDGE_REQUIRE_SIGNATURE=1`. Test: `self_update_requires_signatures`.
87. [~] **Binary hardening flags (#89).** Control-flow guard, RELRO, PIE where the platform supports them. — CFG on Windows (`-C control-flow-guard` in release.yml); `scripts/check-hardening.sh` checks PIE/RELRO/BIND_NOW/NX (Linux), PIE (macOS), CFG/ASLR/NX (Windows) in CI. Remaining: first release run.
88. [~] **OpenSSF Scorecard (#90).** — `.github/workflows/scorecard.yml` + disclosure SLA in docs/SECURITY.md. Remaining: a public repo run and the badge.
89. [~] **Cosign signature required, not best-effort,** in `postinstall.js` once signatures are published. — `PLEDGE_REQUIRE_SIGNATURE=1` enforces it (and `pledge update` sets it). Remaining: make it the default once signatures are published.
90. [~] **Release channels in step with PledgeStack.** `canary`, `stable`, `lts`, with a compatibility table. — The compatibility table is in docs/CONNECTION.md. Remaining: channels in practice (needs releases).

## I. Proof and operations (91–100) — SECURITY-100 section J

91. [x] **`doctor` security section (#91).** — Doctor reports readable env files, HTTP/unsigned remote cache, broad capability grants, unsigned plugins. Tests: `doctor_security_section_reports_http_cache_and_broad_grants`, `doctor_warns_when_plugin_signing_is_off_or_keyless`.
92. [x] **`security init` (#92)** — or drop it in favour of PledgeStack's `pledge doctor`. — Dropped (CONTRACT §8): PledgeStack's `pledge doctor` covers it. Test: `docs_only_reference_real_commands`.
93. [ ] **Browser e2e for controls (#93).** Headless tests proving CSP, SRI and Trusted Types.
94. [x] **Adversarial fixture corpus (#94).** — `tests/fixtures/adversarial/names.txt`. Tests: `js_str_round_trips_every_hostile_name`, `router_codegen_parses_with_hostile_route_files`.
95. [x] **Windows path-trick integration tests (#95).** — Real NTFS streams, trailing dots, device names, verbatim paths (windows-latest CI). Test: `windows_path_tricks_are_refused_on_a_real_filesystem`.
96. [x] **Named regression test per fix (#97).** A checker like pledgejs's `check-security-tests.mjs`, run in CI. — Test: `every_done_goal_names_an_existing_test`.
97. [~] **Extend `strict` coverage (#98).** — SECURITY-100 #98 unchanged: remaining capability-allowlist freeze decision.
98. [~] **Cross-repo CI with pledgejs.** Manifest contract, HMR and e2e smoke built from both repos. — CI job `contract` runs `contract_e2e` and the golden files, and runs pledgejs's checker when the sibling repo is available. Remaining: the pledgejs-side checker (owned by pledgejs).
99. [x] **Ops hardening guide (#99).** — docs/SECURITY.md §7. Test: `ops_guide_lists_every_generated_header`.
100. [~] **External review (#100).** Independent audit and a published threat model. — Threat model summary published in docs/SECURITY.md §8. Remaining: an independent audit (needs people).
