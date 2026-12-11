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
- **Sigstore/cosign keyless signature** — releases are signed by the
  release workflow's OIDC identity. When `cosign` is installed, the
  installer verifies `.sig` + `.pem`, pinning the signer to the repo's
  `release.yml`. A verification failure is fatal.
- **`PLEDGE_REQUIRE_SIGNATURE=1`** — makes "cosign not installed" or "no
  `.sig`/`.pem` published" a hard failure instead of a warning. Use it in
  locked-down environments where unverified provenance is unacceptable.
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
  --certificate-identity-regexp '^https://github\.com/pledgeandgrow/pledgepack/\.github/workflows/release\.yml@refs/(tags|heads)/.+$' \
  --certificate-oidc-issuer https://token.actions.githubusercontent.com \
  pledge-<target>.tar.gz
```

## 2. Remote build cache — signed entries

The remote cache (HTTP/S3/GCS) shares transform results across machines.
**A fetched cache entry is executable output — an attacker who can write
to the endpoint could inject code into every build.** Entries are
therefore Ed25519-signed envelopes, not bare payloads.

Configuration (`pledge.config` / `pledgepack.config` JSON,
`cache.remote.*`):

| Key | Meaning |
| --- | --- |
| `enabled`, `backend`, `endpoint`, `bucket`, `region`, `namespace` | Standard remote settings |
| `trustedKeys` | Extra Ed25519 public keys (hex) allowed to sign entries — for consuming entries signed by other machines |
| `allowInsecureHttp` | Explicit opt-out for non-HTTPS HTTP endpoints. **Never in production.** |
| `allowUnsigned` | Explicit opt-out accepting unauthenticated entries. **Never in production** — a compromised endpoint becomes a code-injection primitive. |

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

## 3. Plugin sandboxing

Plugins (`js-plugin-host`, `wasm-plugin-host`) are third-party code but
run inside the build:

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

## 4. `pledge serve` / `pledge preview`

The static server emits the same security headers as the PledgeStack Node
server (`nosniff`, `X-Frame-Options: DENY`, `Permissions-Policy`, COOP,
CORP, `Origin-Agent-Cluster`, `X-Permitted-Cross-Domain-Policies`,
`Referrer-Policy`, `X-XSS-Protection: 0`), 404s dot-paths except
`/.well-known/`, and never serves hidden files. CSP arrives via the
build's `<meta>` injection or `_headers` file; HSTS is TLS-terminator
territory (this server is plain HTTP).

## 5. Build-time protections

- **Secret scan** — emitted output is scanned for credential patterns;
  `security.preset: "strict"` fails the build on any finding.
- **Advisory scan** — dependency vulnerabilities checked against OSV
  (`security.rs`); CI runs `cargo audit` + `cargo deny` (advisories,
  licenses, bans, sources) on every push/PR, and the release workflow
  re-gates at tag time so a late disclosure blocks the release.
- **`pledge dev`** — host allowlist/DNS-rebinding handling in the dev
  server (`origin_guard.rs`).
- **CSP/SRI generation** (`security.csp: "auto"`, `security.sri: true`) —
  hashes inline blocks, injects integrity on scripts, stylesheets, and
  `modulepreload`/`preload` hints, emits `wasm-src`/`'wasm-unsafe-eval'`
  when `.wasm` is produced. Under `strict`, inline `on*=` event handlers
  in emitted HTML fail the build. `security.coep: true` opts into
  cross-origin isolation (COEP `require-corp` + strict COOP) for
  SharedArrayBuffer; `security.trustedTypes: true` adds
  `require-trusted-types-for 'script'`; `security.reportUri` emits a
  `report-uri` directive — point it at an external collector, or at
  `POST /__pledge_csp_report` on `pledge dev` to see violations in the
  dev log (the PledgeStack runtime collects at `/__pledge__/csp-report`).
- **Module federation** — remote container URLs are validated at build
  time: HTTPS or same-origin paths only (`http://`/`javascript:` remotes
  fail). Pin `integrity` (`remotes: {app: {url, integrity: 'sha384-…'}}`)
  and the generated bootstrap verifies the remote via SubtleCrypto before
  importing it — a compromised CDN can't swap in hostile code silently.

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

## 7. Deployment hardening guide

ROADMAP goal 99 / SECURITY-100 #99. What PledgePack writes versus what the
host must configure. The header list below is checked against the
generator by `ops_guide_lists_every_generated_header`.

**What the build emits**

- `_headers` (Netlify / Cloudflare Pages format, `security.csp.headers`):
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
| PledgeStack server | n/a | PledgeStack sets the CSP (nonce or hash mode) from the manifest; serve `dist/` through it |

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
| Developer machine | malicious npm package or plugin | plugin load, build-time code | Ed25519-signed plugins by default; WASM plugins get only declared WASI interfaces and confined preopens (SECURITY-100 E) |
| Server secrets | app code shipped to the browser | client bundle | PP-SEC-001/002 and PP-BND-001 graph checks with `--policy` (CONTRACT §4) |
| Server capabilities | dependency reaching `fs`/`net`/`process` | import graph | PP-CAP-001: packages get no capabilities by default |
| End users | script injection through build output | HTML, generated JS | no inline scripts in forbid mode, SRI on every asset, CSP hashes, `js_str` escaping, Trusted Types-safe HMR client |
| Build output | tampered artifact or cache entry | deploy pipeline, remote cache | signed `.pledge-manifest.json`, `verify-dist --against`, signed remote-cache entries |
| Release binary | compromised release pipeline | npm/GitHub release | sha256 + cosign keyless signatures, SBOM, SLSA provenance (once released) |
| Dev server | other local users / web pages | HTTP, WebSocket | token gate, origin checks, `fs_guard` path containment, frame caps |

Out of scope: runtime request handling, sessions, CSRF and SSR (PledgeStack,
CONTRACT §8); a compromised developer account or toolchain.

## Reporting

Report vulnerabilities privately per the policy in the framework repo's
`SECURITY.md` — do not open public issues for security reports.

Disclosure targets (SECURITY-100 #90): acknowledgement within 3 business
days, a fix or mitigation for critical/high issues within 30 days, and a
published advisory once a fixed release is available.
