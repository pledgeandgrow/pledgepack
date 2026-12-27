# Security Policy

PledgePack is designed for security-conscious builds. This document describes
the threat model, what the built-in controls do and do not guarantee, and how
to configure the strict preset.

## Reporting a vulnerability

Report security issues privately via GitHub Security Advisories on this
repository. Do not open public issues for exploitable vulnerabilities.

## Safe harbour

We want people to look for security problems in PledgePack, and we will not
take legal action against anyone who does so in good faith. Research that
follows this policy is authorised by us. If someone else brings a claim
against you for it, we will say that you acted within this policy.

Good faith means:

- you test only your own installation, or systems you have permission to test;
- you do not read, change or delete data that is not yours, and you stop
  and tell us if you come across any;
- you do not degrade a service other people use (no denial of service, no
  spam);
- you give us a reasonable time to fix the problem before you publish it.
  We aim for 90 days at most, and we will agree a date with you.

We will acknowledge your report within 72 hours, keep you informed while we
work on it, credit you in the advisory unless you ask us not to, and publish
the advisory with the fix. We do not pay bounties at the moment.

This policy covers the code in this repository and the packages published
from it. It does not cover apps other people build with it, or their
servers: for those, follow their own policy.

## Threat model

### Trust boundaries

| Boundary | Trust assumption |
|---|---|
| Project source files | **Untrusted input.** Filenames, directory names, and file contents are escaped before reaching generated code. |
| Dependencies / `node_modules` | **Untrusted.** Post-emit secret scanning covers all output formats (incl. `.map`, `.svg`, `sw.js`). Supply-chain content cannot inject JS into emitted bundles through codegen sinks. |
| JS plugins | **Trusted code.** Plugins run in a QuickJS sandbox but their `resolveId`/`transform` output feeds the bundle. Signed plugins are required by default (`plugin_security.require_signed = true`); `false` is an explicit, warned opt-out. Plugin-declared capabilities are default-deny: only `fs:read`, `cache`, `stdout:write` are granted unless `plugin_security.allow_capabilities` adds more. |
| WASM plugins | **Sandboxed.** The Wasmtime host links a small base set (`wasi:io`, `wasi:clocks`, `wasi:cli`) under a restricted context: empty environment and args, empty stdin, discarded stdout/stderr. `wasi:filesystem` is linked only when the signed sidecar declares `fs:read`/`fs:write`, and only over approved preopened directories. Sockets, `wasi:http` and `wasi:random` are never linked. Fuel and memory limits are enforced. |
| Dev server | **Developer-local.** Loopback binds are open; non-loopback binds require a 128-bit access token (constant-time compare, rate limited). Host/Origin/DNS-rebinding validation applies to HTTP and WebSocket. `fs_guard` serves only canonicalized paths inside allowed roots; UNC/device paths, NULs, trailing dots/spaces, `.env*` and key material are refused. |
| Local cache (`node_modules/.pledge-cache`) | **Integrity-protected.** Packs and `module_graph.bin` carry a keyed BLAKE3 MAC (key from `PLEDGE_LOCAL_CACHE_KEY` or a per-project key file in `~/.pledge/keys/`). Tampered or foreign entries are rejected and rebuilt. |
| Remote cache | **Signed + transport-secured.** Entries are Ed25519-signed envelopes verified against `cache.remote.trustedKeys` before decode. `http://` endpoints are refused unless `cache.remote.allowInsecureHttp` is set. Bearer auth is sent on GET/PUT. With no signing material configured the remote cache is disabled — it never silently trusts unsigned remote output. |

### What is NOT guaranteed

- **JS plugins are not a security sandbox.** The QuickJS runtime limits
  memory and hook time, but a signed/trusted plugin's output *is* bundle
  input. Plugin signing is the boundary; audit your signers.
- **Secret scanning is best-effort detection**, not proof of absence.
  High-entropy findings warn by default; `security.preset: "strict"` fails on them.
- **The dev server is not a production server.** Do not expose it; use
  `pledgepack preview`/`serve` semantics only for local development.

## Strict preset

```jsonc
// pledge.json
{ "security": { "preset": "strict" } }
```

Strict mode:

- Enables SRI (SHA-384), CSP generation (`auto`), and secret scanning.
- Fails the build on high-entropy secret-scan findings (not just warnings).
- Forces `sourceMapMode: "nosources"` (source maps never embed
  `sourcesContent`).
- Forces `plugin_security.require_signed = true`.
- Replaces an empty `envPrefix` (which would inline every OS env var) with
  `["PLEDGE_"]` and warns.
- Refuses `pluginSecurity.requireSigned = false`, high-risk
  `allow_capabilities` not listed in `acknowledge_capabilities`, and the
  remote cache's `allowUnsigned` / `allowInsecureHttp`.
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
  license allowlist, and rejects duplicate versions.
- `cargo audit` runs in CI; dated advisory ignores expire.
- Vulnerability scanning queries OSV.dev (results are offline-cached and
  labelled by source; the scanner reports degraded mode when offline).
- The npm postinstall verifies a SHA-256 sidecar for the native binary
  (missing/mismatch is fatal) and verifies a cosign `verify-blob` attestation
  when present.
- GitHub Actions are pinned by commit SHA, not tags.
