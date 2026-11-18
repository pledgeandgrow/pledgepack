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
`security: "strict"` preset, OSV.dev vulnerability scanning, WASI selective
linking, default-deny capability audit, SHA-pinned CI actions, `SECURITY.md`.

Legend: `[ ]` open · `[~]` partial · `[x]` done.

---

## A. Output integrity & browser-side defenses

1. [~] **CSP nonce mode.** Covered framework-side: the PledgeStack handler
   generates a per-request nonce (`generateCspNonce`) and stamps it on every
   emitted `<script>` via `applyScriptSecurity`. Pledgepack's static output
   keeps hash-based CSP (nonces are meaningless without a per-request
   server). Remaining: `script-src 'strict-dynamic'` evaluation.
2. [x] **CSP violation reporting.** `security.reportUri` emits a
   `report-uri` directive in the generated CSP; the dev server exposes
   `POST /__pledge_csp_report` (body-capped, logs to dev console). The
   framework's runtime collector is `/__pledge__/csp-report`. Remaining:
   surfacing reports in the HMR overlay.
3. [x] **Full security header set.** `_headers` file and `preview`/`serve`
   emit: `Referrer-Policy`, `Permissions-Policy`, `frame-ancestors` (done in
   CSP), `Cross-Origin-Opener-Policy`/`Cross-Origin-Embedder-Policy` opt-in
   for `SharedArrayBuffer` builds (`security.coep = true`).
4. [x] **Trusted Types policy generation.** `security.trustedTypes = true`
   adds `require-trusted-types-for 'script'` to the generated CSP (`_headers`
   + `<meta>`).
5. [x] **SRI on `<link rel="modulepreload">`/preload.** `security.rs`
   injects integrity on stylesheet, modulepreload, and preload links.
6. [x] **`wasm-src`/`worker-src` CSP directives** — `worker-src 'self'` is
   always emitted; when the build emits `.wasm`, `wasm-src 'self'` +
   `'wasm-unsafe-eval'` in script-src are added automatically.
7. [x] **HTML injection sanitizer.** Every interpolation sink in `html.rs`
   (meta `name`/`content`, `<title>`, entry `src`, css/preload/prefetch
   `href`s) now goes through `escape_html_attr`/`escape_html_text`. The
   app's own `index.html` template is documented as trusted code — it's
   never user-supplied at runtime.
8. [x] **Inline handler detection.** `detect_inline_handlers` scans emitted
   HTML for `on*=` attributes; strict preset fails the build, other presets
   warn loudly (they require `'unsafe-inline'` and defeat the CSP story).
9. [x] **Federation remote integrity.** `parse_federation_config` accepts
   `{url, integrity}` per remote; integrity-pinned remotes generate
   fetch→SHA-384-verify→blob-`import()` code. `validate_remote_url` fails
   the build on non-HTTPS remote URLs (same-origin paths allowed).
10. [x] **Signed output manifest.** Every build emits
    `dist/.pledge-manifest.json` — sha256 of every emitted file + config
    hash — Ed25519-signed when `PLEDGE_DIST_SIGN_KEY` is set. `pledgepack
    verify-dist <dir>` recomputes and verifies against
    `PLEDGE_DIST_TRUSTED_KEYS` (embedded key = integrity-only).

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
    through `redact_known_secrets`. Span attributes are scrubbed by goal
    20's `scrub_telemetry_value`. Test: `redact_using_masks_all_secret_occurrences`.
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
20. [x] **Telemetry path scrubbing.** `OtlpExporter::add_span` runs every
    span name and attribute key/value through `scrub_telemetry_value`:
    POSIX/Windows-drive/UNC/`~` absolute paths collapse to
    `<path>/<basename>`, and all values truncate at 256 chars so file
    contents can't ride out. Test: `otlp_spans_scrub_absolute_paths`.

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
    `Secure` can't exist without TLS.

## D. JS plugin runtime isolation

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
38. [x] **Unsigned-plugin loud mode.** `require_signed = false` now warns
    in `doctor` output ("Plugin signatures disabled") plus empty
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

41. [ ] **Manifest-driven WASI linking.** Today `cli/environment` + `cli/exit`
    are linked unconditionally; the plugin's signed manifest should declare
    which WASI interfaces it needs and the linker should bind only those.
42. [ ] **Per-plugin resource limits.** Fuel/memory/table caps configurable
    via manifest (currently global defaults only).
43. [ ] **Opt-in preopened dirs.** A plugin declaring `fs:read` gets a
    cap-style preopen confined to canonicalized project subdirs — the
    mechanism exists in WASI; the wiring + validation does not.
44. [ ] **Instance-pool hygiene.** Cap pool size; decide reuse vs.
    fresh-instance-per-plugin so one plugin's heap can't leak to another's.
45. [ ] **WASM signature parity test.** Prove `.wasm` plugins go through the
    same `.sig.json`/trusted-key path as JS plugins (code exists — add the
    e2e proof).
46. [ ] **WIT world minimization.** Trim `pledge.wit` host imports to the
    smallest required set; unused host functions can't be called by
    malicious guests.
47. [ ] **Host-side result validation.** Paths/ids returned from WASM hooks
    pass the same `fs_guard` checks as JS plugin returns.
48. [ ] **Trap sanitization.** WASM traps/aborts must not leak host paths or
    memory contents into errors the plugin or user sees.
49. [ ] **Unsafe WASM features audit.** Threads/shared-memory/simd-relaxed
    off in `wasmtime::Config` (SIMD already off — verify the rest).
50. [ ] **Malicious-guest e2e.** A test component importing `wasi:filesystem`
    or `wasi:sockets` must fail at instantiation — proves the linker refuses
    undeclared capabilities.

## F. Cache & artifact integrity

51. [ ] **Remote cache TLS pinning.** `trusted_certs`/`spki_pins` config for
    self-hosted endpoints; without it TLS alone doesn't stop a rogue CA.
52. [ ] **Remote response caps.** Max entry size + streaming signature
    verification — today a hostile endpoint can force unbounded buffering.
53. [ ] **Signed entry expiry.** Embed `created_at`/`expires_at` inside the
    signed envelope and enforce a TTL — prevents replay of stale-but-valid
    signed entries after a key rotation.
54. [ ] **Signer identity in entries.** Bind signer key ID into the signed
    payload so multi-tenant caches can attribute/scope entries per signer.
55. [ ] **`cache rotate-key` command.** Generate a fresh local integrity key
    and re-MAC or invalidate existing packs.
56. [ ] **Cache dir permission audit.** Recommend/enforce `0700` on
    `node_modules/.pledge-cache` and `~/.pledge` on unix.
57. [ ] **Graph cache freshness binding.** `module_graph.bin` is MAC'd —
    also bind it to a config/toolchain hash so graphs from a different
    pledgepack version are never loaded.
58. [ ] **OSV result cache integrity.** `osv-cache.json` sits under
    `node_modules` — writable by any dep's scripts; a forged "clean" cache
    file silences real advisories. MAC it with the local integrity key.
59. [ ] **Atomic remote publish.** Write to `tmp/<hash>` then rename —
    readers never observe a half-written signed entry.
60. [ ] **Cache format floor.** Config-declared minimum format version;
    refuse (don't silently ignore-and-rebuild) ancient formats so downgrade
    tricks can't resurrect pre-MAC packs.

## G. Codegen, parsing & input validation

61. [ ] **Escaping property tests.** Proptest/fuzz: for arbitrary adversarial
    filenames/config values, emitted JS/HTML must never contain an unquoted
    `</script>`, `"` breakout, or `\n` injection.
62. [ ] **Fuzz the new parsers.** Targets for: HTML tag scanner
    (`security.rs`), fs_guard path lexer, `.env` parser, import-map builder,
    CSP analyzer, config-file fold. (Fuzz exists for 5 older parsers.)
63. [ ] **Router pattern ReDoS audit.** Cap complexity of generated route
    regexes; reject pathological `[...param]` patterns.
64. [ ] **Service-worker pattern validation.** User-supplied precache/runtime
    patterns must compile as linear-time-safe regexes or glob, not arbitrary
    backtracking regex.
65. [ ] **`define` value restriction.** Reject non-JSON-serializable define
    values at config load (documented JSON-only contract).
66. [ ] **Prototype-key guard.** Config/plugin option merging must drop
    `__proto__`/`constructor`/`prototype` keys — audit every deep-merge in
    config + plugin option handling.
67. [ ] **Scaffold + sitemap input validation.** `pledgepack create` rejects
    project names that are absolute paths, drive letters, or contain `..`
    (`cli/main.rs:1932` uses the raw name as a `Path`); `sitemap.xml`/`robots`
    XML-escape emitted URLs (`advanced.rs:481` interpolates raw).
68. [ ] **i18n locale file containment.** Locale loading constrained to the
    locales dir; file format validated before codegen.
69. [ ] **`base` path escaping.** `config.base` is interpolated into emitted
    HTML/URLs — validate it's a clean path segment (no `"`, `<`, whitespace).
70. [ ] **Production error sanitization.** No absolute paths, stack traces,
    or env names in production HTML/error output (overlay is dev-only —
    verify nothing else leaks).

## H. PledgeJS framework & adapters

71. [ ] **Hydration serialization parity.** Every adapter's SSR/hydration
    data path uses one shared `\u003c`-escaping JSON serializer — audit
    adapter-react/next/solid/tanstack/pledgestack and add per-adapter tests.
72. [ ] **PledgeStack API routes: request limits.** Body size cap, content
    type enforcement, and sanitized 500s (no internals/paths) in generated
    server code.
73. [ ] **CSRF protection helper.** Framework-level same-origin enforcement
    or token pattern for mutating endpoints (server actions, `.psx`
    handlers).
74. [ ] **Session/auth helper hardening.** If pledgestack ships session
    helpers: constant-time session-id compare, `__Host-` cookies, rotation on
    privilege change.
75. [ ] **`.psx` route codegen validation.** Method allowlist + param type
    validation at codegen; unknown methods/params are compile errors.
76. [ ] **SSR single-serialize rule.** One audited function serializes user
    data into `<script>` blocks — grep-rule in CI that adapters don't open a
    second path.
77. [ ] **Adapter codegen sweep.** Apply the `js_str` escaping audit to all
    adapter-generated code (HMR shims, refresh runtimes, boundary wrappers)
    — same standard as core.
78. [ ] **pledgestack server-action endpoint.** Origin + content-type checks
    and replay protection for the RPC channel.
79. [ ] **Client-router DOM audit.** Dynamic route params interpolated into
    generated client code must be text-node/`textContent`-safe, never
    `innerHTML`.
80. [ ] **Framework middleware trust docs + enforcement.** Which hooks can
    serve arbitrary files — ensure they route through fs_guard-style
    validation.

## I. Supply chain & release

81. [ ] **SLSA provenance.** `actions/attest-build-provenance` attestation on
    release binaries + npm tarball.
82. [ ] **npm publish `--provenance`** + published sigstore bundle linking
    the tarball to the release workflow.
83. [ ] **crates.io trusted publishing.** OIDC-based publish (no long-lived
    API tokens).
84. [ ] **SBOM attached + signed.** `anchore/sbom-action` exists in
    release.yml — verify the SBOM is actually uploaded and cosign-signed.
85. [ ] **Zig dep pinning audit.** `build.zig.zon` hashes pinned; CI check
    that refuses unpinned Zig deps.
86. [ ] **Minimum release-age policy.** New npm/cargo dependencies must be
    ≥7 days old at introduction — enforce via CI tooling.
87. [ ] **Deterministic plugin installs.** `plugin install` uses
    `--save-exact` and prints a lockfile-diff summary.
88. [ ] **Verified self-update.** `pledgepack update` propagates
    `PLEDGE_REQUIRE_SIGNATURE=1` semantics — the npm postinstall's cosign
    check becomes mandatory for the update path.
89. [ ] **Binary hardening flags.** Release profile: `control-flow-guard`,
    stack protector, `strip` symbols, `panic=abort` evaluation — per-OS
    documented set.
90. [ ] **OpenSSF Scorecard.** Scorecard workflow + badge; disclosure SLA in
    SECURITY.md.

## J. Tooling, tests & docs

91. [ ] **`doctor` security section.** Reports: `.env` committed? world-
    readable? unsigned plugins? `http://` remote cache? weak capability
    grants? — the one command a security user runs first.
92. [ ] **`pledgepack security init`.** Scaffolds `security: "strict"`
    config + `.env.example` + git hooks + SECURITY.md snippet in one step.
93. [ ] **Browser e2e for controls.** Headless tests proving CSP blocks,
    SRI blocks, and the token gate denies — controls verified end-to-end,
    not just by unit test.
94. [ ] **Adversarial fixture corpus.** Committed directory of hostile
    filenames/configs (`[a";evil()//]/`, `x</script>.ts`) exercised by every
    escaping test — regressions can't slip.
95. [ ] **Windows path-trick integration tests.** Verbatim `\\?\` paths and
    ADS exercised on `windows-latest` runners (unit coverage exists; needs
    filesystem-level e2e).
96. [ ] **Repoint stale goal references.** Code comments citing
    `PRODUCTION-READINESS-100.md goal N` now reference a deleted file — map
    them to SECURITY-100 numbers or this file's predecessor section.
97. [ ] **Named regression test per fix.** Every sprint item gets a named
    adversarial test cataloged in this file — the test *is* the proof the
    vuln class is closed.
98. [~] **Extend `strict` coverage.** `validate_strict_remote_policy`
    runs at build start: `allowUnsigned`, `allowInsecureHttp`, and
    `http://` remote endpoints are hard errors under strict. Remaining:
    capability-allowlist freeze decision (ignore vs. explicit ack).
99. [ ] **Ops hardening guide.** Deployment matrix: recommended headers per
    host type, reverse-proxy notes, what `_headers` covers vs. what needs
    server config — security users deploy on heterogeneous infra.
100. [ ] **External review.** Independent audit pass + published threat
    model before the "secure bundler" claim goes in marketing — internal
    review has limits; security users will ask "who audited it?"

---

## Status tracking

Each goal should land with: implementation + a named adversarial/regression
test + doc update. When a goal completes, flip `[ ]` → `[x]` and reference the
PR. The scorecard generator (`scripts/generate-scorecard.sh`) can be extended
to count this file's checkboxes if we want the CI scorecard to track it.
