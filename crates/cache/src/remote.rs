// Remote cache backend for sharing transform cache across machines.
//
// Supports content-addressable storage via:
//   - HTTP REST API (generic, self-hosted)
//   - S3-compatible storage (AWS S3, MinIO, Cloudflare R2, etc.)
//   - GCS (Google Cloud Storage)
//
// The remote cache is used as a fallback when the local disk cache
// misses. This enables CI builds to share cache across runs and
// team members to share cache across machines.

use anyhow::{Result, bail};
use serde::{Deserialize, Serialize};
use tracing::{debug, info, warn};

use crate::advanced::{
    SignedCacheEntry, derive_signing_keypair, sign_cache_entry, verify_cache_entry,
};
use ed25519_dalek::{SigningKey, VerifyingKey};

/// Environment variable holding the remote-cache authentication token.
pub const AUTH_TOKEN_ENV: &str = "PLEDGE_CACHE_AUTH_TOKEN";
/// Environment variable holding the remote-cache signing seed. The Ed25519
/// keypair is derived deterministically from it, so every machine sharing
/// the cache can both sign and verify with the same value.
pub const SIGN_KEY_ENV: &str = "PLEDGE_CACHE_SIGN_KEY";

/// Validate that a URL is safe to use (no shell metacharacters, must be http/https).
/// This guards against command injection when URLs are passed to subprocesses
/// (e.g. `aws s3 cp` / `gsutil cp`) and ensures only http(s) schemes reach the
/// HTTP client.
#[cfg_attr(not(feature = "remote"), allow(dead_code))]
fn validate_url(url: &str) -> Result<()> {
    // Reject shell metacharacters that could enable injection when the URL is
    // forwarded to a CLI subprocess (S3/GCS backends).
    check_no_shell_metachars(url)?;
    // For the HTTP backend, require an explicit http(s) scheme.
    if !(url.starts_with("https://") || url.starts_with("http://")) {
        bail!("URL must use http or https scheme: {}", url);
    }
    Ok(())
}

/// Validate an object-store URL (s3:// or gs://) for use with CLI subprocesses.
fn validate_object_url(url: &str) -> Result<()> {
    check_no_shell_metachars(url)?;
    if !(url.starts_with("s3://") || url.starts_with("gs://")) {
        bail!("Object URL must use s3 or gs scheme: {}", url);
    }
    Ok(())
}

fn check_no_shell_metachars(url: &str) -> Result<()> {
    const SHELL_METACHARS: &[char] = &[
        ';', '|', '&', '$', '`', '(', ')', '<', '>', '\n', '\r', '*', '?', '[', ']', '{', '}', '!',
        '#', '~', '"', '\'', '\\', ' ',
    ];
    if url.contains(SHELL_METACHARS) {
        bail!("URL contains forbidden shell metacharacters: {}", url);
    }
    Ok(())
}

/// Run blocking `reqwest` work off the async runtime. `reqwest::blocking`
/// creates and drops a tokio runtime per call, which panics on a thread that
/// is already inside one ("Cannot drop a runtime in a context where
/// blocking is not allowed") — and `pledge build` drives the engine from the
/// CLI's tokio runtime, so every remote-cache build crashed. Elsewhere (rayon
/// workers, tests) the closure runs in place.
fn off_async<T: Send>(f: impl FnOnce() -> T + Send) -> T {
    if tokio::runtime::Handle::try_current().is_ok() {
        std::thread::scope(|s| match s.spawn(f).join() {
            Ok(v) => v,
            Err(p) => std::panic::resume_unwind(p),
        })
    } else {
        f()
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RemoteCacheConfig {
    /// Backend type: "http", "s3", "gcs"
    pub backend: String,
    /// URL/endpoint (e.g., "https://cache.example.com" or "https://s3.amazonaws.com")
    pub endpoint: String,
    /// Bucket name (for S3/GCS)
    pub bucket: Option<String>,
    /// Region (for S3)
    pub region: Option<String>,
    /// Access key (for S3/GCS)
    pub access_key: Option<String>,
    /// Secret key (for S3/GCS)
    pub secret_key: Option<String>,
    /// Namespace prefix for cache keys (e.g., "myproject/")
    pub namespace: Option<String>,
    /// Request timeout in seconds
    pub timeout_secs: u64,
    /// Whether remote cache is enabled
    pub enabled: bool,
    /// Bearer token sent as `Authorization` on HTTP(S) requests.
    /// Prefer [`AUTH_TOKEN_ENV`] over embedding secrets in config files.
    pub auth_token: Option<String>,
    /// Seed for the deterministic Ed25519 keypair that signs entries.
    /// Prefer [`SIGN_KEY_ENV`] over embedding secrets in config files.
    pub signing_seed: Option<String>,
    /// Extra trusted Ed25519 public keys (hex) allowed to sign entries —
    /// for consuming entries produced by machines holding a different seed.
    pub trusted_keys: Vec<String>,
    /// Explicit opt-out for non-HTTPS HTTP endpoints. Never set in production.
    pub allow_insecure_http: bool,
    /// Explicit opt-out for unsigned remote entries. Without a signing seed
    /// or trusted keys, remote entries cannot be authenticated at all —
    /// enabling this accepts whatever the endpoint returns, including
    /// attacker-controlled code. Never set in production.
    pub allow_unsigned: bool,
    /// PEM files of the only CAs trusted for an HTTPS endpoint (replaces the
    /// built-in web PKI roots). SECURITY-100 #51.
    pub trusted_certs: Vec<String>,
    /// `sha256/<base64>` SubjectPublicKeyInfo pins; some certificate in the
    /// endpoint's chain must match one. SECURITY-100 #51.
    pub spki_pins: Vec<String>,
    /// Largest entry accepted from the endpoint, in bytes. Bodies are read
    /// through this cap, so a hostile endpoint cannot force unbounded
    /// buffering before the signature check. SECURITY-100 #52.
    pub max_entry_bytes: u64,
    /// Lifetime of entries this machine signs, and the oldest signed entry
    /// it accepts, in seconds. SECURITY-100 #53.
    pub entry_ttl_secs: u64,
}

/// Default [`RemoteCacheConfig::max_entry_bytes`]: 64 MiB.
pub const DEFAULT_MAX_ENTRY_BYTES: u64 = 64 * 1024 * 1024;
/// Default [`RemoteCacheConfig::entry_ttl_secs`]: 7 days.
pub const DEFAULT_ENTRY_TTL_SECS: u64 = 7 * 24 * 3600;
/// Clock skew tolerated for a signed entry's `created_at`.
const MAX_CLOCK_SKEW_SECS: u64 = 300;
/// Magic of the signed remote envelope (format 2: key, signer, expiry).
const ENVELOPE_MAGIC: &str = "pledge-remote-cache/2";

/// The signed payload of a remote entry (SECURITY-100 #53, #54): the entry
/// bytes bound to the cache key they were stored under, the signer's key ID
/// and a validity window. All of it is covered by the Ed25519 signature, so
/// an entry cannot be replayed under another key, attributed to another
/// signer, or served after it expires.
#[derive(Debug, Clone, Serialize, Deserialize)]
struct RemoteEnvelope {
    magic: String,
    key: String,
    signer: String,
    created_at: u64,
    expires_at: u64,
    entry: Vec<u8>,
}

/// Key ID of an Ed25519 public key: the first 16 bytes of its BLAKE3 hash,
/// in hex. Printed by `pledge cache` diagnostics and bound into entries.
pub fn signer_key_id(public_key: &[u8]) -> String {
    blake3::hash(public_key).to_hex()[..32].to_string()
}

/// A verified remote entry and who signed it.
#[derive(Debug, Clone)]
pub struct VerifiedEntry {
    pub entry: RemoteCacheEntry,
    /// [`signer_key_id`] of the signer; `None` for an unsigned entry
    /// (`allow_unsigned`).
    pub signer: Option<String>,
    pub created_at: u64,
    pub expires_at: u64,
}

fn now_secs() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

impl Default for RemoteCacheConfig {
    fn default() -> Self {
        Self {
            backend: "http".to_string(),
            endpoint: String::new(),
            bucket: None,
            region: None,
            access_key: None,
            secret_key: None,
            namespace: None,
            timeout_secs: 30,
            enabled: false,
            auth_token: None,
            signing_seed: None,
            trusted_keys: Vec::new(),
            allow_insecure_http: false,
            allow_unsigned: false,
            trusted_certs: Vec::new(),
            spki_pins: Vec::new(),
            max_entry_bytes: DEFAULT_MAX_ENTRY_BYTES,
            entry_ttl_secs: DEFAULT_ENTRY_TTL_SECS,
        }
    }
}

/// A cached entry stored remotely (same structure as local CacheEntry)
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RemoteCacheEntry {
    pub code: String,
    pub source_map: Option<String>,
    pub deps: Vec<String>,
    pub created_at: u64,
}

#[cfg(feature = "remote")]
type HttpClient = reqwest::blocking::Client;
/// Without the `remote` feature there is no HTTP client (goal 148).
#[cfg(not(feature = "remote"))]
#[derive(Clone)]
enum HttpClient {}

/// Remote cache client — abstracts over HTTP/S3/GCS backends
#[derive(Clone)]
pub struct RemoteCache {
    config: RemoteCacheConfig,
    enabled: bool,
    /// Shared HTTP client, built once. `reqwest::blocking::Client` spins up
    /// its own internal Tokio runtime (plus OS proxy autodiscovery) on every
    /// `build()`; a build is a real build-time cost, not the request's, was
    /// paying that cost on every single `get`/`set` call — up to two per
    /// module per build. On loopback that is invisible in isolation but
    /// compounds badly under CPU contention (hundreds of runtime spin-ups
    /// competing with the rest of the build for threads). One client is
    /// reused for the cache's whole lifetime instead; `reqwest::blocking::
    /// Client` is `Clone` (cheap, `Arc`-backed) so this struct stays `Clone`.
    /// `None` when the client failed to build (e.g. TLS backend init
    /// failure) — every call then behaves as a miss/no-op, same as disabled.
    #[cfg_attr(not(feature = "remote"), allow(dead_code))]
    client: Option<HttpClient>,
    /// Signing key derived from `signing_seed`/`PLEDGE_CACHE_SIGN_KEY`.
    signing_key: Option<SigningKey>,
    /// Trusted verifying keys: the derived key's public half plus every
    /// configured `trusted_keys` entry.
    trusted_keys: Vec<VerifyingKey>,
}

impl RemoteCache {
    pub fn new(mut config: RemoteCacheConfig) -> Self {
        // Secrets may also come from the environment; config wins when set.
        if config.auth_token.is_none() {
            config.auth_token = std::env::var(AUTH_TOKEN_ENV).ok();
        }
        if config.signing_seed.is_none() {
            config.signing_seed = std::env::var(SIGN_KEY_ENV).ok();
        }

        let mut enabled = config.enabled && !config.endpoint.is_empty();

        // HTTPS is mandatory for the HTTP backend; `allow_insecure_http` is
        // the deliberate, loud escape hatch.
        if enabled
            && config.backend == "http"
            && config.endpoint.starts_with("http://")
            && !config.allow_insecure_http
        {
            warn!(
                "Remote cache: refusing non-HTTPS endpoint {} — set cache.remote.allowInsecureHttp to override",
                config.endpoint
            );
            enabled = false;
        }

        // Signing material: derive the keypair from the seed when present;
        // the verifying half automatically becomes a trusted key.
        let (signing_key, mut trusted_keys) = match config.signing_seed.as_deref() {
            Some(seed) if !seed.is_empty() => {
                let (sk, vk) = derive_signing_keypair(seed.as_bytes());
                (Some(sk), vec![vk])
            }
            _ => (None, Vec::new()),
        };
        // The seed is only needed to derive the keypair (which ed25519-dalek
        // already zeroes on drop). Scrub the plaintext copy so it can't
        // linger in the retained config or a heap dump (SECURITY-100 #16).
        if let Some(mut seed) = config.signing_seed.take() {
            use zeroize::Zeroize;
            seed.zeroize();
        }
        for hex_key in &config.trusted_keys {
            match hex::decode(hex_key.trim())
                .ok()
                .and_then(|b| <[u8; 32]>::try_from(b.as_slice()).ok())
                .map(|b| VerifyingKey::from_bytes(&b))
            {
                Some(Ok(vk)) => trusted_keys.push(vk),
                _ => warn!("Remote cache: ignoring malformed trusted key '{}'", hex_key),
            }
        }
        // Without signing material or trusted keys, fetched bytes are
        // unauthenticated attacker-controlled code. Require an explicit
        // insecure opt-out.
        if enabled && trusted_keys.is_empty() && !config.allow_unsigned {
            warn!(
                "Remote cache: no signing key ({} or cache.remote.trustedKeys) — \
                 entries would be unauthenticated; disabling. \
                 Set cache.remote.allowUnsigned to accept unsigned entries (insecure).",
                SIGN_KEY_ENV
            );
            enabled = false;
        }
        if enabled && config.allow_unsigned {
            warn!(
                "Remote cache: UNSIGNED entries accepted (allowUnsigned) — \
                 a compromised cache endpoint can inject code into builds"
            );
        }
        if enabled && signing_key.is_none() {
            info!("Remote cache: verify-only mode (no signing seed; `set` is skipped)");
        }

        #[cfg(not(feature = "remote"))]
        let client: Option<HttpClient> = {
            if enabled {
                warn!(
                    "Remote cache: not built into this pledgepack binary (an optional feature \
                     since 0.5.0) — building without it. Install a build with it: \
                     `cargo install --git \
         https://github.com/pledgeandgrow/pledgepack pledgepack-cli --features remote-cache`"
                );
            }
            None
        };
        #[cfg(feature = "remote")]
        let client: Option<HttpClient> = {
            // TLS trust (SECURITY-100 #51). A configured but unusable trust
            // setting disables the cache rather than falling back to the
            // default roots.
            let pinned_tls = if enabled && config.backend == "http" {
                match crate::remote_tls::pinned_client_config(
                    &config.trusted_certs,
                    &config.spki_pins,
                ) {
                    Ok(tls) => tls,
                    Err(e) => {
                        tracing::error!("Remote cache: {e:#} — disabling the remote cache");
                        enabled = false;
                        None
                    }
                }
            } else {
                None
            };
            if enabled
                && config.backend != "http"
                && (!config.trusted_certs.is_empty() || !config.spki_pins.is_empty())
            {
                warn!(
                    "Remote cache: trustedCerts/spkiPins apply to the http backend only; \
                     the {} backend uses its CLI's TLS settings",
                    config.backend
                );
            }

            if enabled {
                let builder = reqwest::blocking::Client::builder();
                let builder = match pinned_tls
                    .map(Ok)
                    .unwrap_or_else(crate::remote_tls::default_client_config)
                {
                    Ok(tls) => builder.use_preconfigured_tls(tls),
                    Err(e) => {
                        tracing::error!("Remote cache: {e:#}");
                        builder
                    }
                };
                let timeout_secs = config.timeout_secs;
                match off_async(move || {
                    builder
                        .timeout(std::time::Duration::from_secs(timeout_secs))
                        .connect_timeout(std::time::Duration::from_secs(
                            config.timeout_secs.min(10),
                        ))
                        // A build cache endpoint is a project-configured, trusted
                        // destination, not general web traffic — it should never be
                        // routed through a corporate/system HTTP proxy. This also
                        // sidesteps a well-known reqwest-on-Windows stall: without
                        // `no_proxy()`, the client's first request (in some
                        // environments, every request) can block for many seconds
                        // to tens of seconds on a WinHTTP/WPAD proxy-autoconfig
                        // lookup before it ever reaches the network — reproduced
                        // against the real dev-server-adjacent build path even
                        // though an isolated loopback test of this same code
                        // completed in well under a second (see the tests below).
                        .no_proxy()
                        .build()
                }) {
                    Ok(c) => Some(c),
                    Err(e) => {
                        warn!(
                            "Remote cache: failed to build HTTP client, disabling: {}",
                            e
                        );
                        None
                    }
                }
            } else {
                None
            }
        };
        let enabled = enabled && client.is_some();
        Self {
            config,
            enabled,
            client,
            signing_key,
            trusted_keys,
        }
    }

    /// Check if remote cache is active
    pub fn is_enabled(&self) -> bool {
        self.enabled
    }

    /// Get a cache entry from the remote backend
    pub fn get(&self, key: &str) -> Result<Option<RemoteCacheEntry>> {
        if !self.enabled {
            return Ok(None);
        }

        match self.config.backend.as_str() {
            "http" => off_async(|| self.http_get(key)),
            "s3" => self.s3_get(key),
            "gcs" => self.gcs_get(key),
            _ => bail!("Unknown remote cache backend: {}", self.config.backend),
        }
    }

    /// Store a cache entry in the remote backend
    pub fn set(&self, key: &str, entry: &RemoteCacheEntry) -> Result<()> {
        if !self.enabled {
            return Ok(());
        }

        match self.config.backend.as_str() {
            "http" => off_async(|| self.http_set(key, entry)),
            "s3" => self.s3_set(key, entry),
            "gcs" => self.gcs_set(key, entry),
            _ => bail!("Unknown remote cache backend: {}", self.config.backend),
        }
    }

    #[cfg_attr(not(feature = "remote"), allow(dead_code))]
    fn build_url(&self, key: &str) -> String {
        let endpoint = self.config.endpoint.trim_end_matches('/');
        let ns = self
            .config
            .namespace
            .as_deref()
            .map(|n| n.trim_start_matches('/'))
            .unwrap_or("");
        if ns.is_empty() {
            format!("{}/cache/{}", endpoint, key)
        } else {
            format!("{}/cache/{}/{}", endpoint, ns, key)
        }
    }

    /// Serialize `entry` for upload under `key`. With a signing seed it is
    /// wrapped in a [`RemoteEnvelope`] (key, signer ID, validity window)
    /// signed as a [`SignedCacheEntry`]. Without a seed, only
    /// `allow_unsigned` permits an unsigned blob.
    fn encode_entry(&self, entry: &RemoteCacheEntry, key: &str) -> Result<Vec<u8>> {
        self.encode_entry_at(entry, key, now_secs())
    }

    fn encode_entry_at(&self, entry: &RemoteCacheEntry, key: &str, now: u64) -> Result<Vec<u8>> {
        let data = bincode::serde::encode_to_vec(entry, bincode::config::standard())?;
        match &self.signing_key {
            Some(sk) => {
                let envelope = RemoteEnvelope {
                    magic: ENVELOPE_MAGIC.to_string(),
                    key: key.to_string(),
                    signer: signer_key_id(sk.verifying_key().as_bytes()),
                    created_at: now,
                    expires_at: now.saturating_add(self.config.entry_ttl_secs),
                    entry: data,
                };
                let payload =
                    bincode::serde::encode_to_vec(&envelope, bincode::config::standard())?;
                Ok(bincode::serde::encode_to_vec(
                    sign_cache_entry(&payload, sk),
                    bincode::config::standard(),
                )?)
            }
            None if self.config.allow_unsigned => Ok(data),
            None => bail!(
                "Remote cache: no signing seed configured — refusing to upload an \
                 unsigned entry (set {} or cache.remote.allowUnsigned)",
                SIGN_KEY_ENV
            ),
        }
    }

    /// Decode fetched bytes. When trusted keys are configured the blob MUST
    /// be a valid [`SignedCacheEntry`] whose signature verifies — a hash
    /// inside the blob is never treated as proof of authenticity — and whose
    /// [`RemoteEnvelope`] names `key`, names the key that signed it, and is
    /// inside its validity window and this machine's `entry_ttl_secs`. Only
    /// `allow_unsigned` accepts a bare `RemoteCacheEntry`.
    fn decode_entry(&self, bytes: &[u8], key: &str) -> Option<RemoteCacheEntry> {
        match self.verify_entry_at(bytes, key, now_secs()) {
            Ok(v) => {
                if let Some(signer) = &v.signer {
                    debug!("Remote cache entry {} signed by {}", key, signer);
                }
                Some(v.entry)
            }
            Err(e) => {
                warn!("Remote cache: entry {} discarded: {}", key, e);
                None
            }
        }
    }

    /// Verify fetched bytes for `key` at time `now` (seconds).
    pub fn verify_entry_at(&self, bytes: &[u8], key: &str, now: u64) -> Result<VerifiedEntry> {
        if bytes.len() as u64 > self.config.max_entry_bytes {
            bail!(
                "{} bytes exceeds cache.remote.maxEntryBytes ({})",
                bytes.len(),
                self.config.max_entry_bytes
            );
        }
        if self.trusted_keys.is_empty() {
            if !self.config.allow_unsigned {
                // Unreachable: `new` disables the cache in this state.
                bail!("no trusted keys and unsigned mode off");
            }
            let (entry, _) = bincode::serde::decode_from_slice::<RemoteCacheEntry, _>(
                bytes,
                bincode::config::standard(),
            )?;
            return Ok(VerifiedEntry {
                entry,
                signer: None,
                created_at: 0,
                expires_at: u64::MAX,
            });
        }
        let (signed, _) = bincode::serde::decode_from_slice::<SignedCacheEntry, _>(
            bytes,
            bincode::config::standard(),
        )
        .map_err(|e| anyhow::anyhow!("bad signed envelope: {e}"))?;
        if !verify_cache_entry(&signed, &self.trusted_keys)? {
            bail!("signature verification FAILED (possible cache poisoning)");
        }
        let (env, _) = bincode::serde::decode_from_slice::<RemoteEnvelope, _>(
            &signed.data,
            bincode::config::standard(),
        )
        .map_err(|_| anyhow::anyhow!("signed payload is not a format-2 envelope (re-upload it)"))?;
        if env.magic != ENVELOPE_MAGIC {
            bail!("unknown envelope format `{}`", env.magic);
        }
        if env.key != key {
            bail!(
                "entry was signed for key {}, not {} (replayed entry)",
                env.key,
                key
            );
        }
        let signer = signer_key_id(&signed.public_key);
        if env.signer != signer {
            bail!(
                "entry names signer {} but was signed by {}",
                env.signer,
                signer
            );
        }
        if env.created_at > now.saturating_add(MAX_CLOCK_SKEW_SECS) {
            bail!(
                "entry is dated in the future ({} > {})",
                env.created_at,
                now
            );
        }
        if now > env.expires_at {
            bail!("entry expired at {}", env.expires_at);
        }
        if now.saturating_sub(env.created_at) > self.config.entry_ttl_secs {
            bail!(
                "entry is older than cache.remote.entryTtlSecs ({}s)",
                self.config.entry_ttl_secs
            );
        }
        let (entry, _) = bincode::serde::decode_from_slice::<RemoteCacheEntry, _>(
            &env.entry,
            bincode::config::standard(),
        )?;
        Ok(VerifiedEntry {
            entry,
            signer: Some(signer),
            created_at: env.created_at,
            expires_at: env.expires_at,
        })
    }

    /// `Authorization: Bearer` header value when an auth token is configured.
    #[cfg_attr(not(feature = "remote"), allow(dead_code))]
    fn auth_header(&self) -> Option<String> {
        self.config
            .auth_token
            .as_deref()
            .filter(|t| !t.is_empty())
            .map(|t| format!("Bearer {}", t))
    }

    #[cfg(not(feature = "remote"))]
    fn http_get(&self, _key: &str) -> Result<Option<RemoteCacheEntry>> {
        bail!("remote cache client unavailable")
    }

    #[cfg(feature = "remote")]
    fn http_get(&self, key: &str) -> Result<Option<RemoteCacheEntry>> {
        let url = self.build_url(key);
        validate_url(&url)?;
        debug!("Remote cache GET: {}", url);

        let Some(client) = self.client.as_ref() else {
            return Ok(None);
        };

        let mut req = client.get(&url);
        if let Some(auth) = self.auth_header() {
            req = req.header("Authorization", auth);
        }
        let resp = req.send();
        match resp {
            Ok(response) if response.status().is_success() => {
                // SECURITY-100 #52: never buffer more than the cap. A
                // declared length over it is refused before reading; an
                // undeclared or lying one is cut off at cap + 1 bytes.
                let max = self.config.max_entry_bytes;
                if response.content_length().is_some_and(|n| n > max) {
                    warn!(
                        "Remote cache: {} declares {} bytes, over maxEntryBytes {} — ignored",
                        key,
                        response.content_length().unwrap_or(0),
                        max
                    );
                    return Ok(None);
                }
                let Some(body) = read_capped(response, max) else {
                    warn!(
                        "Remote cache: {} body exceeds maxEntryBytes {} — ignored",
                        key, max
                    );
                    return Ok(None);
                };
                if body.is_empty() {
                    debug!("Remote cache miss (empty body): {}", key);
                    return Ok(None);
                }
                match self.decode_entry(&body, key) {
                    Some(entry) => {
                        info!("Remote cache hit: {}", key);
                        Ok(Some(entry))
                    }
                    None => Ok(None),
                }
            }
            Ok(response) => {
                debug!("Remote cache miss (status {}): {}", response.status(), key);
                Ok(None)
            }
            Err(e) => {
                debug!("Remote cache GET error: {}: {}", key, e);
                Ok(None)
            }
        }
    }

    #[cfg(not(feature = "remote"))]
    fn http_set(&self, _key: &str, _entry: &RemoteCacheEntry) -> Result<()> {
        bail!("remote cache client unavailable")
    }

    #[cfg(feature = "remote")]
    fn http_set(&self, key: &str, entry: &RemoteCacheEntry) -> Result<()> {
        let url = self.build_url(key);
        validate_url(&url)?;
        let data = self.encode_entry(entry, key)?;

        let Some(client) = self.client.as_ref() else {
            bail!("remote cache client unavailable");
        };

        // RFC 9530 digest: a server can refuse a truncated or altered body
        // instead of storing a half-written entry (SECURITY-100 #59).
        let digest = {
            use base64::Engine as _;
            use sha2::Digest as _;
            base64::engine::general_purpose::STANDARD.encode(sha2::Sha256::digest(&data))
        };
        let mut req = client
            .put(&url)
            .header("Content-Type", "application/octet-stream")
            .header("Content-Digest", format!("sha-256=:{digest}:"));
        if let Some(auth) = self.auth_header() {
            req = req.header("Authorization", auth);
        }
        let resp = req.body(data).send();

        match resp {
            Ok(response) if response.status().is_success() => {
                debug!("Remote cache stored: {}", key);
                Ok(())
            }
            Ok(response) => Err(anyhow::anyhow!(
                "Remote cache store failed (status {}): {}",
                response.status(),
                key
            )),
            Err(e) => Err(anyhow::anyhow!("Remote cache store failed: {}", e)),
        }
    }

    fn s3_get(&self, key: &str) -> Result<Option<RemoteCacheEntry>> {
        let bucket = self.config.bucket.as_deref().unwrap_or("pledgepack-cache");
        let region = self.config.region.as_deref().unwrap_or("us-east-1");
        let ns = self.config.namespace.as_deref().unwrap_or("");
        let object_key = if ns.is_empty() {
            key.to_string()
        } else {
            format!("{}/{}", ns, key)
        };
        let s3_url = format!("s3://{}/{}", bucket, object_key);
        validate_object_url(&s3_url)?;

        let output = run_capped(
            "aws",
            &["s3", "cp", &s3_url, "-", "--region", region],
            self.config.max_entry_bytes,
        );

        match output {
            Some(stdout) if !stdout.is_empty() => match self.decode_entry(&stdout, key) {
                Some(entry) => {
                    info!("S3 cache hit: {}/{}", bucket, object_key);
                    Ok(Some(entry))
                }
                None => Ok(None),
            },
            _ => {
                debug!("S3 cache miss: {}/{}", bucket, object_key);
                Ok(None)
            }
        }
    }

    fn s3_set(&self, key: &str, entry: &RemoteCacheEntry) -> Result<()> {
        let region = self
            .config
            .region
            .as_deref()
            .unwrap_or("us-east-1")
            .to_string();
        let data = self.encode_entry(entry, key)?;
        let (tmp_url, final_url) = self.object_publish_urls("s3", key)?;
        // SECURITY-100 #59: upload to `tmp/` first, then a server-side move,
        // so readers of the final key never see a half-written object.
        // Uploads stream from stdin (`aws s3 cp -`): no local temp file for
        // another user to pre-create or symlink-swap.
        let upload = run_with_stdin(
            "aws",
            &["s3", "cp", "-", &tmp_url, "--region", &region],
            &data,
        );
        check_cli("S3 cache upload", upload)?;
        let publish = std::process::Command::new("aws")
            .args(["s3", "mv", &tmp_url, &final_url, "--region", &region])
            .output();
        check_cli("S3 cache publish", publish)?;
        debug!("S3 cache stored: {}", final_url);
        Ok(())
    }

    /// `(tmp, final)` object URLs for an atomic publish of `key` on the
    /// `s3` or `gs` scheme: the temp object lives under `<ns>/tmp/` with a
    /// unique suffix and is moved onto the final key once complete.
    fn object_publish_urls(&self, scheme: &str, key: &str) -> Result<(String, String)> {
        let bucket = self.config.bucket.as_deref().unwrap_or("pledgepack-cache");
        let ns = self.config.namespace.as_deref().unwrap_or("");
        let prefix = if ns.is_empty() {
            String::new()
        } else {
            format!("{ns}/")
        };
        let nonce = {
            use rand::RngCore;
            let mut b = [0u8; 8];
            rand::rngs::OsRng.fill_bytes(&mut b);
            hex::encode(b)
        };
        let tmp = format!("{scheme}://{bucket}/{prefix}tmp/{key}.{nonce}");
        let fin = format!("{scheme}://{bucket}/{prefix}{key}");
        validate_object_url(&tmp)?;
        validate_object_url(&fin)?;
        Ok((tmp, fin))
    }

    fn gcs_get(&self, key: &str) -> Result<Option<RemoteCacheEntry>> {
        let bucket = self.config.bucket.as_deref().unwrap_or("pledgepack-cache");
        let ns = self.config.namespace.as_deref().unwrap_or("");
        let object_key = if ns.is_empty() {
            key.to_string()
        } else {
            format!("{}/{}", ns, key)
        };
        let gs_url = format!("gs://{}/{}", bucket, object_key);
        validate_object_url(&gs_url)?;

        let output = run_capped("gsutil", &["cp", &gs_url, "-"], self.config.max_entry_bytes);

        match output {
            Some(stdout) if !stdout.is_empty() => match self.decode_entry(&stdout, key) {
                Some(entry) => {
                    info!("GCS cache hit: {}/{}", bucket, object_key);
                    Ok(Some(entry))
                }
                None => Ok(None),
            },
            _ => {
                debug!("GCS cache miss: {}/{}", bucket, object_key);
                Ok(None)
            }
        }
    }

    fn gcs_set(&self, key: &str, entry: &RemoteCacheEntry) -> Result<()> {
        let data = self.encode_entry(entry, key)?;
        let (tmp_url, final_url) = self.object_publish_urls("gs", key)?;
        // Upload to tmp/ then move; see s3_set.
        let upload = run_with_stdin("gsutil", &["cp", "-", &tmp_url], &data);
        check_cli("GCS cache upload", upload)?;
        let publish = std::process::Command::new("gsutil")
            .args(["mv", &tmp_url, &final_url])
            .output();
        check_cli("GCS cache publish", publish)?;
        debug!("GCS cache stored: {}", final_url);
        Ok(())
    }
}

fn check_cli(what: &str, output: std::io::Result<std::process::Output>) -> Result<()> {
    match output {
        Ok(r) if r.status.success() => Ok(()),
        Ok(r) => Err(anyhow::anyhow!(
            "{what} failed: {}",
            String::from_utf8_lossy(&r.stderr)
        )),
        Err(e) => Err(anyhow::anyhow!("{what} failed: {e}")),
    }
}

/// Read at most `max` bytes; `None` when the body is longer (or unreadable).
fn read_capped(reader: impl std::io::Read, max: u64) -> Option<Vec<u8>> {
    use std::io::Read;
    let mut body = Vec::new();
    reader
        .take(max.saturating_add(1))
        .read_to_end(&mut body)
        .ok()?;
    (body.len() as u64 <= max).then_some(body)
}

/// Run `program args...` and read at most `max` bytes of its stdout; the
/// child is killed when it writes more. `None` on failure or overflow.
fn run_capped(program: &str, args: &[&str], max: u64) -> Option<Vec<u8>> {
    use std::process::{Command, Stdio};
    let mut child = Command::new(program)
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .ok()?;
    let stdout = child.stdout.take()?;
    let body = read_capped(stdout, max);
    if body.is_none() {
        let _ = child.kill();
    }
    let status = child.wait().ok()?;
    body.filter(|_| status.success())
}

/// Build a remote cache key from a content hash and function ID
pub fn remote_cache_key(content_hash: u64, function_id: &str, path: &str) -> String {
    let combined = format!("{}:{}:{}", content_hash, function_id, path);
    let hash = blake3::hash(combined.as_bytes());
    hash.to_hex().as_str().to_string()
}
/// Run `program args...` feeding `data` on stdin, returning its output.
/// The data is written from a separate thread so a child that produces
/// output before draining stdin cannot deadlock us.
fn run_with_stdin(
    program: &str,
    args: &[&str],
    data: &[u8],
) -> std::io::Result<std::process::Output> {
    use std::io::Write;
    use std::process::{Command, Stdio};

    let mut child = Command::new(program)
        .args(args)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()?;
    let mut stdin = child.stdin.take().expect("piped stdin");
    let payload = data.to_vec();
    let writer = std::thread::spawn(move || {
        let _ = stdin.write_all(&payload);
        // dropping `stdin` closes the pipe -> EOF for the child
    });
    let output = child.wait_with_output();
    let _ = writer.join();
    output
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_remote_cache_key_deterministic() {
        let key1 = remote_cache_key(123, "transform", "/src/a.ts");
        let key2 = remote_cache_key(123, "transform", "/src/a.ts");
        assert_eq!(key1, key2);
    }

    #[test]
    fn test_remote_cache_key_different_inputs() {
        let key1 = remote_cache_key(123, "transform", "/src/a.ts");
        let key2 = remote_cache_key(456, "transform", "/src/a.ts");
        assert_ne!(key1, key2);
    }

    #[test]
    fn test_disabled_remote_cache() {
        let config = RemoteCacheConfig::default();
        let cache = RemoteCache::new(config);
        assert!(!cache.is_enabled());
    }
}

#[cfg(all(test, feature = "remote"))]
mod hang_repro {
    use super::*;
    use std::io::{Read, Write};
    use std::net::TcpListener;

    /// A minimal HTTP/1.1 server (no framework): stores PUT bodies keyed by
    /// path, serves them back on GET, 404 otherwise. Runs until the test
    /// process exits.
    #[cfg(feature = "remote")]
    fn spawn_mock_server() -> u16 {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        std::thread::spawn(move || {
            let store: std::sync::Mutex<std::collections::HashMap<String, Vec<u8>>> =
                std::sync::Mutex::new(std::collections::HashMap::new());
            for stream in listener.incoming() {
                let Ok(mut stream) = stream else { continue };
                let mut buf = [0u8; 8192];
                let mut header_end = None;
                let mut data = Vec::new();
                while header_end.is_none() {
                    let Ok(n) = stream.read(&mut buf) else { break };
                    if n == 0 {
                        break;
                    }
                    data.extend_from_slice(&buf[..n]);
                    header_end = data.windows(4).position(|w| w == b"\r\n\r\n");
                }
                let Some(pos) = header_end else { continue };
                let head = String::from_utf8_lossy(&data[..pos]).to_string();
                let mut lines = head.lines();
                let request_line = lines.next().unwrap_or_default();
                let mut parts = request_line.split_whitespace();
                let method = parts.next().unwrap_or_default().to_string();
                let path = parts.next().unwrap_or_default().to_string();
                let content_len: usize = lines
                    .find_map(|l| {
                        l.to_ascii_lowercase()
                            .strip_prefix("content-length:")
                            .map(|v| v.trim().to_string())
                    })
                    .and_then(|v| v.parse().ok())
                    .unwrap_or(0);
                let mut body = data[pos + 4..].to_vec();
                while body.len() < content_len {
                    let Ok(n) = stream.read(&mut buf) else { break };
                    if n == 0 {
                        break;
                    }
                    body.extend_from_slice(&buf[..n]);
                }
                // Every response carries `Connection: close`: this server
                // handles exactly one request per socket and then drops it.
                // Without the header, a keep-alive client (reqwest) pools the
                // connection and may dispatch the NEXT request onto the dead
                // socket before noticing the FIN — a race that lost the GET
                // on ARM64 CI (`GET returned no entry` right after a
                // successful PUT).
                let mut s = store.lock().unwrap();
                if method == "PUT" {
                    s.insert(path, body);
                    let _ = stream.write_all(
                        b"HTTP/1.1 200 OK\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
                    );
                } else if method == "GET" {
                    if let Some(b) = s.get(&path) {
                        let head = format!(
                            "HTTP/1.1 200 OK\r\nContent-Type: application/octet-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                            b.len()
                        );
                        let _ = stream.write_all(head.as_bytes());
                        let _ = stream.write_all(b);
                    } else {
                        let _ = stream.write_all(
                            b"HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
                        );
                    }
                } else {
                    let _ = stream.write_all(
                        b"HTTP/1.1 405 Method Not Allowed\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
                    );
                }
            }
        });
        port
    }

    #[test]
    #[cfg(feature = "remote")]
    fn http_round_trip_completes_within_five_seconds() {
        let port = spawn_mock_server();
        let config = RemoteCacheConfig {
            backend: "http".to_string(),
            endpoint: format!("http://127.0.0.1:{port}"),
            enabled: true,
            timeout_secs: 5,
            // Loopback mock server — the insecure-http and unsigned-entry
            // opt-outs are explicit here so the production defaults stay on.
            allow_insecure_http: true,
            allow_unsigned: true,
            ..Default::default()
        };
        let cache = RemoteCache::new(config);
        let entry = RemoteCacheEntry {
            code: "console.log(1)".to_string(),
            source_map: None,
            deps: vec![],
            created_at: 0,
        };

        let cache2 = cache.clone();
        let entry2 = entry.clone();
        let (tx, rx) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let set_ok = cache2.set("k1", &entry2).is_ok();
            let got = cache2.get("k1").ok().flatten();
            let _ = tx.send((set_ok, got));
        });
        let (set_ok, got) = rx.recv_timeout(std::time::Duration::from_secs(5)).expect(
            "remote cache set/get did not complete within 5s on a local loopback \
                 server — a per-request reqwest::blocking::Client with default OS proxy \
                 detection is the known cause on Windows (WinHTTP proxy autodiscovery)",
        );
        assert!(set_ok, "PUT to mock remote cache failed");
        assert_eq!(got.expect("GET returned no entry").code, entry.code);
    }

    #[test]
    #[cfg(feature = "remote")]
    fn many_sequential_requests_stay_fast() {
        let port = spawn_mock_server();
        let config = RemoteCacheConfig {
            backend: "http".to_string(),
            endpoint: format!("http://127.0.0.1:{port}"),
            enabled: true,
            timeout_secs: 5,
            // Loopback mock server — the insecure-http and unsigned-entry
            // opt-outs are explicit here so the production defaults stay on.
            allow_insecure_http: true,
            allow_unsigned: true,
            ..Default::default()
        };
        let cache = RemoteCache::new(config);
        let entry = RemoteCacheEntry {
            code: "x".to_string(),
            source_map: None,
            deps: vec![],
            created_at: 0,
        };
        let (tx, rx) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let start = std::time::Instant::now();
            for i in 0..50 {
                let key = format!("k{i}");
                let _ = cache.set(&key, &entry);
                let _ = cache.get(&key);
            }
            let _ = tx.send(start.elapsed());
        });
        let elapsed = rx
            .recv_timeout(std::time::Duration::from_secs(20))
            .expect("50 sequential remote cache round trips did not finish within 20s");
        assert!(
            elapsed.as_millis() < 5000,
            "50 round trips to a local server took {elapsed:?} — expected well under 5s; \
             a fresh reqwest client per call is too slow for a per-module cache path"
        );
    }
}

#[cfg(test)]
mod integrity_tests {
    //! ROADMAP goals 56–59 / SECURITY-100 #51–#54, #59.
    use super::*;

    fn signed(seed: &str, ttl: u64) -> RemoteCache {
        RemoteCache::new(RemoteCacheConfig {
            enabled: true,
            endpoint: "https://cache.invalid".into(),
            signing_seed: Some(seed.into()),
            entry_ttl_secs: ttl,
            ..Default::default()
        })
    }

    fn entry(code: &str) -> RemoteCacheEntry {
        RemoteCacheEntry {
            code: code.into(),
            source_map: None,
            deps: vec![],
            created_at: 0,
        }
    }

    #[test]
    fn signed_entries_carry_key_signer_and_expiry() {
        let c = signed("seed-a", 3600);
        let now = 1_000_000;
        let bytes = c.encode_entry_at(&entry("x"), "k1", now).unwrap();
        let v = c.verify_entry_at(&bytes, "k1", now + 10).unwrap();
        assert_eq!(v.entry.code, "x");
        assert_eq!(v.created_at, now);
        assert_eq!(v.expires_at, now + 3600);
        let (_, vk) = derive_signing_keypair(b"seed-a");
        assert_eq!(
            v.signer.as_deref(),
            Some(signer_key_id(vk.as_bytes()).as_str())
        );

        // Replay under another key.
        let e = c
            .verify_entry_at(&bytes, "k2", now)
            .unwrap_err()
            .to_string();
        assert!(e.contains("replayed"), "{e}");
        // Expired.
        let e = c
            .verify_entry_at(&bytes, "k1", now + 3601)
            .unwrap_err()
            .to_string();
        assert!(e.contains("expired"), "{e}");
        // Dated in the future beyond the skew.
        let e = c
            .verify_entry_at(&bytes, "k1", now - 3600)
            .unwrap_err()
            .to_string();
        assert!(e.contains("future"), "{e}");
    }

    #[test]
    fn reader_ttl_caps_a_writer_with_a_long_expiry() {
        let writer = signed("seed-a", 365 * 24 * 3600);
        let reader = signed("seed-a", 3600);
        let bytes = writer.encode_entry_at(&entry("x"), "k", 0).unwrap();
        assert!(reader.verify_entry_at(&bytes, "k", 100).is_ok());
        let e = reader
            .verify_entry_at(&bytes, "k", 7200)
            .unwrap_err()
            .to_string();
        assert!(e.contains("entryTtlSecs"), "{e}");
    }

    #[test]
    fn untrusted_signer_and_tampered_envelope_are_refused() {
        let a = signed("seed-a", 3600);
        let b = signed("seed-b", 3600);
        let bytes = b.encode_entry_at(&entry("x"), "k", 10).unwrap();
        assert!(
            a.verify_entry_at(&bytes, "k", 10).is_err(),
            "b is not trusted by a"
        );

        // A trusted signer that lies about its key ID in the envelope.
        let (sk, _) = derive_signing_keypair(b"seed-a");
        let env = RemoteEnvelope {
            magic: ENVELOPE_MAGIC.into(),
            key: "k".into(),
            signer: "someone-else".into(),
            created_at: 10,
            expires_at: 100,
            entry: bincode::serde::encode_to_vec(entry("x"), bincode::config::standard()).unwrap(),
        };
        let payload = bincode::serde::encode_to_vec(&env, bincode::config::standard()).unwrap();
        let forged = bincode::serde::encode_to_vec(
            sign_cache_entry(&payload, &sk),
            bincode::config::standard(),
        )
        .unwrap();
        let e = a.verify_entry_at(&forged, "k", 10).unwrap_err().to_string();
        assert!(e.contains("names signer"), "{e}");

        // A format-1 signed entry (bare RemoteCacheEntry) is not accepted.
        let bare = bincode::serde::encode_to_vec(entry("x"), bincode::config::standard()).unwrap();
        let v1 = bincode::serde::encode_to_vec(
            sign_cache_entry(&bare, &sk),
            bincode::config::standard(),
        )
        .unwrap();
        assert!(a.verify_entry_at(&v1, "k", 10).is_err());
    }

    #[test]
    fn oversized_entries_are_refused_before_decoding() {
        let mut c = signed("seed-a", 3600);
        let bytes = c
            .encode_entry_at(&entry(&"x".repeat(4096)), "k", 10)
            .unwrap();
        c.config.max_entry_bytes = 1024;
        let e = c.verify_entry_at(&bytes, "k", 10).unwrap_err().to_string();
        assert!(e.contains("maxEntryBytes"), "{e}");
        assert!(read_capped(&b"12345"[..], 5).is_some());
        assert!(read_capped(&b"123456"[..], 5).is_none());
    }

    /// A server that answers every request with `len` bytes, optionally
    /// without a Content-Length (chunked-like, close-delimited body).
    #[cfg(feature = "remote")]
    fn spawn_big_body_server(len: usize, declare_length: bool) -> u16 {
        use std::io::{Read, Write};
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        std::thread::spawn(move || {
            for stream in listener.incoming() {
                let Ok(mut stream) = stream else { continue };
                let mut buf = [0u8; 4096];
                let _ = stream.read(&mut buf);
                let head = if declare_length {
                    format!("HTTP/1.1 200 OK\r\nContent-Length: {len}\r\nConnection: close\r\n\r\n")
                } else {
                    "HTTP/1.1 200 OK\r\nConnection: close\r\n\r\n".to_string()
                };
                let _ = stream.write_all(head.as_bytes());
                let chunk = vec![b'a'; 64 * 1024];
                let mut sent = 0;
                while sent < len {
                    let n = chunk.len().min(len - sent);
                    if stream.write_all(&chunk[..n]).is_err() {
                        break;
                    }
                    sent += n;
                }
            }
        });
        port
    }

    #[test]
    #[cfg(feature = "remote")]
    fn hostile_endpoint_cannot_force_unbounded_buffering() {
        for declare in [true, false] {
            let port = spawn_big_body_server(8 * 1024 * 1024, declare);
            let c = RemoteCache::new(RemoteCacheConfig {
                enabled: true,
                endpoint: format!("http://127.0.0.1:{port}"),
                allow_insecure_http: true,
                signing_seed: Some("seed".into()),
                max_entry_bytes: 64 * 1024,
                timeout_secs: 10,
                ..Default::default()
            });
            assert!(c.is_enabled());
            assert!(c.get("k").unwrap().is_none(), "declare_length={declare}");
        }
    }

    #[test]
    fn object_publish_goes_through_a_tmp_object() {
        let c = RemoteCache::new(RemoteCacheConfig {
            backend: "s3".into(),
            endpoint: "s3".into(),
            bucket: Some("b".into()),
            namespace: Some("ns".into()),
            ..Default::default()
        });
        let (tmp, fin) = c.object_publish_urls("s3", "abc").unwrap();
        assert_eq!(fin, "s3://b/ns/abc");
        assert!(tmp.starts_with("s3://b/ns/tmp/abc."), "{tmp}");
        let (tmp2, _) = c.object_publish_urls("s3", "abc").unwrap();
        assert_ne!(tmp, tmp2, "temp names are unique per upload");
    }

    /// A one-request-per-connection HTTPS server using rustls.
    #[cfg(feature = "remote")]
    fn spawn_tls_server(
        chain: Vec<rustls::pki_types::CertificateDer<'static>>,
        key: rustls::pki_types::PrivateKeyDer<'static>,
    ) -> u16 {
        use std::io::{Read, Write};
        let provider = std::sync::Arc::new(rustls::crypto::ring::default_provider());
        let cfg = rustls::ServerConfig::builder_with_provider(provider)
            .with_safe_default_protocol_versions()
            .unwrap()
            .with_no_client_auth()
            .with_single_cert(chain, key)
            .unwrap();
        let cfg = std::sync::Arc::new(cfg);
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        std::thread::spawn(move || {
            for stream in listener.incoming() {
                let Ok(stream) = stream else { continue };
                let cfg = cfg.clone();
                std::thread::spawn(move || {
                    let Ok(conn) = rustls::ServerConnection::new(cfg) else {
                        return;
                    };
                    let mut tls = rustls::StreamOwned::new(conn, stream);
                    let mut buf = [0u8; 4096];
                    if tls.read(&mut buf).is_err() {
                        return;
                    }
                    let _ = tls.write_all(
                        b"HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
                    );
                    let _ = tls.flush();
                    tls.conn.send_close_notify();
                    let _ = tls.flush();
                });
            }
        });
        port
    }

    /// SECURITY-100 #51: with `trustedCerts` the private CA is accepted;
    /// with a wrong SPKI pin the same server is refused even though its chain
    /// is valid; with the right pin it is accepted.
    #[test]
    #[cfg(feature = "remote")]
    fn remote_cache_tls_pinning_accepts_the_pinned_key_only() {
        use rcgen::{BasicConstraints, CertificateParams, IsCa, KeyPair};
        let ca_key = KeyPair::generate().unwrap();
        let mut ca_params = CertificateParams::new(Vec::<String>::new()).unwrap();
        ca_params.is_ca = IsCa::Ca(BasicConstraints::Unconstrained);
        let ca = ca_params.self_signed(&ca_key).unwrap();
        let leaf_key = KeyPair::generate().unwrap();
        let issuer = rcgen::Issuer::new(ca_params, ca_key);
        let leaf = CertificateParams::new(vec!["localhost".into()])
            .unwrap()
            .signed_by(&leaf_key, &issuer)
            .unwrap();
        let dir = std::env::temp_dir().join(format!("pp_tls_pin_{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let ca_pem = dir.join("ca.pem");
        std::fs::write(&ca_pem, ca.pem()).unwrap();

        let port = spawn_tls_server(
            vec![leaf.der().clone()],
            rustls::pki_types::PrivateKeyDer::Pkcs8(leaf_key.serialize_der().into()),
        );
        let good_pin = crate::remote_tls::spki_pin(leaf.der()).unwrap();
        let other_key = KeyPair::generate().unwrap();
        let other = CertificateParams::new(vec!["x".into()])
            .unwrap()
            .self_signed(&other_key)
            .unwrap();
        let bad_pin = crate::remote_tls::spki_pin(other.der()).unwrap();

        let probe = |pins: Vec<String>| -> std::result::Result<u16, String> {
            let c = RemoteCache::new(RemoteCacheConfig {
                enabled: true,
                endpoint: format!("https://localhost:{port}"),
                signing_seed: Some("seed".into()),
                trusted_certs: vec![ca_pem.to_string_lossy().into_owned()],
                spki_pins: pins,
                timeout_secs: 10,
                ..Default::default()
            });
            assert!(c.is_enabled());
            let client = c.client.as_ref().unwrap();
            client
                .get(c.build_url("k"))
                .send()
                .map(|r| r.status().as_u16())
                .map_err(|e| format!("{e:?}"))
        };
        assert_eq!(
            probe(vec![]),
            Ok(404),
            "trustedCerts alone accepts the private CA"
        );
        assert_eq!(probe(vec![good_pin.clone()]), Ok(404), "matching pin");
        let err = probe(vec![bad_pin]).unwrap_err();
        assert!(
            err.contains("spkiPins") || err.contains("certificate"),
            "{err}"
        );

        // Without trustedCerts the private CA is not trusted at all.
        let c = RemoteCache::new(RemoteCacheConfig {
            enabled: true,
            endpoint: format!("https://localhost:{port}"),
            signing_seed: Some("seed".into()),
            spki_pins: vec![good_pin],
            timeout_secs: 10,
            ..Default::default()
        });
        assert!(
            c.client
                .as_ref()
                .unwrap()
                .get(c.build_url("k"))
                .send()
                .is_err()
        );
        // A configured but unreadable CA file disables the cache.
        let c = RemoteCache::new(RemoteCacheConfig {
            enabled: true,
            endpoint: format!("https://localhost:{port}"),
            signing_seed: Some("seed".into()),
            trusted_certs: vec![dir.join("missing.pem").to_string_lossy().into_owned()],
            ..Default::default()
        });
        assert!(!c.is_enabled());
        let _ = std::fs::remove_dir_all(&dir);
    }
}
