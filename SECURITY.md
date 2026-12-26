# Security Policy

PledgePack is designed for security-conscious builds. This document describes
the threat model, what the built-in controls do and do not guarantee, and how
to configure the strict preset.

## Reporting a vulnerability

Report security issues privately via GitHub Security Advisories on this
repository. Do not open public issues for exploitable vulnerabilities.
Disclosure targets are in `docs/SECURITY.md` (Reporting).

## Threat model

### Trust boundaries

| Boundary | Trust assumption |
|---|---|
| Project source files | **Untrusted input.** Filenames, directory names, and file contents are escaped before reaching generated code. |
| Dependencies / `node_modules` | **Untrusted.** Post-emit secret scanning covers all output formats (incl. `.map`, `.svg`, `sw.js`). Supply-chain content cannot inject JS into emitted bundles through codegen sinks. |
| JS plugins | **Trusted code.** Plugins run in a QuickJS sandbox but their `resolveId`/`transform` output feeds the bundle. JS plugins need a `pledge` built with the `js-plugins` Cargo feature; the default binary refuses a config that lists plugins and names the feature. Signed plugins are required by default (`pluginSecurity.requireSigned = true`); `false` is an explicit, warned opt-out that also turns off the capability check. Plugin-declared capabilities are default-deny: only `fs:read`, `cache`, `stdout:write` are granted unless `pluginSecurity.allowCapabilities` adds more, and `process:spawn` is always denied. |
| WASM plugins | **Not loadable by `pledge` today.** No crate depends on `wasm-plugin-host`, so no binary can run a WASM plugin. The controls below exist and are tested in that crate only. **Sandboxed.** The Wasmtime host links a small base set (`wasi:io`, `wasi:clocks`, `wasi:cli`) under a restricted context: empty environment and args, empty stdin, discarded stdout/stderr. `wasi:filesystem` is linked only when the signed sidecar declares `fs:read`/`fs:write`, and only over approved preopened directories. Sockets, `wasi:http` and `wasi:random` are never linked. Fuel and memory limits are enforced. |
| Dev server | **Developer-local.** Loopback binds are open unless `devServer.accessToken` is set; non-loopback binds require a 128-bit access token (constant-time compare, global rate limit). Host/Origin/DNS-rebinding validation applies to HTTP and WebSocket. No `Access-Control-*` headers are sent unless `devServer.cors` is `"any"`. `fs_guard` serves only canonicalized paths inside allowed roots; UNC/device paths, NULs, trailing dots/spaces, `.env*` and key material are refused. |
| Local cache (`node_modules/.pledge-cache`) | **Integrity-protected.** Packs and `module_graph.bin` carry a keyed BLAKE3 MAC (key from `PLEDGE_LOCAL_CACHE_KEY` or a per-cache key file in `~/.pledge/keys/`). Tampered or foreign entries are rejected and rebuilt. |
| Remote cache | **Signed + transport-secured.** Needs the `remote-cache` Cargo feature; the default binary warns and builds without it. Entries are Ed25519-signed envelopes verified against `cache.remote.trustedKeys` before decode. `http://` endpoints are refused unless `cache.remote.allowInsecureHttp` is set. Bearer auth is sent on HTTP(S) requests. With no signing material configured the remote cache is disabled unless `allowUnsigned` is set — it never silently trusts unsigned remote output. |

### What is NOT guaranteed

- **JS plugins are not a security sandbox.** The QuickJS runtime limits
  memory and hook time, but a signed/trusted plugin's output *is* bundle
  input. Plugin signing is the boundary; audit your signers.
- **Secret scanning is best-effort detection**, not proof of absence.
  It is on by default. Recognized credentials and non-public `.env` values
  fail the build in every mode; high-entropy findings warn by default and
  `security.preset: "strict"` fails on them.
- **The dev server is not a production server.** Do not expose it; use
  `pledgepack preview`/`serve` semantics only for local development.

## Strict preset

```jsonc
// pledge.json
{ "security": { "preset": "strict" } }
```

Strict mode:

- Keeps SRI (SHA-384) and secret scanning on (both are on by default) and
  turns on CSP generation (`auto`) when `security.csp` is `"off"`.
- Fails the build on high-entropy secret-scan findings (not just warnings).
- Forces `sourceMapMode: "nosources"` (source maps never embed
  `sourcesContent`).
- Forces `pluginSecurity.requireSigned = true` (with a warning).
- Replaces an empty `envPrefix` (which would inline every OS env var) with
  `["PLEDGE_"]` and warns.
- Fails inline `on*=` event handlers in emitted HTML.
- Refuses high-risk `pluginSecurity.allowCapabilities` entries (`fs:write`,
  `network`, `process:spawn`) not listed in
  `pluginSecurity.acknowledgeCapabilities`, and the remote cache's
  `allowUnsigned`, `allowInsecureHttp` and `http://` endpoints.
- `PLEDGE_SECURITY_PRESET=strict` in the environment also turns it on.

Environment values are part of every transform cache key in all modes, so a
rotated secret cannot persist through a stale transform.

## Remote cache configuration

```jsonc
{
  "cache": {
    "remote": {
      "enabled": true,
      "backend": "http",
      "endpoint": "https://cache.example.com",
      "trustedKeys": ["<hex-pub>"],  // verifies entries this build downloads
      "allowUnsigned": false,        // default; set true only for testing
      "allowInsecureHttp": false     // default; refuses http:// endpoints
    }
  }
}
```

Secrets stay out of the config file. The signing seed comes from
`PLEDGE_CACHE_SIGN_KEY` (signs entries this build uploads) and the bearer
token from `PLEDGE_CACHE_AUTH_TOKEN`.

## Dependency and supply-chain policy

- `deny.toml` restricts registries, forbids git/wildcard deps, enforces a
  license allowlist, and rejects duplicate versions (except the listed
  `bans.skip` entries).
- `cargo audit` and `cargo deny` run in CI and again at release time;
  every advisory ignore carries a `review-by` date and
  `scripts/check-stale-ignores.sh` fails CI once it passes.
- `pledge doctor` scans npm dependencies against OSV.dev (results are
  cached under a MAC and labelled by source; the scanner reports degraded
  mode when offline).
- The npm postinstall verifies a SHA-256 sidecar for the native binary
  (missing/mismatch is fatal unless `PLEDGE_SKIP_CHECKSUM=1`). Missing
  signature files are fatal too, unless `PLEDGE_ALLOW_UNSIGNED=1`. When
  cosign is installed it verifies the `verify-blob` signature;
  `PLEDGE_REQUIRE_SIGNATURE=1` makes a missing cosign an error. See
  `docs/SECURITY.md` §1.
- GitHub Actions are pinned by commit SHA, not tags.
