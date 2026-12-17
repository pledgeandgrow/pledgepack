# SECURITY-100 — PledgeJS & PledgePack Security Roadmap

100 goals that take the project from "hardened bundler" to a framework that can
honestly be marketed to security-sensitive users. Ordered by subsystem, not
priority — each goal names the code it touches so a reviewer can verify it.

This is the **sibling of `pledgejs/docs/SECURITY-100.md`** — the framework-side
roadmap in the sibling repo. Goals marked `⇄ PJ-N` have a matching goal on the
pledgejs side; the sync contract table lives at the bottom of that file.

This document supersedes `PRODUCTION-READINESS-100.md` (deleted) for the
security scope. Some code comments still reference that file's goal numbers —
goal 96 below tracks repointing them.

**Already done** (sprints 1–3, verified in-tree): SHA-384 SRI on real tags,
extended secret scanning (`.map`/escaped/`${VAR}` provenance), codegen escaping
at all known sinks, dev-server UNC/overlay/proxy hardening, Ed25519-signed
remote cache + MAC'd local packs, CSP raw-byte hashes + meta fallback,
`security.preset: "strict"`, OSV.dev vulnerability scanning, WASI selective
linking, default-deny capability audit, SHA-pinned CI actions, `SECURITY.md`.

Legend: `[ ]` open · `[~]` partial · `[x]` done.

---

## A. Output integrity & browser-side defenses

1. [x] **CSP nonce mode.** Covered framework-side: the PledgeStack handler
   generates a per-request nonce (`generateCspNonce`) and stamps it on every
   emitted `<script>` via `applyScriptSecurity`. Pledgepack's static output
   keeps hash-based CSP (nonces are meaningless without a per-request
   server). Done: `script-src 'strict-dynamic'` was evaluated and shipped
   as `csp: 'strict-dynamic'` (ROADMAP-2 goal 177): one hashed bootstrap
   instead of a file allowlist; every route's lazy chunk loads under it in
   Chromium, as `<meta>` and as a header, with SRI and Trusted Types still
   enforced, and a plain build under the same header is blocked
   (`strict_dynamic_csp_loads_every_route_in_the_browser`, ran locally
   2026-12-13 in Chrome).
2. [x] **CSP violation reporting.** `security.reportUri` emits a
   `report-uri` directive in the generated CSP; the dev server exposes
   `POST /__pledge_csp_report` (body-capped, logs to dev console). The
   framework's runtime collector is `/__pledge__/csp-report`. Remaining:
   surfacing reports in the HMR overlay. Test:
   `create_app_csp_report_endpoint_accepts_and_caps`.
3. [x] **Full security header set.** `_headers` file and `preview`/`serve`
   emit: `Referrer-Policy`, `Permissions-Policy`, `frame-ancestors` (done in
   CSP), `Cross-Origin-Opener-Policy`/`Cross-Origin-Embedder-Policy` opt-in
   for `SharedArrayBuffer` builds (`security.coep = true`).
4. [x] **Trusted Types policy generation.** `security.trustedTypes = true`
   adds `require-trusted-types-for 'script'` to the generated CSP (`_headers`
   + `<meta>`). Test: `csp_wasm_and_trusted_types_directives`.
5. [x] **SRI on `<link rel="modulepreload">`/preload.** `security.rs`
   injects integrity on stylesheet, modulepreload, and preload links.
   Test: `sri_injects_into_preload_hints`.
6. [x] **`wasm-src`/`worker-src` CSP directives** — `worker-src 'self'` is
   always emitted; when the build emits `.wasm`, `wasm-src 'self'` +
   `'wasm-unsafe-eval'` in script-src are added automatically. Test:
   `csp_wasm_and_trusted_types_directives`.
7. [x] **HTML injection sanitizer.** Every interpolation sink in `html.rs`
   (meta `name`/`content`, `<title>`, entry `src`, css/preload/prefetch
   `href`s) now goes through `escape_html_attr`/`escape_html_text`. The
   app's own `index.html` template is documented as trusted code — it's
   never user-supplied at runtime.
8. [x] **Inline handler detection.** `detect_inline_handlers` scans emitted
   HTML for `on*=` attributes; strict preset fails the build, other presets
   warn loudly (they require `'unsafe-inline'` and defeat the CSP story).
9. [x] **Federation remote integrity.** Moot: module federation was removed
   in 0.5.0 (ROADMAP goal 26), so there are no remote containers to load.
   A config that still sets `federation` fails to load until `pledge
   migrate` removes it (`removed_config_keys_fail_until_migrate_removes_them`).
10. [x] **Signed output manifest.** Every build emits
    `dist/.pledge-manifest.json` — sha256 of every emitted file + config
    hash — Ed25519-signed when `PLEDGE_DIST_SIGN_KEY` is set. `pledgepack
    verify-dist <dir>` recomputes and verifies against
    `PLEDGE_DIST_TRUSTED_KEYS` (embedded key = integrity-only). Tests:
    `dist_manifest_signature_verifies`, `dist_manifest_roundtrip_and_tamper_detection`.

## B. Secrets & environment data

11. [x] **`pledgepack env audit`.** `env_cmds::env_audit` lists every var
    that will be inlined under `env_prefix` and fails the command when a
    public var's value expands (`${VAR}`) from a non-public source —
    checked against `EnvVars::expanded_from` before the build runs.
    Test: `env_audit_flags_public_expansion_from_nonpublic`.
12. [x] **Git-aware secret scanning.** `pledgepack hooks install` writes
    `.git/hooks/pre-commit` (appends to an existing hook, 0755) running
    `hooks run`, which scans each *staged blob* (`git show :file`, not the
    worktree) with `scan_code_for_secrets_full` — same rule set as the
    post-emit scan plus `security.secretPatterns` and non-public env
    values — and blocks the commit on findings.
    Test: `hooks_run_blocks_staged_secret`.
13. [x] **`.env` hygiene checks.** `env_hygiene` (inside `env audit`)
    warns on world-readable `.env*` (unix mode bits), git-tracked `.env`
    files (`git ls-files`), and a `.env` with no `.gitignore` coverage
    (`git check-ignore` — unprovable-ignore counts as an issue).
    Test: `env_hygiene_flags_ungitignored_env`.
14. [x] **`.env.example` generator.** `pledgepack env example` emits
    `.env.example` with keys from every present `.env*` file and all
    values stripped. Test: `env_example_strips_values_keeps_keys`.
15. [x] **Log/telemetry redaction.** `cli/redact.rs`:
    `RedactingMakeWriter` wraps the tracing fmt writer — the value set is
    env vars whose *names* match SECRET/TOKEN/PASSWORD/API_KEY/etc. (≥8
    chars, name-matched not entropy-matched), buffered across `write()`
    calls so a secret split over writes is still caught; error chains go
    through `redact_known_secrets`. Test: `redact_using_masks_all_secret_occurrences`.
16. [x] **Key material zeroization.** `zeroize` dep added; remote-cache
    signing seed is scrubbed after keypair derivation (never retained in
    `RemoteCache`), `PLEDGE_LOCAL_CACHE_KEY` seed + on-disk key-file bytes
    are `Zeroizing`-wrapped, and `PLEDGE_DIST_SIGN_KEY` is zeroed after
    manifest signing. Dev access token is intentionally retained (it must
    persist for the process lifetime to gate requests).
17. [x] **Secret scan: encoded forms.** `scan_code_for_secrets` checks
    each non-public env value in four renderings — raw, JSON-escaped,
    base64, and hex — so an `atob("…")` or hex-escaped exfil is still a
    hard finding. Test: `scan_detects_base64_and_hex_env_value_forms`.
18. [x] **Custom secret patterns.** `security.secretPatterns` config —
    org regexes compiled at emit time (invalid entries warn, don't crash)
    and merged into `scan_code_for_secrets_full`'s hard-finding tier for
    both build output and `hooks run`.
    Test: `scan_merges_custom_secret_patterns_as_hard_findings`.
19. [x] **Dev-token rotation & file handoff.** `pledge dev --token-file`
    reads the token from an owner-only file (`PLEDGE_DEV_TOKEN_FILE`
    records the path) instead of shell history; the gate holds the token
    behind a shared `RwLock` read per request, and
    `POST /__pledge_token_rotate` — itself behind the gate — swaps in a
    new token and rewrites the token file (0600). Rotation invalidates a
    leaked credential with no restart.
    Test: `token_rotation_replaces_the_accepted_credential`.
20. [x] **Telemetry path scrubbing.** Superseded in 0.5.0: the telemetry
    dashboard and its span exporter were removed, so PledgePack records and
    exports no build history or spans for paths to leak through.
    Test: `removed_dashboard_command_says_so`.

## C. Dev server & preview hardening

21. [x] **`create_app` parity.** The guard stack is extracted into
    `apply_dev_guard_stack` shared by `serve()` and `create_app` — proxy
    routes, compression, body limit, security headers, dev CSP, CORS
    policy, middleware headers, token gate, origin guard, rate limit.
    `dev_access_token` shares the auto-generate-on-non-loopback rule.
22. [x] **Unix socket permissions.** `bind_unix_listener` removes stale
    files, binds, and chmods the socket `0600`; `peer_uid_matches`
    (SO_PEERCRED on Linux, `getpeereid` on BSD/macOS) re-verifies the
    connecting client's effective uid at accept time — fail closed.
    Test: `unix_socket_is_owner_only_and_peer_checked` (unix-only).
23. [x] **HTTPS dev cert hygiene.** `--https` generates cert/key into a
    per-project `.pledge/dev-certs/` (dir `0700`, `.gitignore`d — no shared
    `/tmp`); the key is forced `0600` on read whether generated or
    user-supplied (`cli/main.rs`, `dev-server/lib.rs`).
24. [x] **Request timeouts & conn caps.** `serve_conns` replaces
    `axum::serve` with a hyper-util accept loop: HTTP/1
    `header_read_timeout` (`PLEDGE_DEV_HEADER_READ_TIMEOUT_SECS`, default
    15s) drops slow-loris heads; a `PLEDGE_DEV_MAX_CONNECTIONS` semaphore
    (default 2048, `0` = unlimited) closes excess accepts instead of
    queueing; TLS handshakes run per-connection under the same timeout;
    body/handler time stays under `TimeoutLayer`. Tests:
    `tests/limits_header_timeout_e2e.rs`, `tests/limits_conn_cap_e2e.rs`.
25. [x] **HMR WebSocket frame caps.** `ws.max_frame_size(64KB)` +
    `max_message_size(256KB)` on the upgrade (oversized/malformed frames
    close the socket) + 100-msgs-per-10s rate cap in the read loop.
    Test: `tests/hmr_e2e.rs::hmr_socket_closes_on_message_flood`.
26. [x] **Preview/serve hardening parity.** `apply_serve_gate` on
    non-loopback binds requires the token (`?token=`/`X-Pledge-Token`/
    cookie) AND a Host allowlist (bound host or loopback name — DNS-rebind
    defense); startup banner + README state preview is verification-only.
    Tests: `serve_gate_*` in `cli/main.rs`.
27. [x] **Proxy upstream policy.** `upstream_target_allowed` refuses
    non-http(s) schemes and privileged ports (only 80/443/>=1024);
    `Referer`, `x-pledge-token`, `?token=` and the token cookie are all
    stripped before forwarding; per-host semaphore (128) caps in-flight
    upstreams → 429. Tests: `proxy_upstream_allowlist_*`,
    `disallowed_proxy_targets_register_no_route`.
28. [x] **fs_guard adversarial corpus tests.** `adversarial_corpus_refused`
    covers `%252e` double-decode, NUL, ADS, device names, UNC/device paths,
    trailing dots/spaces on every platform.
29. [x] **Request log redaction.** `sanitize_uri_for_log` scrubs
    `token`/`key`/`signature`/`sig`/`secret`/`auth`/`password` query values
    at the one URI-logging site; audit: no `TraceLayer` exists, remaining
    request logs print `.path()` only — no `Authorization`/cookie values
    reach logs. Test: `sanitize_uri_for_log_strips_credential_params`.
30. [x] **Cookie hardening finish.** Over TLS the cookie is
    `__Host-pledge_token` with `Secure; HttpOnly; SameSite=Strict; Path=/`
    (plain name ignored under TLS); HTTP loopback keeps `pledge_token` —
    `Secure` can't exist without TLS. Test:
    `tls_honours_only_host_prefixed_token_cookie`.

## D. JS plugin runtime isolation

JS plugins load only in a `pledge` built with the `js-plugins` Cargo
feature; the default binary refuses a config that lists plugins.

31. [x] **Per-plugin QuickJS realm.** `JsPluginHost.contexts` is a
    `Vec<Context>` index-aligned with `plugins` — each plugin evaluates in a
    private realm (`init_realm`) and every hook call runs via
    `with_guarded_in(plugin_idx, …)` inside the owning realm. Tests:
    `hooks_run_in_private_realms_with_no_shared_globals` and
    `a_plugin_cannot_redefine_another_plugins_hooks` in js-plugin-host.
32. [x] **Freeze bridge objects.** `freeze_realm` runs `Object.freeze` on
    `console` + intrinsic prototypes after each plugin evaluates and makes
    the host globals non-writable/non-configurable. Test:
    `bridge_objects_and_intrinsics_are_frozen`.
33. [x] **All plugin-returned paths validated.** `resolveId` →
    `plugin_id_to_path` (canonicalize + inside-root, virtual ids never read)
    and `handleHotUpdate` targets → `fs_guard::resolve_servable` were done;
    audit found `load`/`transform` `id` params are host→plugin inputs only
    (never dereferenced — dev-server reads `path`, not plugin ids) and
    `configureServer` middleware is collected-but-never-executed (no route
    surface). Named test:
    `plugin_resolved_ids_cannot_escape_the_project_root` in engine.rs.
34. [x] **Capability→surface mapping.** The realm surface is codified and
    regression-locked: a plugin sees only ECMAScript intrinsics + injected
    `console` + its own `__pledge_plugin` binding — there is no `fetch`,
    `require`, `process`, `std`, `os`, timers, or network primitive to
    grant regardless of declared capabilities. Test:
    `realm_surface_is_intrinsics_plus_console_only` asserts the global
    allowlist verbatim.
35. [x] **Plugin output size caps.** `cap_hook_json` bounds every hook
    result to `MAX_PLUGIN_OUTPUT_BYTES` (64 MiB) — oversized dev-hook
    returns are dropped with a warning, build-hook returns error. Test:
    `oversized_hook_result_is_dropped`.
36. [x] **Signature format versioning.** `PluginTrustSidecar` carries
    `format_version` + `algorithm`; `check_format()` rejects anything but
    `1`/`ed25519-blake3` and both hosts call it before trusting fields.
    Legacy bare sidecars parse as v1. Tests:
    `unknown_sidecar_format_version_is_refused`,
    `unknown_sidecar_algorithm_is_refused`, `versioned_sidecar_accepted`.
37. [x] **`plugin sign` key management.** Keyring under `~/.pledge/keys`
    (`plugin-<name>.key`, 0600): `keygen --save <name>` stores keys,
    `plugin sign --key <name>`/single-key fallback resolves them,
    `plugin revoke --public-key` appends to `~/.pledge/keys/revoked`, and
    `PluginSecurityConfig::policy` loads the list into every verifier —
    revocation beats trust. Sigstore keyless signing remains future work.
    Tests: `keyring_save_load_default_and_revoke_lifecycle`,
    `revoked_key_fails_verification_even_when_trusted`,
    `load_revocations_parses_list_and_skips_junk`.
38. [x] **Unsigned-plugin loud mode.** `requireSigned = false` warns at
    plugin load and in `doctor` output ("Plugin signatures disabled") plus empty
    `trusted_keys` under verification warns too; the manifest's
    `pluginSecurity` block records the posture (goal 39). Test:
    `doctor_warns_when_plugin_signing_is_off_or_keyless`.
39. [x] **Plugin provenance in manifest.** Manifest v2 records
    `PluginProvenance` (name, version, blake3 source hash, signer identity
    + public key) per loaded plugin plus a `pluginSecurity` posture block —
    all inside the signed payload (v1 payloads unchanged for back-compat).
    Tests: `manifest_v2_binds_plugin_provenance_into_signature`,
    `plugin_provenance_records_signer_and_source_hash`.
40. [x] **Typosquat guard.** `typosquat_warning` computes Levenshtein
    distance ≤2 against `OFFICIAL_PLUGIN_NAMES` and `plugin install` warns
    loudly before invoking the package manager. Tests:
    `typosquat_guard_flags_lookalike_names`, `edit_distance_*`.

## E. WASM plugin capabilities

These controls live in the `wasm-plugin-host` crate and its tests. No other
crate depends on it, so the `pledge` CLI cannot load WASM plugins today;
the items below hold for that crate, not for a shipped load path.

41. [x] **Manifest-driven WASI linking.** The plugin's signed sidecar
    declares capabilities; the linker binds WASI filesystem only for a
    declared `fs:*` capability, and an undeclared WASI import fails
    instantiation. Tests: `sidecar_capability_maps_to_filesystem_linkage`,
    `undeclared_filesystem_import_fails_instantiation`,
    `unimplementable_capability_refuses_load`.
42. [x] **Per-plugin resource limits.** Fuel/memory/table caps come from
    the sidecar and can only tighten the host ceiling. Tests:
    `sidecar_fuel_limit_traps_exhausted_hook`,
    `sidecar_limits_cannot_exceed_host_ceiling`, `sidecar_limits_can_only_tighten`.
43. [x] **Opt-in preopened dirs.** A declared `fs:read`/`fs:write` gets
    preopens confined to canonicalized project subdirs; preopens without
    the capability are refused. Tests:
    `declared_fs_capability_links_filesystem_with_confined_preopens`,
    `preopens_are_confined_to_root`, `preopens_without_fs_capability_refused`.
44. [x] **Instance-pool hygiene.** A pooled instance is pinned to the
    first plugin identity that created it, so one plugin's heap is never
    handed to another. Test: `instance_pool_pins_to_first_plugin_identity`.
45. [x] **WASM signature parity test.** `.wasm` plugins go through the
    same `.sig.json`/trusted-key path as JS plugins. Tests:
    `signed_wasm_plugin_loads_through_sig_sidecar`,
    `tampered_wasm_plugin_bytes_fail_hash_check`,
    `missing_sig_sidecar_refused_under_signing_policy`,
    `revoked_signing_key_refused_for_wasm_plugin`.
46. [x] **WIT world minimization.** The world imports three host
    functions only. Test: `wit_world_declares_only_three_host_imports`.
47. [x] **Host-side result validation.** Ids/paths returned from WASM
    hooks pass the same guard as JS plugin returns. Tests:
    `emit_file_refuses_traversal_names`, `output_id_validation_matches_js_path_guard`.
48. [x] **Trap sanitization.** Errors are first-line only, length
    bounded and path free. Tests:
    `trap_error_does_not_leak_host_paths_or_backtrace`,
    `wasm_error_is_first_line_only_and_path_free`, `wasm_error_is_length_bounded`.
49. [x] **Unsafe WASM features audit.** Shared memory/threads, relaxed
    SIMD and memory64 are off in `wasmtime::Config`. Tests:
    `engine_rejects_shared_memory_modules`, `engine_rejects_relaxed_simd`,
    `engine_rejects_memory64`.
50. [x] **Malicious-guest e2e.** A real component (wasip1 adapter) that
    imports `wasi:filesystem` without declaring it fails at instantiation;
    `wasi:sockets` is never linked (no capability maps to it, and a `net`
    grant refuses the load). Tests:
    `undeclared_filesystem_import_fails_instantiation`,
    `denied_fs_capability_refuses_despite_preopens`,
    `unimplementable_capability_refuses_load`.

## F. Cache & artifact integrity

51. [x] **Remote cache TLS pinning.** `trusted_certs`/`spki_pins` config for
    self-hosted endpoints; without it TLS alone doesn't stop a rogue CA.
    Done: `trustedCerts`/`spkiPins`. Tests: `remote_cache_tls_pinning_accepts_the_pinned_key_only`.
52. [x] **Remote response caps.** Max entry size + streaming signature
    verification — today a hostile endpoint can force unbounded buffering.
    Done: `maxEntryBytes`, capped reads. Test: `hostile_endpoint_cannot_force_unbounded_buffering`.
53. [x] **Signed entry expiry.** Embed `created_at`/`expires_at` inside the
    signed envelope and enforce a TTL — prevents replay of stale-but-valid
    signed entries after a key rotation.
    Done: envelope format 2 with `created_at`/`expires_at` and reader TTL. Test: `signed_entries_carry_key_signer_and_expiry`.
54. [x] **Signer identity in entries.** Bind signer key ID into the signed
    payload so multi-tenant caches can attribute/scope entries per signer.
    Done: signer key ID bound into the envelope. Test: `untrusted_signer_and_tampered_envelope_are_refused`.
55. [x] **`cache rotate-key` command.** Generate a fresh local integrity key
    and re-MAC or invalidate existing packs.
    Done: `pledge cache rotate-key`. Test: `cache_rotate_key_writes_a_new_key_and_invalidates_packs`.
56. [x] **Cache dir permission audit.** Recommend/enforce `0700` on
    `node_modules/.pledge-cache` and `~/.pledge` on unix.
    Done: 0700 enforced on unix, doctor audit. Test: `cache_dirs_are_owner_only_on_unix`.
57. [x] **Graph cache freshness binding.** `module_graph.bin` is MAC'd —
    also bind it to a config/toolchain hash so graphs from a different
    pledgepack version are never loaded.
    Done: version + config binding. Test: `graph_cache_is_bound_to_toolchain_and_config`.
58. [x] **OSV result cache integrity.** `osv-cache.json` sits under
    `node_modules` — writable by any dep's scripts; a forged "clean" cache
    file silences real advisories. MAC it with the local integrity key.
    Done: MAC with the local key. Test: `osv_result_cache_is_macd_and_forgeries_are_ignored`.
59. [x] **Atomic remote publish.** Write to `tmp/<hash>` then rename —
    readers never observe a half-written signed entry.
    Done: tmp object + move (S3/GCS), `Content-Digest` (HTTP). Test: `object_publish_goes_through_a_tmp_object`.
60. [x] **Cache format floor.** Config-declared minimum format version;
    refuse (don't silently ignore-and-rebuild) ancient formats so downgrade
    tricks can't resurrect pre-MAC packs.
    Done: `cache.minFormatVersion`, floor 2. Test: `cache_format_floor_refuses_pre_mac_packs`.

## G. Codegen, parsing & input validation

61. [x] **Escaping property tests.** Proptest/fuzz: for arbitrary adversarial
    filenames/config values, emitted JS/HTML must never contain an unquoted
    `</script>`, `"` breakout, or `\n` injection.
    Done 2026-12-11: tests `js_str_round_trips_every_hostile_name`, `js_str_never_breaks_out_of_a_literal`.
62. [x] **Fuzz the new parsers.** Targets for: HTML tag scanner
    (`security.rs`), fs_guard path lexer, `.env` parser, import-map builder,
    CSP analyzer, config-file fold. (Fuzz exists for 5 older parsers.)
    Done: targets `html_doc`, `build_policy`, `env_file`, `fs_guard_path`, `import_map`, `csp_analyzer`, `config_parse` (fuzz-smoke CI) with mirrored property tests, e.g. `env_parser_never_panics`, `fs_guard_only_allows_files_inside_the_root`.
63. [x] **Router pattern ReDoS audit.** Cap complexity of generated route
    regexes; reject pathological `[...param]` patterns.
    Done: segment matcher, route name validation. Test: `hostile_route_param_names_are_refused`.
64. [x] **Service-worker pattern validation.** User-supplied precache/runtime
    patterns must compile as linear-time-safe regexes or glob, not arbitrary
    backtracking regex.
    Done: glob or linear-time regex subset. Test: `service_worker_patterns_must_be_linear_time_safe`.
65. [x] **`define` value restriction.** Reject non-JSON-serializable define
    values at config load (documented JSON-only contract).
    Done: test `config_rejects_prototype_keys_and_non_json_defines`.
66. [x] **Prototype-key guard.** Config/plugin option merging must drop
    `__proto__`/`constructor`/`prototype` keys — audit every deep-merge in
    config + plugin option handling.
    Done (config input): test `config_rejects_prototype_keys_and_non_json_defines`.
67. [x] **Scaffold + sitemap input validation.** The `create` command rejects
    project names that are absolute paths, drive letters, or contain `..`
    (`cli/main.rs:1932` uses the raw name as a `Path`); `sitemap.xml`/`robots`
    XML-escape emitted URLs (`advanced.rs:481` interpolates raw).
    Done: tests `create_rejects_path_like_project_names`, `sitemap_escapes_hostile_page_names`.
    Update (Unreleased): the `create` command was removed, and its name check
    with it; scaffolding is `create-pledge-app`'s job.
68. [x] **i18n locale file containment.** Locale loading constrained to the
    locales dir; file format validated before codegen.
    Done: locale tags, contained `./` pattern. Test: `i18n_locale_files_are_contained_in_the_project`.
69. [x] **`base` path escaping.** `config.base` is interpolated into emitted
    HTML/URLs — validate it's a clean path segment (no `"`, `<`, whitespace).
    Done: `validate_base`. Test: `config_rejects_unsafe_sw_patterns_and_hostile_base`.
70. [x] **Production error sanitization.** No absolute paths, stack traces,
    or env names in production HTML/error output (overlay is dev-only —
    verify nothing else leaks).
    Done: private env reads folded to `undefined` in client builds. Test: `production_client_output_has_no_private_env_names_or_stack_traces`.

## H. PledgeJS framework & adapters

71. [x] **Hydration serialization parity** — handed to pledgejs per CONTRACT §8. PledgePack emits no
    SSR/hydration data path: the React/Solid/Next/TanStack adapters were
    removed (ROADMAP goals 21–23) and the PledgeStack adapter only writes
    the route manifest through serde.
72. [x] **PledgeStack API routes: request limits** — handed to pledgejs per CONTRACT §8
    (ROADMAP goal 75); pledgepack generates no server code.
73. [x] **CSRF protection helper** — handed to pledgejs per CONTRACT §8 (ROADMAP goal 75).
74. [x] **Session/auth helper hardening** — handed to pledgejs per CONTRACT §8 (ROADMAP goal 76).
75. [x] **`.psx` route codegen validation** — removed with `.psx` (CONTRACT
    §8, ROADMAP goal 77): the adapter no longer discovers or copies `.psx`
    files. Tests: `psx_files_are_not_routes`, `psx_is_not_a_module_kind`.
76. [x] **SSR single-serialize rule** — handed to pledgejs per CONTRACT §8; pledgepack has no SSR path.
77. [x] **Adapter codegen sweep.** The remaining generated client code is
    the core router module and the `__pp` runtime; both embed names only
    through `js_str`. The adversarial corpus runs through them. Tests:
    `js_str_round_trips_every_hostile_name`,
    `router_codegen_parses_with_hostile_route_files`.
78. [x] **pledgestack server-action endpoint** — handed to pledgejs per CONTRACT §8 (ROADMAP goal 76).
79. [x] **Client-router DOM audit.** Generated router code contains no HTML
    sink and route params come from hostile directory names in the test.
    Test: `router_codegen_parses_with_hostile_route_files`.
80. [x] **Framework middleware trust docs + enforcement.** Which hooks can
    serve arbitrary files — ensure they route through fs_guard-style
    validation.
    Done: docs/SECURITY.md §3.1. Test: `middleware_trust_doc_matches_the_chain`.

## I. Supply chain & release

81. [x] **SLSA provenance.** `actions/attest-build-provenance` attestation on
    release binaries + npm tarball.
    Done: `scripts/slsa-provenance.sh` + release step (cosign SLSA v1 attestation); the v0.5.0 release carries an `.intoto.bundle` per archive, and the npm tarball an SLSA v1 provenance attestation.
82. [x] **npm publish `--provenance`** + published sigstore bundle linking
    the tarball to the release workflow.
    Done: release.yml publishes with `--provenance`; `pledgepack@0.5.0` on npm has the attestation.
    Test: `release_publishes_with_provenance_and_signs_the_sbom`.
83. [~] **crates.io trusted publishing.** OIDC-based publish (no long-lived
    API tokens).
    Partial: `scripts/crates-io-trusted-token.sh` (no workflow calls it
    yet). Remaining: trusted-publisher setup on crates.io, a release step
    and a publish.
84. [x] **SBOM attached + signed.** `anchore/sbom-action` exists in
    release.yml — verify the SBOM is actually uploaded and cosign-signed.
    Done: the v0.5.0 release has `sbom.cdx.json` with its checksum, cosign signature, certificate, Sigstore bundle and SLSA attestation.
    Test: `release_publishes_with_provenance_and_signs_the_sbom`.
85. [x] **Zig dep pinning audit.** `build.zig.zon` hashes pinned; CI check
    that refuses unpinned Zig deps.
    Done: test `zig_dependencies_are_hash_pinned`.
86. [~] **Minimum release-age policy.** New npm/cargo dependencies must be
    ≥7 days old at introduction — enforce via CI tooling.
    Partial: `scripts/check-dependency-age.sh` in CI on PRs. Remaining: first PR run.
87. [x] **Deterministic plugin installs.** `plugin install` uses
    `--save-exact` and prints a lockfile-diff summary.
    Done: test `plugin_install_pins_exact_versions_and_summarizes_lockfile`.
88. [x] **Verified self-update.** `pledgepack update` propagates
    `PLEDGE_REQUIRE_SIGNATURE=1` semantics — the npm postinstall's cosign
    check becomes mandatory for the update path.
    Done: test `self_update_requires_signatures`.
89. [x] **Binary hardening flags.** Release profile: `control-flow-guard`,
    stack protector, `strip` symbols, `panic=abort` evaluation — per-OS
    documented set.
    Partial: CFG via release.yml, `strip = true` in the release profile
    (`panic` stays `unwind`), `scripts/check-hardening.sh` in CI/release.
    Done: the v0.5.0 release run passed it on every natively built target;
    it now runs on the cross-built Linux ARM64 binary as well.
90. [~] **OpenSSF Scorecard.** Scorecard workflow + badge; disclosure SLA in
    SECURITY.md.
    Partial: `.github/workflows/scorecard.yml` (weekly, uploads the JSON
    result as an artifact), disclosure SLA in docs/SECURITY.md. The
    repository is public; the workflow now uses `ossf/scorecard-action`
    (the gcr.io image refused the pull) and publishes the result.
    Remaining: a green run + badge.

## J. Tooling, tests & docs

91. [x] **`doctor` security section.** Reports: `.env` committed? world-
    readable? unsigned plugins? `http://` remote cache? weak capability
    grants? — the one command a security user runs first.
    Done: tests `doctor_security_section_reports_http_cache_and_broad_grants`, `doctor_warns_when_plugin_signing_is_off_or_keyless`.
92. [x] **Security scaffold command — dropped.** Decided 2026-12-11
    (CONTRACT §8, ROADMAP goal 92): PledgeStack's `pledge doctor` covers
    the first-run security setup, so pledgepack ships no `security init`
    subcommand. Proof: `docs_only_reference_real_commands` (no doc names a
    command that does not exist).
93. [x] **Browser e2e for controls.** Headless tests proving CSP blocks,
    SRI blocks, and the token gate denies — controls verified end-to-end,
    not just by unit test.
    Done: in Chromium (Playwright with the installed Chrome or Edge, no
    browser download), an injected inline script is blocked by the built
    CSP and reported, a changed bundle is refused by SRI and Trusted Types
    refuse a raw `innerHTML` (`built_csp_sri_and_trusted_types_hold_in_the_browser`);
    `pledge dev` with an access token answers 401 without it or with a wrong
    one (the page's code never runs), serves the page with `?token=`, keeps
    working through the HttpOnly cookie it sets, and still refuses another
    browser profile (`dev_token_gate_denies_the_browser_without_the_token`).
    Ran locally 2026-12-13 (Windows, Chrome). Skips where no browser exists.
94. [x] **Adversarial fixture corpus.** Committed directory of hostile
    filenames/configs (`[a";evil()//]/`, `x</script>.ts`) exercised by every
    escaping test — regressions can't slip.
    Done: `tests/fixtures/adversarial/names.txt`; tests `js_str_round_trips_every_hostile_name`, `router_codegen_parses_with_hostile_route_files`.
95. [x] **Windows path-trick integration tests.** Verbatim `\\?\` paths and
    ADS exercised on `windows-latest` runners (unit coverage exists; needs
    filesystem-level e2e).
    Done: test `windows_path_tricks_are_refused_on_a_real_filesystem` (windows-latest).
96. [x] **Repoint stale goal references.** Code comments citing
    `PRODUCTION-READINESS-100.md goal N` now reference a deleted file — map
    them to SECURITY-100 numbers or this file's predecessor section.
    Done: references now say `PR-100`. Test: `no_references_to_deleted_production_readiness_register`.
97. [x] **Named regression test per fix.** Every sprint item gets a named
    adversarial test cataloged in this file — the test *is* the proof the
    vuln class is closed.
    Done: test `every_done_goal_names_an_existing_test`.
98. [x] **Extend `strict` coverage.** `validate_strict_remote_policy`
    runs at build start: `allowUnsigned`, `allowInsecureHttp`, and
    `http://` remote endpoints are hard errors under strict, and so is a
    high-risk `pluginSecurity.allowCapabilities` entry (`fs:write`,
    `network`, `process:spawn`) that is not also listed in
    `pluginSecurity.acknowledgeCapabilities`. Tests:
    `strict_preset_refuses_insecure_remote_cache`,
    `strict_requires_acknowledging_high_risk_plugin_capabilities`.
99. [x] **Ops hardening guide.** Deployment matrix: recommended headers per
    host type, reverse-proxy notes, what `_headers` covers vs. what needs
    server config — security users deploy on heterogeneous infra.
    Done: docs/SECURITY.md §7. Test: `ops_guide_lists_every_generated_header`.
100. [~] **External review.** Independent audit pass + published threat
    model before the "secure bundler" claim goes in marketing — internal
    review has limits; security users will ask "who audited it?"
    Partial: threat model in docs/SECURITY.md §8. Remaining: independent audit.

---

## Status tracking

Each goal should land with: implementation + a named adversarial/regression
test + doc update. When a goal completes, flip `[ ]` → `[x]` and reference the
PR. The generated counts live in [STATUS.md](STATUS.md); the readiness review
is [READINESS-1.0.md](READINESS-1.0.md).
