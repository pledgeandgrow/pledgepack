# Security Model — PledgePack

PledgePack's supply-chain and build-time security surface: binary
distribution, remote cache authentication, plugin sandboxing, and the
static server. For the framework-level model (sessions, headers, CSP),
see `pledgejs/docs/security.md`.

## 1. Binary distribution & install-time verification

`npm install pledgepack` downloads a platform binary from GitHub Releases
via `bin/postinstall.js`:

- **SHA-256 sidecar — fail-closed.** Each archive has a `.sha256` published
  alongside it; the installer refuses to install when the checksum is
  missing or mismatched. `PLEDGE_SKIP_CHECKSUM=1` is an explicit opt-out.
  A temporary server error is tried again (up to four times in all); a
  mismatch never is.
- **Sigstore/cosign keyless signature** — releases are signed by the
  release workflow's OIDC identity. When `cosign` is installed, the
  installer verifies `.sig` + `.pem`, pinning the signer to the repo's
  `release.yml`. A verification failure is fatal.
- **Missing signatures — fail-closed since 0.5.0.** Every release from 0.5.0
  on publishes `.sig`, `.pem` and `.sigstore.json` next to each archive, so
  the installer refuses an archive whose signature files cannot be fetched.
  `PLEDGE_ALLOW_UNSIGNED=1` is an explicit opt-out for a mirror of an older,
  unsigned release.
- **`PLEDGE_REQUIRE_SIGNATURE=1`** — also makes "cosign not installed" a
  hard failure instead of a warning, and overrides `PLEDGE_ALLOW_UNSIGNED`.
  Use it in locked-down environments where unverified provenance is
  unacceptable. Without it, a machine without `cosign` installs with the
  checksum and the kept Sigstore bundle, and `pledge update` verifies that
  bundle.
- **Transparency-log bundle** — the installer keeps the archive's
  `.sigstore.json` (Rekor entry and inclusion proof) next to it, and
  `pledge update` checks that inclusion for the binary it replaces.
- **HTTPS only** — downloads and the curl fallback never use plain HTTP.
- **SBOM** — each release attaches `sbom.cdx.json` (CycloneDX), checksummed
  and signed like the archives.
- **npm provenance** — packages are published with `npm publish
  --provenance` (OIDC-attested build identity).
- **`PLEDGE_DOWNLOAD_BASE`** — mirror override for offline installs;
  verification rules are unchanged.
- **`PLEDGE_SKIP_DOWNLOAD=1`** — skip fetching entirely when the binary is
  provided another way.

Verify a downloaded archive manually:

```bash
sha256sum -c pledge-<target>.tar.gz.sha256
cosign verify-blob \
  --signature pledge-<target>.tar.gz.sig \
  --certificate pledge-<target>.tar.gz.pem \
  --certificate-identity-regexp '^https://github\.com/pledgeandgrow/pledgepack/\.github/workflows/release\.yml@refs/(tags/v[0-9][^/]*|heads/main)$' \
  --certificate-oidc-issuer https://token.actions.githubusercontent.com \
  pledge-<target>.tar.gz
```

## 2. Remote build cache — signed entries

The remote cache (HTTP/S3/GCS) shares transform results across machines.
It needs the `remote-cache` Cargo feature: the default `pledge` binary
warns that an enabled `cache.remote` is not built in and builds without it.
**A fetched cache entry is executable output — an attacker who can write
to the endpoint could inject code into every build.** Entries are
therefore Ed25519-signed envelopes, not bare payloads.

Configuration (`pledge.config.ts` / `pledge.json`,
`cache.remote.*`):

| Key | Meaning |
| --- | --- |
| `enabled`, `backend`, `endpoint`, `bucket`, `region`, `namespace` | Standard remote settings |
| `trustedKeys` | Extra Ed25519 public keys (hex) allowed to sign entries — for consuming entries signed by other machines |
| `allowInsecureHttp` | Explicit opt-out for non-HTTPS HTTP endpoints. **Never in production.** |
| `allowUnsigned` | Explicit opt-out accepting unauthenticated entries. **Never in production** — a compromised endpoint becomes a code-injection primitive. |
| `trustedCerts` | PEM files of the only CAs trusted for an HTTPS endpoint (replaces the public roots; http backend) |
| `spkiPins` | `sha256/<base64>` SubjectPublicKeyInfo pins; some certificate in the chain must match one (http backend) |
| `maxEntryBytes` | Largest entry read from the endpoint (default 64 MiB); bodies are read through the cap |
| `entryTtlSecs` | Lifetime of entries this machine signs and the oldest it accepts (default 7 days) |

Environment variables (preferred over committing secrets to config):

| Variable | Meaning |
| --- | --- |
| `PLEDGE_CACHE_AUTH_TOKEN` | Bearer token sent on HTTP(S) cache requests |
| `PLEDGE_CACHE_SIGN_KEY` | Seed for the deterministic Ed25519 keypair; every machine sharing the cache uses the same value to sign **and** verify |

Behavior:

- No signing seed **and** no `trustedKeys` → remote cache disables itself
  (with a warning) unless `allowUnsigned` is set — unauthenticated cache
  entries are never consumed silently.
- Signature verification failure → the entry is **discarded** (logged as
  possible cache poisoning), never trusted by its inner hash.
- S3/GCS backends go through the `aws`/`gsutil` CLIs; object URLs are
  validated against shell metacharacters before subprocess invocation.
- Uploads without a signing seed are refused unless `allowUnsigned`.
- Each signed entry (envelope format 2) binds the cache key, the signer's
  key ID, `created_at` and `expires_at`: a replay under another key, a
  mismatched signer ID, an expired or future-dated entry is discarded.
- S3/GCS uploads go to `<namespace>/tmp/<key>.<nonce>` and are moved onto
  the final key; HTTP uploads carry an RFC 9530 `Content-Digest`.
- Local integrity: packs, `module_graph.bin` (legacy engine only; also bound to the pledgepack
  version and config) and `osv-cache.json` are MAC'd with a per-cache key
  in `~/.pledge/keys/` (`0700`/`0600` on unix). `pledge cache rotate-key`
  writes a new key and removes everything signed with the old one. A cache
  holding packs below `cache.minFormatVersion` (floor 2: pre-MAC packs)
  fails the build until `pledge cache clear`.

## 3. Plugin sandboxing

Plugins are third-party code but run inside the build. JS plugins
(`js-plugin-host`) need the `js-plugins` Cargo feature; the default binary
refuses a config that lists plugins and names the feature. The
`wasm-plugin-host` crate is not a dependency of any other crate, so `pledge`
cannot load WASM plugins today; its limits below are tested in that crate
only.

- **Signatures and capabilities** — `pluginSecurity.requireSigned` is on by
  default: a plugin needs a `.sig.json` sidecar from a key in
  `pluginSecurity.trustedKeys`, and its declared capabilities must be in
  the default grant (`fs:read`, `cache`, `stdout:write`) or
  `pluginSecurity.allowCapabilities`. `process:spawn` is always denied.
  Setting `requireSigned` to `false` skips both checks and logs a warning.

- **Plugin lockfile** — `pledge plugin lock` writes `pledge-plugins.lock`
  with the sha256 of every configured plugin file and its `.sig.json`
  sidecar. Once the lockfile exists, `pledge build` refuses a plugin that
  changed or is not listed, naming it. Commit the lockfile and re-run
  `pledge plugin lock` only after reviewing a plugin change. `pledge dev`
  loads plugins from `<root>/plugins/` with the same signature check but
  does not read the lockfile.
- **Resource limits** — WASM plugins get a fuel budget per hook call, a
  memory cap (128 MiB) and a 64 MiB output cap per call; QuickJS plugins
  get a hook deadline, a heap cap and the same output cap. A plugin that
  hits a limit is stopped with an error naming the plugin and the limit.
- **`resolveId` root-confinement** — a plugin-returned id that
  canonicalizes outside the project root is refused. `resolveId` is not a
  read-arbitrary-files primitive (`~/.aws/credentials`, `../secret.txt`
  can't be smuggled into the bundle).
- Dev-server middleware/`origin_guard`/fs_guard bound what dev requests
  can reach.
- A plugin is still trusted code for *your source tree* — the sandbox
  protects against path escape and request-level abuse, not a malicious
  plugin exfiltrating files it's asked to transform. Vet plugins like
  dependencies (`cargo-deny`/`pnpm audit` cover advisories).

### 3.1 Middleware and hook trust (SECURITY-100 #80)

Every extension point that could answer a dev-server request, what it can
serve, and what bounds it. This table is checked against the code by
`middleware_trust_doc_matches_the_chain`.

<!-- middleware-trust -->
| Extension point | Executed | Can serve files? | Bound |
| --- | --- | --- | --- |
| `dev_server.middleware` `headers` | yes | no: adds response headers only | header names and values are validated at startup |
| `dev_server.middleware` `cors` | refused at startup | — | use `dev_server.cors` |
| `dev_server.middleware` `proxy` | refused at startup | — | use top-level `proxy` |
| `dev_server.middleware` `rewrite` | refused at startup | — | — |
| `dev_server.middleware` custom JS | refused at startup | — | — |
| top-level `proxy` | yes | only what the upstream returns | upstream must be http(s) on port 80, 443 or 1024 and above; other schemes and privileged ports are refused (the host is not checked) |
| plugin `configureServer` | registration logged, not executed | no | — |
| plugin `resolveId` / `load` (build) | yes | only files inside the project root | ids that canonicalize outside the root are refused |
| static and module serving | yes | project files | `fs_guard`: no path outside the root, no dotfiles except `.pledge/gen/`, `node_modules` only when resolved (v2 policy), `\\?\`, device and encoded-separator paths refused |
<!-- /middleware-trust -->

A future hook that can return file contents must go through `fs_guard`
before it is executed, and must be added to this table.

## 4. `pledge serve` / `pledge preview`

The static server emits the same security headers as the PledgeJS Node
server (`nosniff`, `X-Frame-Options: DENY`, `Permissions-Policy`, COOP,
CORP, `Origin-Agent-Cluster`, `X-Permitted-Cross-Domain-Policies`,
`Referrer-Policy`, `X-DNS-Prefetch-Control`, `X-XSS-Protection: 0`), 404s dot-paths except
`/.well-known/`, and never serves hidden files. CSP arrives via the
build's `<meta>` injection or `_headers` file; HSTS is TLS-terminator
territory (this server is plain HTTP).

## 5. Build-time protections

- **Secret scan** — on by default; emitted output (JS, CSS, HTML, JSON,
  `.map`, `.svg`, `sw.js`) is scanned for credential patterns. Recognized
  credentials and non-public `.env` values fail the build in every mode;
  high-entropy findings warn, and `security.preset: "strict"` fails the
  build on them too.
- **Advisory scan** — `pledge doctor` checks npm dependencies against OSV
  (`security.rs`); CI runs `cargo audit` + `cargo deny` (advisories,
  licenses, bans, sources) on every push/PR, and the release workflow
  re-gates at tag time so a late disclosure blocks the release.
- **`pledge dev`** — host allowlist/DNS-rebinding handling in the dev
  server (`origin_guard.rs`).
- **CSP/SRI generation** (`security.csp: "auto"` or `"strict-dynamic"`;
  `security.sri` is on by default) — hashes inline blocks, injects integrity on scripts, stylesheets, and
  `modulepreload`/`preload` hints, emits `wasm-src`/`'wasm-unsafe-eval'`
  when `.wasm` is produced. Under `strict`, inline `on*=` event handlers
  in emitted HTML fail the build. `security.coep: true` opts into
  cross-origin isolation (COEP `require-corp` + strict COOP) for
  SharedArrayBuffer; `security.trustedTypes: true` adds
  `require-trusted-types-for 'script'`; `security.reportUri` emits a
  `report-uri` directive — point it at an external collector, or at
  `POST /__pledge_csp_report` on `pledge dev` to see violations in the
  dev log (the PledgeJS runtime collects at `/__pledge__/csp-report`).

### 5.1 Native code and the Zig toolchain (ROADMAP-2 goal 178)

`native-sys` is Zig source built into a static library linked into
`pledge`. The toolchain is pinned: `toolchain/zig.sha256` holds the Zig
version and the sha256 of each official tarball (from ziglang.org's
`index.json`). Every CI and release job installs Zig with
`scripts/install-zig.sh`, which downloads over HTTPS only, refuses a tarball
whose hash differs from its pin, and checks `zig version`. The native build
has no package dependencies (`build.zig.zon` lists none). Build it locally
with the same toolchain: `scripts/install-zig.sh <dir>`, then
`zig build -Doptimize=ReleaseFast`; `cargo build` runs that step itself when
`zig-out` is missing or stale. `zig_toolchain_is_pinned_and_verified` keeps
the pins, `build.zig.zon` and the workflows in step.

## 6. Output integrity — signed build manifest

Every build writes `dist/.pledge-manifest.json`: sha256 of each emitted
file plus a hash of the resolved config. Set **`PLEDGE_DIST_SIGN_KEY`**
(seed for the deterministic Ed25519 keypair, same convention as
`PLEDGE_CACHE_SIGN_KEY`) and the manifest is signed — giving the artifact
itself provenance, not just the release it came from.

`pledge verify-dist <dir>` recomputes every hash and reports changed,
missing, or extra files. With **`PLEDGE_DIST_TRUSTED_KEYS`** (comma-
separated hex verifying keys) it checks the signature against your trust
roots; without them it falls back to the embedded signer key and reports
it as integrity-only (an attacker who can rewrite files can also re-sign,
so the embedded key proves consistency, not origin). Deploy pipelines
should pin the signing key's public half in `PLEDGE_DIST_TRUSTED_KEYS`
and treat a failed `verify-dist` as a deploy blocker.

**Key rotation and revocation** (manifest v3). The manifest records the
signing key's ID (first 16 bytes of sha256 of the public key, hex) inside
the signed payload, and `verify-dist` prints it. To rotate, list both the
old and new public keys in `PLEDGE_DIST_TRUSTED_KEYS`, switch
`PLEDGE_DIST_SIGN_KEY` to the new seed, and drop the old key once no
deployed build uses it. To revoke a key, put its hex public key or key ID
in **`PLEDGE_DIST_REVOKED_KEYS`** (comma-separated) or on a line of the
keyring revocation list (`~/.pledge/keys/revoked`): its manifests then fail
verification even while the key is still trusted. Test:
`dist_manifest_key_rotation_and_revocation`.

## 7. Deployment hardening guide

ROADMAP goal 99 / SECURITY-100 #99. What PledgePack writes versus what the
host must configure. The header list below is checked against the
generator by `ops_guide_lists_every_generated_header`.

**What the build emits**

- `_headers` (Netlify / Cloudflare Pages format, written when `security.csp` is `"auto"` or `"strict-dynamic"`):
  <!-- ops-headers -->`Content-Security-Policy`, `X-Content-Type-Options`, `X-Frame-Options`, `Referrer-Policy`, `Permissions-Policy`, `Cross-Origin-Opener-Policy`, `Cross-Origin-Resource-Policy`, `X-Permitted-Cross-Domain-Policies`, `X-DNS-Prefetch-Control`<!-- /ops-headers -->
  (plus `Cross-Origin-Embedder-Policy` when `coep` is on).
- A `<meta http-equiv="Content-Security-Policy">` copy of the policy without
  `frame-ancestors` (invalid in meta), for hosts that ignore `_headers`.
- `integrity` + `crossorigin` on every emitted script and stylesheet (SRI,
  sha384 by default), and with `--framework pledgestack` the CSP hashes in
  `__pledge_ps_manifest.json` (`csp.script_hashes`, `csp.style_hashes`).
- `.pledge-manifest.json`, signed when `PLEDGE_DIST_SIGN_KEY` is set; check
  it at deploy time with `pledge verify-dist <dir>`, and compare two builds
  with `pledge verify-dist <a> --against <b>`.

**Per host**

| Host | `_headers` honoured | What to add |
|---|---|---|
| Netlify, Cloudflare Pages | yes | nothing; keep `_headers` in the publish dir |
| Vercel | no | copy the headers into `vercel.json` `headers` |
| nginx / Caddy / Apache | no | `add_header` / `header` / `Header set` per line of `_headers`, plus HSTS |
| S3 + CloudFront | no | a CloudFront response-headers policy with the same values |
| PledgeJS server | n/a | PledgeJS sets the CSP (nonce or hash mode) from the manifest; serve `dist/` through it |

**Always configure at the server or proxy** (a static file cannot):
`Strict-Transport-Security` (HTTPS only), TLS settings, request size and
rate limits, `Cache-Control: immutable` for hashed assets and `no-cache`
for HTML, and denial of dotfiles (`.pledge/`, `.env*`). Behind a reverse
proxy, forward the original `Host` and scheme so origin checks keep
working, and never cache responses that set cookies.

## 8. Threat model (summary)

ROADMAP goal 100 / SECURITY-100 #100. Published so an external reviewer
can check it; no independent audit has happened yet, and PledgePack makes
no "audited" claim until one does.

| Asset | Attacker | Entry point | Control (proof) |
|---|---|---|---|
| Developer machine | malicious npm package or plugin | plugin load, build-time code | Ed25519-signed JS plugins and a capability allowlist by default, `pledge-plugins.lock` for `build`; WASM plugins cannot be loaded by `pledge` (SECURITY-100 E) |
| Server secrets | app code shipped to the browser | client bundle | PP-SEC-001/002 and PP-BND-001 graph checks with `--policy` (CONTRACT §4); PP-SEC-003 output scan when a v2 policy sets `secrets.scan_output` |
| Bundled dependencies | a `node_modules` package changed after install | package files | PP-INT-001 compares packages with the lockfile when the v2 policy sets `integrity.node_modules` (`v3_modified_package_is_int_001`) |
| Server capabilities | dependency reaching `fs`/`net`/`process` | import graph | PP-CAP-001: packages get no capabilities by default |
| End users | script injection through build output | HTML, generated JS | no inline scripts in forbid mode, SRI on every asset, CSP hashes, `js_str` escaping, Trusted Types-safe HMR client |
| Build output | tampered artifact or cache entry | deploy pipeline, remote cache | signed `.pledge-manifest.json`, `verify-dist --against`, signed remote-cache entries |
| Release binary | compromised release pipeline | npm/GitHub release | sha256 + cosign keyless signatures, SBOM, SLSA provenance (an `.intoto.bundle` per archive since 0.5.0) |
| Dev server | other local users / web pages | HTTP, WebSocket | token gate, origin checks, `fs_guard` path containment, frame caps |

Out of scope: runtime request handling, sessions, CSRF and SSR (PledgeJS,
CONTRACT §8); a compromised developer account or toolchain.

### 8.1 New surfaces (ROADMAP-2 goal 180)

Server bundles, the dev server as PledgeJS's default, and island
loading. Each threat names the test that fails if its mitigation breaks;
`new_surface_threats_name_existing_tests` (in
`crates/cli/tests/cli_help_docs.rs`) checks that every named test exists.

<!-- new-surface-threats -->
| Surface | Threat | Mitigation | Test |
|---|---|---|---|
| Server bundles | A server-only module is reachable from a client entry and ships to the browser | PP-BND-002 graph check fails the build | `v3_client_entry_reaching_server_entry_is_bnd_002` |
| Server bundles | Private env names or stack traces end up in client JS | env inlining only for the public prefix; production output scrubbed | `production_client_output_has_no_private_env_names_or_stack_traces` |
| Server bundles | Server source maps are served publicly and reveal source | server maps are written outside the public output | `v3_server_bundles_run_in_node_with_externals_and_private_maps` |
| Server bundles | A dependency in the server bundle uses `fs`/`net`/`child_process` without a grant | PP-CAP-001 with the import chain | `v3_new_package_beyond_its_grant_fails_with_package_capability_and_chain` |
| Server bundles | A package with install scripts or native code slips into the server build unnoticed | install report in manifest v3 | `v3_install_report_lists_install_script_and_native_packages` |
| Dev server | A web page on another origin reads modules or opens the HMR socket (CSRF, DNS rebinding) | Host and Origin checks on HTTP and WebSocket | `contract_allowed_hosts_gate_host_and_websocket_origin` |
| Dev server | Another local user or page calls the dev server without the session token | token gate on every request; rotation replaces the old token | `token_rotation_replaces_the_accepted_credential` |
| Dev server | `/@fs/` or `/@id/` paths read files outside the project | `fs_guard` path containment | `fs_guard_only_allows_files_inside_the_root` |
| Dev server | A tampered plugin runs per module in dev | the same signature check as `build` (the plugin lockfile is checked by `build` only) | `tampered_plugin_source_is_refused` |
| Dev server | Stalled connections exhaust workers | header read timeout | `header_read_timeout_closes_stalled_connection` |
| Island loading | A page loads another route's island code and data | islands are their own entries; a page preloads only its closure | `v3_island_page_loads_runtime_and_its_island_only` |
| Island loading | A CDN or proxy swaps a chunk | SRI on every script and preload, checked in a real browser | `built_csp_sri_and_trusted_types_hold_in_the_browser` |
| Island loading | An inline bootstrap script weakens the CSP | inline scripts are PP-CSP-001; styles are hashed | `inline_script_is_csp_001_and_styles_are_hashed` |
| Island loading | A crafted chunk id writes or loads a file outside the output | chunk ids are sanitized | `sanitize_chunk_id_cannot_escape_or_produce_bad_names` |
<!-- /new-surface-threats -->

## 9. Security regression corpus

ROADMAP-2 goal 179. Every fixed security bug gets a row here naming the
test that would fail if the bug came back. `security_corpus_names_existing_tests`
(in `crates/cli/tests/cli_help_docs.rs`) fails when a row names a test that
does not exist or when an ID repeats or is out of order. Add the row in
the same change as the fix, and cite its ID in the CHANGELOG entry.

<!-- security-corpus -->
| ID | Bug fixed | Test |
|---|---|---|
| SR-01 | Private env var names (`process.env.X`, `import.meta.env.X`) shipped in production client JS | `production_client_output_has_no_private_env_names_or_stack_traces` |
| SR-02 | `.env` `${VAR}` expansion could loop forever on self-referencing values | `env_expansion_is_single_pass_and_terminates` |
| SR-03 | `.env` parser panicked on a lone-quote value (`A="`) | `env_parser_never_panics` |
| SR-04 | `.env` values could break out of their quotes and inject code | `env_value_with_quote_escape_sequence_cannot_inject` |
| SR-05 | Pre-MAC (format 1) cache packs were silently accepted | `pre_mac_cache_pack_fails_the_build_until_cleared` |
| SR-06 | Cache pack format version was not covered by the MAC (downgrade) | `pack_format_version_is_covered_by_the_mac` |
| SR-07 | Persisted module graph reused across toolchain or config changes | `graph_cache_is_bound_to_toolchain_and_config` |
| SR-08 | OSV advisory cache could be forged to hide vulnerabilities | `osv_result_cache_is_macd_and_forgeries_are_ignored` |
| SR-09 | Remote cache entries could be replayed under another key or kept past expiry | `untrusted_signer_and_tampered_envelope_are_refused` |
| SR-10 | A hostile remote cache could force unbounded buffering | `hostile_endpoint_cannot_force_unbounded_buffering` |
| SR-11 | Remote cache TLS trusted any CA-issued certificate when a pin was wanted | `remote_cache_tls_pinning_accepts_the_pinned_key_only` |
| SR-12 | Service-worker caching patterns allowed catastrophic-backtracking regexes | `service_worker_patterns_must_be_linear_time_safe` |
| SR-13 | Route param names like `__proto__` reached the generated matcher | `hostile_route_param_names_are_refused` |
| SR-14 | i18n locale file patterns could read outside the project | `i18n_locale_files_are_contained_in_the_project` |
| SR-15 | A hostile `base` or unsafe service-worker pattern passed config validation | `config_rejects_unsafe_sw_patterns_and_hostile_base` |
| SR-16 | Preload hints were emitted without SRI | `sri_injects_into_preload_hints` |
| SR-17 | Title and entry values were injected into HTML unescaped | `goal7_title_and_entry_escaped` |
| SR-18 | Meta tag values were injected into attributes unescaped | `goal7_meta_values_are_attr_escaped` |
| SR-19 | Sitemap entries were not escaped | `sitemap_escapes_hostile_page_names` |
| SR-20 | Package `exports` targets could escape the package directory | `exports_target_cannot_escape_the_package` |
| SR-21 | Plugin-resolved ids could escape the project root | `plugin_resolved_ids_cannot_escape_the_project_root` |
| SR-22 | Chunk ids could produce path-escaping file names | `sanitize_chunk_id_cannot_escape_or_produce_bad_names` |
| SR-23 | Strict preset accepted an insecure remote cache | `strict_preset_refuses_insecure_remote_cache` |
| SR-24 | Strict preset accepted unsigned plugins and unacknowledged high-risk capabilities | `strict_requires_acknowledging_high_risk_plugin_capabilities` |
| SR-25 | `pledge serve`/`preview` sent fewer security headers than the Node server | `static_service_applies_security_headers` |
| SR-26 | Postinstall's curl fallback allowed plain-HTTP downloads | `postinstall_downloads_are_https_only` |
| SR-27 | Stalled connections held dev-server workers open | `header_read_timeout_closes_stalled_connection` |
| SR-28 | WASM plugin traps leaked host paths and backtraces | `trap_error_does_not_leak_host_paths_or_backtrace` |
| SR-29 | A revoked plugin signing key was still accepted for WASM plugins | `revoked_signing_key_refused_for_wasm_plugin` |
| SR-30 | A revoked dist-manifest signing key could not be refused | `dist_manifest_key_rotation_and_revocation` |
| SR-31 | Dev-server file serving could be steered outside the root | `fs_guard_only_allows_files_inside_the_root` |
<!-- /security-corpus -->

## Reporting

Report vulnerabilities privately per the policy in the framework repo's
`SECURITY.md` — do not open public issues for security reports.

Disclosure targets (SECURITY-100 #90): acknowledgement within 3 business
days, a fix or mitigation for critical/high issues within 30 days, and a
published advisory once a fixed release is available.
