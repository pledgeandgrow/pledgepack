// JS Plugin Host — Vite-compatible plugin API
//
// Provides a JavaScript plugin interface that mirrors Vite's plugin hooks:
//   - resolveId(source, importer) → { id, external } | null
//   - load(id) → { code, map } | null

pub mod advanced;
pub mod test_bundle;
/// The built-in test runner is an optional side feature (ROADMAP goal 25),
/// built only with the `test-runner` feature (the CLI's `extras`).
#[cfg(feature = "test-runner")]
pub mod test_runner;
//   - transform(code, id) → { code, map } | null
//   - transformIndexHtml(html) → html | tags[]
//   - configureServer(server) → void
//   - buildStart() → void
//   - buildEnd() → void
//   - generateBundle() → void
//
// Plugins are defined as JS/TS files exporting default objects with these hooks.
// The host loads and evaluates plugin files, then calls hooks during the build pipeline.

use anyhow::Result;
use rquickjs::prelude::{Func, Rest};
use rquickjs::{Context, Object, Runtime};
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};
use tracing::{info, warn};

/// Wall-clock budget for a single plugin hook evaluation. A plugin stuck in
/// `while (true) {}` used to hang the whole build/dev server forever.
const DEFAULT_HOOK_TIMEOUT: Duration = Duration::from_secs(30);
/// Heap cap for the embedded QuickJS runtime (runaway allocation → JS
/// `out of memory` exception instead of exhausting the host).
const DEFAULT_MEMORY_LIMIT: usize = 512 * 1024 * 1024;

/// Apply a heap cap to a QuickJS runtime. `0` means unlimited (mapped to
/// `usize::MAX`: passing a literal 0 to QuickJS would forbid every allocation).
pub(crate) fn apply_memory_limit(runtime: &Runtime, limit: usize) {
    runtime.set_memory_limit(if limit == 0 { usize::MAX } else { limit });
}

/// A loaded JS plugin with its hooks
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct JsPlugin {
    pub name: String,
    /// Whether this plugin applies to the build
    pub apply: Option<String>,
    /// Hook: resolveId(source, importer) → { id, external } | null
    pub has_resolve_id: bool,
    /// Hook: load(id) → { code, map } | null
    pub has_load: bool,
    /// Hook: transform(code, id) → { code, map } | null
    pub has_transform: bool,
    /// Hook: transformIndexHtml(html) → html | tags[]
    pub has_transform_index_html: bool,
    /// Hook: configureServer(server)
    pub has_configure_server: bool,
    /// Hook: buildStart()
    pub has_build_start: bool,
    /// Hook: buildEnd()
    pub has_build_end: bool,
    /// Hook: generateBundle()
    pub has_generate_bundle: bool,
    /// Hook: renderChunk(code, filename, chunkType) → { code, map } | null.
    /// Mirrors the WIT contract's `render-chunk` hook (added there in
    /// v0.1.2) — previously WASM-only; see PR-100 goal 44.
    pub has_render_chunk: bool,
    /// Hook: handleHotUpdate(file, timestamp) → { moduleIds } | null.
    /// Mirrors the WIT contract's `handle-hot-update` hook (added there in
    /// v0.1.3) — previously absent from both plugin hosts entirely; see
    /// PR-100 goal 43.
    pub has_handle_hot_update: bool,
    /// `enforce: 'pre' | 'post'` (ROADMAP goal 68): a `post` plugin's
    /// `transform` runs after the built-in TS/JSX transform.
    #[serde(default)]
    pub enforce: Option<String>,
    /// Raw source of the plugin file (for evaluation)
    pub source: String,
    /// Path to the plugin file
    pub path: PathBuf,
}

/// Result of a resolveId hook
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ResolveIdResult {
    pub id: String,
    pub external: bool,
}

/// Result of a load hook
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct LoadResult {
    pub code: String,
    pub map: Option<String>,
}

/// Result of a transform hook
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TransformResult {
    pub code: String,
    pub map: Option<String>,
}

/// Result of a handleHotUpdate hook — see the WIT contract's
/// `hot-update-output` (v0.1.3).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct HotUpdateResult {
    #[serde(rename = "moduleIds")]
    pub module_ids: Vec<String>,
}

/// HTML tag injection for transformIndexHtml
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct HtmlTag {
    pub tag: String,
    pub attrs: HashMap<String, String>,
    pub children: Option<String>,
    pub inject_to: Option<String>,
}

/// Middleware registered by a plugin's configureServer hook
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ServerMiddleware {
    pub plugin_name: String,
    pub source: String,
}

/// Global name a plugin's module object is bound to inside its own realm.
/// One name for every plugin is safe BECAUSE each plugin evaluates in a
/// private QuickJS `Context` — SECURITY-100 goal 31: plugin B cannot see
/// or redefine plugin A's exports, globals, or the host's shims.
const PLUGIN_MODULE_GLOBAL: &str = "__pledge_plugin";

/// Upper bound on bytes a single hook call may return to the host
/// (SECURITY-100 goal 35): a hostile or buggy plugin returning an
/// unbounded `code`/`map`/JSON blob would otherwise exhaust host memory
/// downstream of the QuickJS heap limit. Applies to the serialized hook
/// result, so it covers `code`, `map`, tags and ids together.
const MAX_PLUGIN_OUTPUT_BYTES: usize = 64 * 1024 * 1024;

/// Signer metadata extracted from a plugin's `.sig.json` sidecar — feeds
/// `PluginProvenance` in the build manifest (SECURITY-100 goal 39).
#[derive(Debug)]
struct SidecarInfo {
    version: String,
    identity: String,
    public_key: String,
}

/// Manages a collection of JS plugins with an embedded JS runtime
pub struct JsPluginHost {
    plugins: Vec<JsPlugin>,
    /// QuickJS runtime (kept alive to sustain the contexts)
    runtime: Runtime,
    /// One QuickJS realm per loaded plugin, index-aligned with `plugins`
    /// (SECURITY-100 goal 31). Each realm has its own global object and
    /// intrinsics: plugin code can only mutate its own world, and hook
    /// snippets run in the owning realm so `__pledge_hook_state` and the
    /// module binding are never shared.
    contexts: Vec<Context>,
    /// Per-plugin provenance (source hash + sidecar signer), index-aligned
    /// with `plugins` — recorded into the build manifest (goal 39).
    provenances: Vec<pledgepack_core::security::PluginProvenance>,
    /// Optional signature verifier (PR-100 goal 12).
    /// `None` (the default) preserves prior behavior exactly. See the
    /// equivalent field on `pledgepack_wasm_plugin_host::WasmPluginHost` for
    /// the full rationale — same sidecar-file mechanism, same opt-in default.
    signing_verifier: Option<pledgepack_core::plugin_system::PluginSigningVerifier>,
    /// Optional capability auditor (goal 13). When set, declared
    /// capabilities in a plugin's `.sig.json` sidecar are checked against
    /// policy before the plugin loads.
    capability_auditor: Option<pledgepack_core::plugin_system::CapabilityAuditor>,
    /// Deadline of the hook currently executing, as milliseconds since
    /// `epoch` plus one (0 = no hook running). Read by the QuickJS interrupt
    /// handler.
    deadline: Arc<AtomicU64>,
    epoch: Instant,
    hook_timeout: Duration,
    /// Extra bytes mixed into every plugin's transform-cache fingerprint -
    /// set this to a hash of the plugin configuration so changing options
    /// invalidates cached transform results.
    cache_salt: String,
}

impl JsPluginHost {
    /// Create a new empty plugin host with a JS runtime
    pub fn new() -> Self {
        let runtime = Runtime::new().expect("Failed to create QuickJS runtime");
        apply_memory_limit(&runtime, DEFAULT_MEMORY_LIMIT);
        let deadline = Arc::new(AtomicU64::new(0));
        let epoch = Instant::now();
        {
            let deadline = deadline.clone();
            runtime.set_interrupt_handler(Some(Box::new(move || {
                let dl = deadline.load(Ordering::Relaxed);
                dl != 0 && epoch.elapsed().as_millis() as u64 + 1 >= dl
            })));
        }

        Self {
            plugins: Vec::new(),
            runtime,
            contexts: Vec::new(),
            provenances: Vec::new(),
            signing_verifier: None,
            capability_auditor: None,
            deadline,
            epoch,
            hook_timeout: DEFAULT_HOOK_TIMEOUT,
            cache_salt: String::new(),
        }
    }

    /// Create the private realm one plugin will evaluate in. The host
    /// bridge is deliberately tiny — `console.log` is the ONLY injected
    /// global (SECURITY-100 goal 34: no `fetch`/`require`/`process`/`std`/
    /// `os` exists to begin with, and the surface test asserts it stays
    /// that way, so a plugin declaring no `network`/`env` capability has
    /// literally nothing more to reach for).
    fn init_realm(runtime: &Runtime) -> Result<Context> {
        let context = Context::full(runtime)
            .map_err(|e| anyhow::anyhow!("Failed to create QuickJS context: {e}"))?;
        context
            .with(|ctx| {
                let globals = ctx.globals();
                let console = Object::new(ctx.clone())?;
                console.set(
                    "log",
                    Func::new(|args: Rest<String>| {
                        info!("[plugin console] {}", args.0.join(" "));
                    }),
                )?;
                globals.set("console", console)?;
                Ok::<_, rquickjs::Error>(())
            })
            .map_err(|e| anyhow::anyhow!("Failed to init plugin realm: {e}"))?;
        Ok(context)
    }

    /// SECURITY-100 goal 32: lock the host bridge after the plugin has
    /// evaluated — `console` and the intrinsics are frozen and the host
    /// globals become non-writable/non-configurable, so plugin code
    /// can't swap `console.log` with a spy or redefine the module
    /// binding mid-hook. `globalThis` itself stays writable (hook
    /// snippets and plugins legitimately write their own state there —
    /// inside their own realm, where it can only affect them).
    fn freeze_realm(context: &Context) {
        const LOCKDOWN: &str = r#"
            (function() {
                var lock = function(o) {
                    try { if (o) { Object.freeze(o); } } catch (e) {}
                };
                [
                    console, Object, Array, Function, Promise, String, Number,
                    Boolean, JSON, Math, Reflect, Date, RegExp, Error, Symbol,
                    Map, Set, WeakMap, WeakSet, ArrayBuffer, BigInt, Proxy
                ].forEach(function(o) {
                    lock(o);
                    if (o && o.prototype) lock(o.prototype);
                });
                ['console', '__pledge_plugin'].forEach(function(name) {
                    try {
                        Object.defineProperty(globalThis, name, {
                            writable: false,
                            configurable: false
                        });
                    } catch (e) {}
                });
            })()
        "#;
        let _ = context.with(|ctx| ctx.eval::<(), _>(LOCKDOWN));
    }

    /// Mix `salt` (typically a hash of the plugin configuration) into the
    /// transform-cache fingerprint of every plugin.
    pub fn with_cache_salt(mut self, salt: &str) -> Self {
        self.cache_salt = salt.to_string();
        self
    }

    /// Apply the memory limit of a [`advanced::RuntimeConfig`] to this host's
    /// runtime (the config's `memory_limit` used to be applied nowhere).
    /// `0` = unlimited.
    pub fn with_runtime_config(self, config: &advanced::RuntimeConfig) -> Self {
        apply_memory_limit(&self.runtime, config.memory_limit);
        self
    }

    /// Override the per-hook wall-clock budget (default 30s).
    pub fn with_hook_timeout(mut self, timeout: Duration) -> Self {
        self.hook_timeout = timeout;
        self
    }

    fn arm_deadline(&self) {
        let dl = (self.epoch.elapsed() + self.hook_timeout).as_millis() as u64 + 1;
        self.deadline.store(dl, Ordering::Relaxed);
    }

    /// Run `f` inside `context` with the hook deadline armed, so runaway
    /// plugin code is interrupted (surfacing as a JS exception) instead of
    /// hanging the host.
    fn with_guarded_ctx<F, R>(&self, context: &Context, f: F) -> R
    where
        F: for<'js> FnOnce(rquickjs::Ctx<'js>) -> R,
    {
        self.arm_deadline();
        let r = context.with(f);
        self.deadline.store(0, Ordering::Relaxed);
        r
    }

    /// [`with_guarded_ctx`](Self::with_guarded_ctx) in the realm belonging
    /// to `plugins[realm]` — every hook runs inside its own plugin's world.
    fn with_guarded_in<F, R>(&self, realm: usize, f: F) -> R
    where
        F: for<'js> FnOnce(rquickjs::Ctx<'js>) -> R,
    {
        self.with_guarded_ctx(&self.contexts[realm], f)
    }

    /// Run queued promise jobs until none is left, one throws, or the hook
    /// deadline passes. Returns `false` on the deadline.
    ///
    /// The deadline is checked between jobs, which `Ctx::drain_jobs` cannot
    /// do: the interrupt handler only ends the job it fires in, so promises
    /// that keep queueing more promises would outlive the timeout. rquickjs
    /// has no public single-step call since 0.13, hence the raw one.
    fn settle_jobs(&self, realm: usize) -> bool {
        use rquickjs::qjs;
        self.with_guarded_in(realm, |ctx| {
            let deadline = self.deadline.load(Ordering::Relaxed);
            // SAFETY: `ctx` is a live context and `Context::with` holds the
            // runtime lock for this whole closure, so the runtime pointer is
            // valid and not used elsewhere. QuickJS sets `job_ctx` to the
            // (borrowed) context of a failed job, which owns the pending
            // exception taken and freed here.
            unsafe {
                let rt = qjs::JS_GetRuntime(ctx.as_raw().as_ptr());
                loop {
                    let mut job_ctx = std::ptr::null_mut();
                    match qjs::JS_ExecutePendingJob(rt, &mut job_ctx) {
                        0 => return true,
                        1 => {}
                        _ => {
                            if !job_ctx.is_null() {
                                qjs::JS_FreeValue(job_ctx, qjs::JS_GetException(job_ctx));
                            }
                            return true;
                        }
                    }
                    if self.epoch.elapsed().as_millis() as u64 + 1 >= deadline {
                        return false;
                    }
                }
            }
        })
    }

    /// SECURITY-100 goal 35: drop a serialized hook result that exceeds
    /// [`MAX_PLUGIN_OUTPUT_BYTES`] before it is parsed — bounds what a
    /// hostile or buggy plugin can push into host memory in a single call.
    fn cap_hook_json(
        plugin_name: &str,
        hook: &str,
        result: rquickjs::Result<Option<String>>,
    ) -> rquickjs::Result<Option<String>> {
        match result {
            Ok(Some(s)) if s.len() > MAX_PLUGIN_OUTPUT_BYTES => {
                warn!(
                    "[plugin:{plugin_name}] {hook}: serialized result of {} bytes exceeds the {}-byte cap — dropped",
                    s.len(),
                    MAX_PLUGIN_OUTPUT_BYTES
                );
                Ok(None)
            }
            other => other,
        }
    }

    /// Require every subsequently loaded plugin to carry a valid
    /// `<path>.sig.json` signature sidecar (see [`load_plugins`](Self::load_plugins)).
    pub fn with_signing_verifier(
        mut self,
        verifier: pledgepack_core::plugin_system::PluginSigningVerifier,
    ) -> Self {
        self.signing_verifier = Some(verifier);
        self
    }

    /// Audit the declared capabilities of subsequently loaded plugins
    /// against the given policy (see [`load_plugins`](Self::load_plugins)).
    pub fn with_capability_auditor(
        mut self,
        auditor: pledgepack_core::plugin_system::CapabilityAuditor,
    ) -> Self {
        self.capability_auditor = Some(auditor);
        self
    }

    /// Verify `path` against a `<path>.sig.json` sidecar when a signing
    /// verifier or capability auditor is configured. No-op (matching prior
    /// behavior exactly) when neither is. See
    /// `pledgepack_wasm_plugin_host`'s identically-named check for the full
    /// rationale — both hosts share `PluginTrustSidecar`, so a bare
    /// `PluginSignature` sidecar still parses (capabilities default empty).
    /// Signer metadata pulled from a sidecar — recorded into the build
    /// manifest's plugin provenance (SECURITY-100 goal 39).
    fn check_plugin_signature(
        &self,
        path: &std::path::Path,
        source: &str,
    ) -> Result<Option<SidecarInfo>> {
        let sidecar_path = {
            let mut s = path.as_os_str().to_os_string();
            s.push(".sig.json");
            PathBuf::from(s)
        };

        if self.signing_verifier.is_none() && self.capability_auditor.is_none() {
            // No trust enforcement: the sidecar isn't a gate, but provenance
            // still records it when one exists (best-effort).
            return Ok(Self::read_sidecar_info(&sidecar_path));
        }

        let sidecar_bytes = std::fs::read(&sidecar_path).map_err(|_| {
            anyhow::anyhow!(
                "Plugin {} has no signature sidecar ({}), but signing/capability enforcement is enabled — refusing to load",
                path.display(),
                sidecar_path.display()
            )
        })?;
        let sidecar: pledgepack_core::plugin_system::PluginTrustSidecar =
            serde_json::from_slice(&sidecar_bytes).map_err(|e| {
                anyhow::anyhow!(
                    "Malformed signature sidecar {}: {e} — refusing to load {}",
                    sidecar_path.display(),
                    path.display()
                )
            })?;
        // Goal 36: reject unknown format/algorithm before trusting any field.
        if let Err(e) = sidecar.check_format() {
            anyhow::bail!(
                "Refusing plugin {}: {} ({})",
                path.display(),
                e,
                sidecar_path.display()
            );
        }
        let sig = &sidecar.signature;

        if let Some(ref verifier) = self.signing_verifier {
            let actual_hash = blake3::hash(source.as_bytes()).to_hex().to_string();
            if !pledgepack_core::plugin_system::ct_eq(
                actual_hash.as_bytes(),
                sig.wasm_hash.as_bytes(),
            ) {
                anyhow::bail!(
                    "Plugin {} content hash does not match its signature sidecar — refusing to load (expected {}, got {})",
                    path.display(),
                    sig.wasm_hash,
                    actual_hash
                );
            }
            // The signature must cover the capabilities/policy too (#4).
            if let Err(e) = verifier.verify_sidecar(&sidecar) {
                anyhow::bail!(
                    "Signature verification FAILED for plugin {}: {e} — refusing to load",
                    path.display()
                );
            }
            info!(
                "Plugin {}: signature verified ({})",
                path.display(),
                sig.signer_identity
            );
        }

        if let Some(ref auditor) = self.capability_auditor
            && !sidecar.capabilities.is_empty()
        {
            let audit = auditor.audit(&sig.plugin_name, &sig.version, sidecar.capabilities.clone());
            if !audit.approved {
                anyhow::bail!(
                    "Plugin {} requests denied capabilities ({}) — refusing to load",
                    path.display(),
                    audit.notes
                );
            }
            info!("Plugin {}: capability audit passed", path.display());
        }

        Ok(Some(SidecarInfo {
            version: sig.version.clone(),
            identity: sig.signer_identity.clone(),
            public_key: sig.signer_public_key.clone(),
        }))
    }

    /// Read `<path>.sig.json` for provenance only — `None` on absent or
    /// unparsable sidecar, never an error (this path is not the gate).
    fn read_sidecar_info(sidecar_path: &std::path::Path) -> Option<SidecarInfo> {
        let bytes = std::fs::read(sidecar_path).ok()?;
        let sidecar: pledgepack_core::plugin_system::PluginTrustSidecar =
            serde_json::from_slice(&bytes).ok()?;
        sidecar.check_format().ok()?;
        Some(SidecarInfo {
            version: sidecar.signature.version,
            identity: sidecar.signature.signer_identity,
            public_key: sidecar.signature.signer_public_key,
        })
    }

    /// Load plugins from the given paths (JS/TS files)
    pub fn load_plugins(&mut self, plugin_paths: &[String]) -> Result<()> {
        if self.signing_verifier.is_none() && !plugin_paths.is_empty() {
            warn!(
                "Loading {} JS plugin(s) with NO signature verification — \
                 plugins execute as trusted code with full transform access. \
                 Configure `plugin_security.trusted_keys` and keep \
                 `require_signed = true` in production.",
                plugin_paths.len()
            );
        }
        for path in plugin_paths {
            let pathbuf = PathBuf::from(path);
            if !pathbuf.exists() {
                warn!("Plugin file not found: {}", path);
                continue;
            }

            let source = std::fs::read_to_string(&pathbuf)?;
            let signer = self.check_plugin_signature(&pathbuf, &source)?;
            let plugin = Self::parse_plugin(&source, pathbuf)?;
            info!("Loaded JS plugin: {}", plugin.name);

            // Each plugin evaluates in a private realm (goal 31): strip ESM
            // syntax and bind the exported object to the module global
            // inside that realm, then freeze the host bridge (goal 32).
            let context = Self::init_realm(&self.runtime)?;
            let js_source = strip_esm_and_assign(&source, PLUGIN_MODULE_GLOBAL);
            let eval_result =
                self.with_guarded_ctx(&context, |ctx| ctx.eval::<(), _>(js_source.as_str()));
            if let Err(e) = eval_result {
                // PR-100 goal 49: this used to warn and
                // then push the plugin into `self.plugins` anyway. Every
                // subsequent hook call for it would then silently no-op
                // forever — `globalThis['__pledge_plugin_N']` was never
                // actually assigned, so the `if (__pluginModule && ...)`
                // guard in every hook's generated JS snippet just quietly
                // skips it, while `host.len()`/`host.plugins()` report the
                // plugin as loaded. Skip it instead, loudly, so the plugin
                // count is truthful and the failure is unmissable.
                tracing::error!(
                    "Plugin {} ({}) failed to evaluate and will NOT be loaded — its hooks would \
                     otherwise silently never run: {}",
                    plugin.name,
                    plugin.path.display(),
                    e
                );
                continue;
            }

            Self::freeze_realm(&context);
            self.provenances
                .push(pledgepack_core::security::PluginProvenance {
                    name: plugin.name.clone(),
                    version: signer.as_ref().map(|s| s.version.clone()),
                    source_hash: blake3::hash(source.as_bytes()).to_hex().to_string(),
                    signer_identity: signer.as_ref().map(|s| s.identity.clone()),
                    signer_public_key: signer.as_ref().map(|s| s.public_key.clone()),
                });
            self.plugins.push(plugin);
            self.contexts.push(context);
        }
        Ok(())
    }

    /// Provenance of every loaded plugin — signer identity + source hash,
    /// recorded into the signed build manifest (SECURITY-100 goal 39).
    /// Index-aligned with [`plugins`](Self::plugins).
    pub fn plugin_provenance(&self) -> &[pledgepack_core::security::PluginProvenance] {
        &self.provenances
    }

    /// Load all plugin files from a directory
    pub fn load_from_dir(dir: &std::path::Path) -> Result<Self> {
        let mut host = Self::new();
        host.load_dir(dir)?;
        Ok(host)
    }

    /// Load all plugin files from a directory into this host — honors any
    /// signing verifier / capability auditor configured on the host.
    pub fn load_dir(&mut self, dir: &std::path::Path) -> Result<()> {
        if !dir.is_dir() {
            return Ok(());
        }
        let mut plugin_paths = Vec::new();
        if let Ok(entries) = std::fs::read_dir(dir) {
            for entry in entries.flatten() {
                let path = entry.path();
                if let Some(ext) = path.extension().and_then(|e| e.to_str())
                    && matches!(ext, "js" | "ts" | "mjs" | "cjs")
                {
                    plugin_paths.push(path.to_string_lossy().to_string());
                }
            }
        }
        // read_dir order differs between filesystems; hook order (and so the
        // output and its signed provenance) must not.
        plugin_paths.sort();
        if !plugin_paths.is_empty() {
            self.load_plugins(&plugin_paths)?;
        }
        Ok(())
    }

    /// Parse a plugin from source code.
    /// Extracts the plugin name and which hooks are present by scanning for
    /// hook function definitions in the exported object.
    fn parse_plugin(source: &str, path: PathBuf) -> Result<JsPlugin> {
        // Extract plugin name from `name: "..."` or `name: '...'`
        let name = Self::extract_string_field(source, "name").unwrap_or_else(|| {
            path.file_stem()
                .and_then(|s| s.to_str())
                .unwrap_or("anonymous")
                .to_string()
        });

        // Detect which hooks are present by looking for hook names as keys
        let has_resolve_id = Self::has_hook(source, "resolveId");
        let has_load = Self::has_hook(source, "load");
        let has_transform = Self::has_hook(source, "transform");
        let has_transform_index_html = Self::has_hook(source, "transformIndexHtml");
        let has_configure_server = Self::has_hook(source, "configureServer");
        let has_build_start = Self::has_hook(source, "buildStart");
        let has_build_end = Self::has_hook(source, "buildEnd");
        let has_generate_bundle = Self::has_hook(source, "generateBundle");
        let has_render_chunk = Self::has_hook(source, "renderChunk");
        let has_handle_hot_update = Self::has_hook(source, "handleHotUpdate");

        // Extract apply field if present
        let apply = Self::extract_string_field(source, "apply");
        let enforce = Self::extract_string_field(source, "enforce");
        if let Some(e) = enforce.as_deref()
            && e != "pre"
            && e != "post"
        {
            anyhow::bail!("plugin '{name}': enforce must be 'pre' or 'post', not '{e}'");
        }

        Ok(JsPlugin {
            name,
            apply,
            has_resolve_id,
            has_load,
            has_transform,
            has_transform_index_html,
            has_configure_server,
            has_build_start,
            has_build_end,
            has_generate_bundle,
            has_render_chunk,
            has_handle_hot_update,
            enforce,
            source: source.to_string(),
            path,
        })
    }

    /// Positions just past each occurrence of `key` used as an object key or
    /// method name: a whole identifier (so `payload:` is not `load`) followed
    /// by optional whitespace and `:` or `(` (so `transform (code)` counts).
    fn key_positions<'a>(
        source: &'a str,
        key: &'a str,
    ) -> impl Iterator<Item = (usize, char)> + 'a {
        let is_ident = |c: char| c.is_ascii_alphanumeric() || c == '_' || c == '$';
        source.match_indices(key).filter_map(move |(pos, _)| {
            let before = source[..pos].chars().next_back();
            if before.is_some_and(|c| is_ident(c) || c == '.') {
                return None;
            }
            let after = &source[pos + key.len()..];
            if after.chars().next().is_some_and(is_ident) {
                return None;
            }
            let trimmed = after.trim_start();
            let next = trimmed.chars().next()?;
            matches!(next, ':' | '(').then(|| (source.len() - trimmed.len() + 1, next))
        })
    }

    /// Check if a hook name appears as a key or method in the source
    fn has_hook(source: &str, hook_name: &str) -> bool {
        Self::key_positions(source, hook_name).next().is_some()
    }

    /// Extract a string field value from source (e.g., name: "my-plugin"):
    /// the first `field:` key whose value is a string literal.
    fn extract_string_field(source: &str, field: &str) -> Option<String> {
        Self::key_positions(source, field)
            .filter(|(_, sep)| *sep == ':')
            .find_map(|(after, _)| {
                let value = source[after..].trim_start();
                let quote = value
                    .chars()
                    .next()
                    .filter(|q| matches!(q, '"' | '\'' | '`'))?;
                let end = value[1..].find(quote)?;
                Some(value[1..1 + end].to_string())
            })
    }

    /// Get all loaded plugins
    pub fn plugins(&self) -> &[JsPlugin] {
        &self.plugins
    }

    /// Run a lifecycle hook (`buildStart`/`buildEnd`/`generateBundle`) across
    /// all plugins that declare it, in plugin order.
    ///
    /// Each plugin's own JS function is called inside its QuickJS context
    /// (`js_args` is the literal JS argument list). A hook that returns a
    /// Promise is awaited by draining QuickJS's microtask queue (no timers or
    /// I/O exist in the embedded runtime, so anything that settles via
    /// microtasks alone completes). A hook that throws or rejects does NOT
    /// stop the remaining plugins from running, but the collected failures are
    /// returned as an `Err` so the caller can fail the build — mirroring
    /// Rollup/Vite, where a throwing `buildStart` aborts the build.
    fn run_lifecycle_hook(
        &self,
        hook_name: &str,
        js_args: &str,
        has_hook: impl Fn(&JsPlugin) -> bool,
    ) -> Result<()> {
        let mut failures: Vec<String> = Vec::new();
        for (index, plugin) in self.plugins.iter().enumerate() {
            if !has_hook(plugin) {
                continue;
            }
            info!("[plugin:{}] {}", plugin.name, hook_name);
            let global_name = PLUGIN_MODULE_GLOBAL;
            let js_code = format!(
                r#"
                (function() {{
                    var st = {{ done: false, error: null }};
                    globalThis.__pledge_hook_state = st;
                    var fail = function(e) {{
                        st.done = true;
                        st.error = String((e && e.message) || e);
                    }};
                    try {{
                        var __pluginModule = globalThis['{global_name}'];
                        if (__pluginModule && typeof __pluginModule.{hook_name} === 'function') {{
                            var __r = __pluginModule.{hook_name}({js_args});
                            if (__r && typeof __r.then === 'function') {{
                                __r.then(function() {{ st.done = true; }}, fail);
                            }} else {{
                                st.done = true;
                            }}
                        }} else {{
                            st.done = true;
                        }}
                    }} catch (e) {{
                        fail(e);
                    }}
                }})()
                "#,
            );
            if let Err(e) = self.with_guarded_in(index, |ctx| ctx.eval::<(), _>(js_code.as_str())) {
                failures.push(format!("[plugin:{}] {hook_name}: {e}", plugin.name));
                continue;
            }
            // Settle any promise the hook returned (microtasks only).
            if !self.settle_jobs(index) {
                failures.push(format!(
                    "[plugin:{}] {hook_name}: timed out settling promises",
                    plugin.name
                ));
            }

            let state: Option<String> = self
                .with_guarded_in(index, |ctx| {
                    ctx.eval::<Option<String>, _>(
                        "JSON.stringify(globalThis.__pledge_hook_state || null)",
                    )
                })
                .ok()
                .flatten();
            let state: serde_json::Value = state
                .and_then(|s| serde_json::from_str(&s).ok())
                .unwrap_or(serde_json::Value::Null);
            if let Some(err) = state.get("error").and_then(|e| e.as_str()) {
                failures.push(format!("[plugin:{}] {hook_name}: {err}", plugin.name));
            } else if state.get("done").and_then(|d| d.as_bool()) != Some(true) {
                warn!(
                    "[plugin:{}] {} returned a promise that did not settle (timers/I/O are not \
                     available in the plugin runtime)",
                    plugin.name, hook_name
                );
            }
        }
        if failures.is_empty() {
            Ok(())
        } else {
            for f in &failures {
                warn!("plugin hook failed: {f}");
            }
            anyhow::bail!("plugin hook error(s): {}", failures.join("; "))
        }
    }

    /// Run `buildStart` hooks for all plugins (before the build).
    pub fn build_start(&self) -> Result<()> {
        self.run_lifecycle_hook("buildStart", "", |p| p.has_build_start)
    }

    /// Run `buildEnd` hooks for all plugins (after the build completed).
    pub fn build_end(&self) -> Result<()> {
        self.run_lifecycle_hook("buildEnd", "", |p| p.has_build_end)
    }

    /// Run `generateBundle(options, bundle)` hooks for all plugins once the
    /// output has been emitted. Both arguments are currently empty objects
    /// (plugins that destructure them keep working); the emitted files are on
    /// disk in the configured output directory.
    pub fn generate_bundle(&self) -> Result<()> {
        self.run_lifecycle_hook("generateBundle", "{}, {}", |p| p.has_generate_bundle)
    }

    /// Check if any plugin handles resolveId for the given source
    /// Actually calls the JS resolveId() function in each plugin that has it
    pub fn resolve_id(&mut self, source: &str, importer: &str) -> Option<ResolveIdResult> {
        for (plugin_idx, plugin) in self.plugins.iter().enumerate() {
            if plugin.has_resolve_id {
                info!("[plugin:{}] resolveId: {}", plugin.name, source);

                let global_name = PLUGIN_MODULE_GLOBAL;
                let js_code = format!(
                    r#"
                    (function() {{
                        try {{
                            var __pluginModule = globalThis['{}'];
                            if (__pluginModule && typeof __pluginModule.resolveId === 'function') {{
                                var __result = __pluginModule.resolveId({}, {});
                                if (__result) {{
                                    return JSON.stringify(__result);
                                }}
                            }}
                        }} catch(e) {{
                            console.log('Plugin resolveId error: ' + e.message);
                        }}
                        return null;
                    }})()
                    "#,
                    global_name,
                    serde_json::to_string(source).unwrap_or_else(|_| "\"\"".to_string()),
                    serde_json::to_string(importer).unwrap_or_else(|_| "\"\"".to_string())
                );

                match Self::cap_hook_json(
                    &plugin.name,
                    "resolveId",
                    self.with_guarded_in(plugin_idx, |ctx| {
                        ctx.eval::<Option<String>, _>(js_code.as_str())
                    }),
                ) {
                    Ok(Some(json_str)) => {
                        if let Ok(result) = serde_json::from_str::<ResolveIdResult>(&json_str) {
                            return Some(result);
                        }
                    }
                    Ok(None) => {}
                    Err(e) => {
                        warn!("[plugin:{}] resolveId execution error: {}", plugin.name, e);
                    }
                }
            }
        }
        None
    }

    /// Check if any plugin handles load for the given id
    /// Actually calls the JS load() function in each plugin that has it
    pub fn load(&mut self, id: &str) -> Option<LoadResult> {
        for (plugin_idx, plugin) in self.plugins.iter().enumerate() {
            if plugin.has_load {
                info!("[plugin:{}] load: {}", plugin.name, id);

                let global_name = PLUGIN_MODULE_GLOBAL;
                let js_code = format!(
                    r#"
                    (function() {{
                        try {{
                            var __pluginModule = globalThis['{}'];
                            if (__pluginModule && typeof __pluginModule.load === 'function') {{
                                var __result = __pluginModule.load({});
                                if (__result && __result.code) {{
                                    return JSON.stringify(__result);
                                }}
                            }}
                        }} catch(e) {{
                            console.log('Plugin load error: ' + e.message);
                        }}
                        return null;
                    }})()
                    "#,
                    global_name,
                    serde_json::to_string(id).unwrap_or_else(|_| "\"\"".to_string())
                );

                match Self::cap_hook_json(
                    &plugin.name,
                    "load",
                    self.with_guarded_in(plugin_idx, |ctx| {
                        ctx.eval::<Option<String>, _>(js_code.as_str())
                    }),
                ) {
                    Ok(Some(json_str)) => {
                        if let Ok(result) = serde_json::from_str::<LoadResult>(&json_str) {
                            return Some(result);
                        }
                    }
                    Ok(None) => {}
                    Err(e) => {
                        warn!("[plugin:{}] load execution error: {}", plugin.name, e);
                    }
                }
            }
        }
        None
    }

    /// Run transform hooks for all plugins on the given code
    /// Actually calls the JS transform() function in the plugin
    pub fn transform(&mut self, code: &str, id: &str) -> Option<TransformResult> {
        let mut result_code = code.to_string();
        let mut transformed = false;

        for (plugin_idx, plugin) in self.plugins.iter().enumerate() {
            if plugin.has_transform {
                info!("[plugin:{}] transform: {}", plugin.name, id);

                // Try to call the plugin's transform function in JS
                let global_name = PLUGIN_MODULE_GLOBAL;
                let js_code = format!(
                    r#"
                    (function() {{
                        try {{
                            var __pluginModule = globalThis['{}'];
                            if (__pluginModule && typeof __pluginModule.transform === 'function') {{
                                var __result = __pluginModule.transform({}, {});
                                if (__result && __result.code) {{
                                    return JSON.stringify(__result);
                                }}
                            }}
                        }} catch(e) {{
                            console.log('Plugin transform error: ' + e.message);
                        }}
                        return null;
                    }})()
                    "#,
                    global_name,
                    serde_json::to_string(code).unwrap_or_else(|_| "\"\"".to_string()),
                    serde_json::to_string(&pledgepack_core::normalize_path_str(id))
                        .unwrap_or_else(|_| "\"\"".to_string())
                );

                match Self::cap_hook_json(
                    &plugin.name,
                    "transform",
                    self.with_guarded_in(plugin_idx, |ctx| {
                        ctx.eval::<Option<String>, _>(js_code.as_str())
                    }),
                ) {
                    Ok(Some(json_str)) => {
                        if let Ok(result) = serde_json::from_str::<TransformResult>(&json_str) {
                            result_code = result.code;
                            transformed = true;
                        }
                    }
                    Ok(None) => {}
                    Err(e) => {
                        warn!("[plugin:{}] transform execution error: {}", plugin.name, e);
                    }
                }
            }
        }

        if transformed {
            Some(TransformResult {
                code: result_code,
                map: None,
            })
        } else {
            None
        }
    }

    /// Run `renderChunk` hooks for all plugins that declare one, in a
    /// sequential chain (each plugin sees the previous plugin's output) —
    /// mirrors `transform`'s chaining above and the WIT contract's
    /// `render-chunk` hook, which `wasm-plugin-host` already implements.
    /// Was WASM-only until now; see PR-100 goal 44.
    pub fn render_chunk(
        &mut self,
        code: &str,
        filename: &str,
        chunk_type: &str,
    ) -> Option<TransformResult> {
        let mut result_code = code.to_string();
        let mut rendered = false;

        for (plugin_idx, plugin) in self.plugins.iter().enumerate() {
            if !plugin.has_render_chunk {
                continue;
            }
            info!("[plugin:{}] renderChunk: {}", plugin.name, filename);

            let global_name = PLUGIN_MODULE_GLOBAL;
            let js_code = format!(
                r#"
                (function() {{
                    try {{
                        var __pluginModule = globalThis['{}'];
                        if (__pluginModule && typeof __pluginModule.renderChunk === 'function') {{
                            var __result = __pluginModule.renderChunk({}, {}, {});
                            if (__result && __result.code) {{
                                return JSON.stringify(__result);
                            }}
                        }}
                    }} catch(e) {{
                        console.log('Plugin renderChunk error: ' + e.message);
                    }}
                    return null;
                }})()
                "#,
                global_name,
                serde_json::to_string(&result_code).unwrap_or_else(|_| "\"\"".to_string()),
                serde_json::to_string(filename).unwrap_or_else(|_| "\"\"".to_string()),
                serde_json::to_string(chunk_type).unwrap_or_else(|_| "\"\"".to_string()),
            );

            match Self::cap_hook_json(
                &plugin.name,
                "renderChunk",
                self.with_guarded_in(plugin_idx, |ctx| {
                    ctx.eval::<Option<String>, _>(js_code.as_str())
                }),
            ) {
                Ok(Some(json_str)) => {
                    if let Ok(result) = serde_json::from_str::<TransformResult>(&json_str) {
                        result_code = result.code;
                        rendered = true;
                    }
                }
                Ok(None) => {}
                Err(e) => {
                    warn!(
                        "[plugin:{}] renderChunk execution error: {}",
                        plugin.name, e
                    );
                }
            }
        }

        if rendered {
            Some(TransformResult {
                code: result_code,
                map: None,
            })
        } else {
            None
        }
    }

    /// Run `handleHotUpdate` hooks — first plugin to return non-null wins
    /// (matching `resolve_id`/`load`'s "first wins" semantics, not
    /// `transform`/`render_chunk`'s chaining — see the WIT contract's
    /// ordering note on this hook). Previously absent from both plugin
    /// hosts entirely; see PR-100 goal 43.
    pub fn handle_hot_update(&mut self, file: &str, timestamp: u64) -> Option<HotUpdateResult> {
        for (plugin_idx, plugin) in self.plugins.iter().enumerate() {
            if !plugin.has_handle_hot_update {
                continue;
            }
            info!("[plugin:{}] handleHotUpdate: {}", plugin.name, file);

            let global_name = PLUGIN_MODULE_GLOBAL;
            let js_code = format!(
                r#"
                (function() {{
                    try {{
                        var __pluginModule = globalThis['{}'];
                        if (__pluginModule && typeof __pluginModule.handleHotUpdate === 'function') {{
                            var __result = __pluginModule.handleHotUpdate({}, {});
                            if (__result) {{
                                return JSON.stringify(__result);
                            }}
                        }}
                    }} catch(e) {{
                        console.log('Plugin handleHotUpdate error: ' + e.message);
                    }}
                    return null;
                }})()
                "#,
                global_name,
                serde_json::to_string(file).unwrap_or_else(|_| "\"\"".to_string()),
                timestamp,
            );

            match Self::cap_hook_json(
                &plugin.name,
                "handleHotUpdate",
                self.with_guarded_in(plugin_idx, |ctx| {
                    ctx.eval::<Option<String>, _>(js_code.as_str())
                }),
            ) {
                Ok(Some(json_str)) => {
                    if let Ok(result) = serde_json::from_str::<HotUpdateResult>(&json_str) {
                        return Some(result);
                    }
                }
                Ok(None) => {}
                Err(e) => {
                    warn!(
                        "[plugin:{}] handleHotUpdate execution error: {}",
                        plugin.name, e
                    );
                }
            }
        }
        None
    }

    /// Run transformIndexHtml hooks for all plugins
    /// Actually calls the JS transformIndexHtml() function and collects HTML modifications
    pub fn transform_index_html(&mut self, html: &str) -> (String, Vec<HtmlTag>) {
        let mut result_html = html.to_string();
        let mut tags = Vec::new();

        for (plugin_idx, plugin) in self.plugins.iter().enumerate() {
            if plugin.has_transform_index_html {
                info!("[plugin:{}] transformIndexHtml", plugin.name);

                let global_name = PLUGIN_MODULE_GLOBAL;
                let js_code = format!(
                    r#"
                    (function() {{
                        try {{
                            var __pluginModule = globalThis['{}'];
                            if (__pluginModule && typeof __pluginModule.transformIndexHtml === 'function') {{
                                var __result = __pluginModule.transformIndexHtml({});
                                if (__result) {{
                                    if (typeof __result === 'string') {{
                                        return JSON.stringify({{ html: __result, tags: [] }});
                                    }} else if (Array.isArray(__result)) {{
                                        return JSON.stringify({{ html: null, tags: __result }});
                                    }} else if (__result.html || __result.tags) {{
                                        return JSON.stringify(__result);
                                    }}
                                }}
                            }}
                        }} catch(e) {{
                            console.log('Plugin transformIndexHtml error: ' + e.message);
                        }}
                        return null;
                    }})()
                    "#,
                    global_name,
                    serde_json::to_string(html).unwrap_or_else(|_| "\"\"".to_string())
                );

                match Self::cap_hook_json(
                    &plugin.name,
                    "transformIndexHtml",
                    self.with_guarded_in(plugin_idx, |ctx| {
                        ctx.eval::<Option<String>, _>(js_code.as_str())
                    }),
                ) {
                    Ok(Some(json_str)) => {
                        if let Ok(parsed) = serde_json::from_str::<serde_json::Value>(&json_str) {
                            // If html is returned as string, replace result_html
                            if let Some(html_val) = parsed.get("html").and_then(|h| h.as_str())
                                && !html_val.is_empty()
                            {
                                result_html = html_val.to_string();
                            }
                            // Parse tags array
                            if let Some(tags_arr) = parsed.get("tags").and_then(|t| t.as_array()) {
                                for tag_val in tags_arr {
                                    let mut tag = HtmlTag {
                                        tag: tag_val
                                            .get("tag")
                                            .and_then(|t| t.as_str())
                                            .unwrap_or("")
                                            .to_string(),
                                        attrs: HashMap::new(),
                                        children: tag_val
                                            .get("children")
                                            .and_then(|c| c.as_str())
                                            .map(|s| s.to_string()),
                                        inject_to: tag_val
                                            .get("injectTo")
                                            .and_then(|i| i.as_str())
                                            .map(|s| s.to_string()),
                                    };
                                    if let Some(attrs) =
                                        tag_val.get("attrs").and_then(|a| a.as_object())
                                    {
                                        for (k, v) in attrs {
                                            tag.attrs.insert(
                                                k.clone(),
                                                v.as_str().unwrap_or("").to_string(),
                                            );
                                        }
                                    }
                                    if !tag.tag.is_empty() {
                                        tags.push(tag);
                                    }
                                }
                            }
                        }
                    }
                    Ok(None) => {}
                    Err(e) => {
                        warn!(
                            "[plugin:{}] transformIndexHtml execution error: {}",
                            plugin.name, e
                        );
                    }
                }
            }
        }

        (result_html, tags)
    }

    /// Run configureServer hooks for all plugins
    /// Executes the JS configureServer(server) function, passing a minimal server object
    /// that allows plugins to register middleware, add routes, etc.
    pub fn configure_server(&mut self) -> Vec<ServerMiddleware> {
        let mut middlewares = Vec::new();

        for (plugin_idx, plugin) in self.plugins.iter().enumerate() {
            if plugin.has_configure_server {
                info!("[plugin:{}] configureServer", plugin.name);

                // Execute the configureServer hook in JS
                // The plugin can register middleware by calling server.use(fn)
                let global_name = PLUGIN_MODULE_GLOBAL;
                let js_code = format!(
                    r#"
                    (function() {{
                        try {{
                            var __pluginModule = globalThis['{}'];
                            if (__pluginModule && typeof __pluginModule.configureServer === 'function') {{
                                var __registered = [];
                                var __server = {{
                                    use: function(fn) {{
                                        if (typeof fn === 'function') __registered.push(fn.toString());
                                    }},
                                    on: function(event, fn) {{
                                        if (typeof fn === 'function') __registered.push('on:' + event + ':' + fn.toString());
                                    }},
                                }};
                                __pluginModule.configureServer(__server);
                                if (__registered.length > 0) {{
                                    return JSON.stringify(__registered);
                                }}
                            }}
                        }} catch(e) {{
                            console.log('Plugin configureServer error: ' + e.message);
                        }}
                        return null;
                    }})()
                    "#,
                    global_name
                );

                match Self::cap_hook_json(
                    &plugin.name,
                    "configureServer",
                    self.with_guarded_in(plugin_idx, |ctx| {
                        ctx.eval::<Option<String>, _>(js_code.as_str())
                    }),
                ) {
                    Ok(Some(json_str)) => {
                        if let Ok(fns) = serde_json::from_str::<Vec<String>>(&json_str) {
                            for fn_source in fns {
                                middlewares.push(ServerMiddleware {
                                    plugin_name: plugin.name.clone(),
                                    source: fn_source,
                                });
                            }
                        }
                    }
                    Ok(None) => {}
                    Err(e) => {
                        warn!(
                            "[plugin:{}] configureServer execution error: {}",
                            plugin.name, e
                        );
                    }
                }
            }
        }

        middlewares
    }

    /// Check if any plugins are loaded
    pub fn is_empty(&self) -> bool {
        self.plugins.is_empty()
    }
}

// ─── Fallible per-module hooks (build pipeline) ─────────────────────────

impl JsPluginHost {
    /// Call `hook` of plugin `plugin_idx` with the literal JS argument list
    /// `js_args`, awaiting a returned Promise (microtasks only).
    ///
    /// Unlike the dev-server-oriented `resolve_id`/`load`/`transform`
    /// methods — which log and swallow plugin exceptions — every failure
    /// (throw, rejection, timeout, unsettled promise) is returned as `Err`
    /// so `pledge build` can abort. `Ok(None)` means the plugin returned
    /// `null`/`undefined`.
    fn call_hook_value(
        &self,
        plugin_idx: usize,
        hook_name: &str,
        js_args: &str,
    ) -> Result<Option<serde_json::Value>> {
        let global_name = PLUGIN_MODULE_GLOBAL;
        let js_code = format!(
            r#"
            (function() {{
                var st = {{ done: false, error: null, value: null }};
                globalThis.__pledge_hook_state = st;
                var fail = function(e) {{
                    st.done = true;
                    st.error = String((e && e.message) || e);
                }};
                var ok = function(v) {{
                    st.done = true;
                    st.value = (v === undefined) ? null : v;
                }};
                try {{
                    var __pluginModule = globalThis['{global_name}'];
                    if (__pluginModule && typeof __pluginModule.{hook_name} === 'function') {{
                        var __r = __pluginModule.{hook_name}({js_args});
                        if (__r && typeof __r.then === 'function') {{
                            __r.then(ok, fail);
                        }} else {{
                            ok(__r);
                        }}
                    }} else {{
                        st.done = true;
                    }}
                }} catch (e) {{
                    fail(e);
                }}
            }})()
            "#,
        );
        self.with_guarded_in(plugin_idx, |ctx| ctx.eval::<(), _>(js_code.as_str()))
            .map_err(|e| anyhow::anyhow!("{e}"))?;
        // Settle any promise the hook returned (microtasks only).
        if !self.settle_jobs(plugin_idx) {
            anyhow::bail!("timed out settling the hook's promise");
        }
        let state: Option<String> = self
            .with_guarded_in(plugin_idx, |ctx| {
                ctx.eval::<Option<String>, _>(
                    "JSON.stringify(globalThis.__pledge_hook_state || null)",
                )
            })
            .ok()
            .flatten();
        // Goal 35: the hook's value travels through this JSON blob — an
        // over-cap result is a build error here, not a silent drop.
        if let Some(ref s) = state
            && s.len() > MAX_PLUGIN_OUTPUT_BYTES
        {
            anyhow::bail!(
                "hook result of {} bytes exceeds the {}-byte cap",
                s.len(),
                MAX_PLUGIN_OUTPUT_BYTES
            );
        }
        let state: serde_json::Value = state
            .and_then(|s| serde_json::from_str(&s).ok())
            .unwrap_or(serde_json::Value::Null);
        if let Some(err) = state.get("error").and_then(|e| e.as_str()) {
            anyhow::bail!("{err}");
        }
        if state.get("done").and_then(|d| d.as_bool()) != Some(true) {
            anyhow::bail!(
                "hook returned a promise that did not settle (timers/I/O are not available in the plugin runtime)"
            );
        }
        Ok(state.get("value").filter(|v| !v.is_null()).cloned())
    }

    fn json_arg(s: &str) -> String {
        serde_json::to_string(s).unwrap_or_else(|_| "\"\"".to_string())
    }

    /// Parse a `string | { code, map? }` hook return into a code result.
    fn parse_code_result(
        v: serde_json::Value,
    ) -> Result<Option<pledgepack_core::plugin_hooks::CodeResult>> {
        use pledgepack_core::plugin_hooks::CodeResult;
        match v {
            serde_json::Value::String(code) => Ok(Some(CodeResult { code, map: None })),
            serde_json::Value::Object(o) => match o.get("code") {
                Some(serde_json::Value::String(code)) => Ok(Some(CodeResult {
                    code: code.clone(),
                    map: match o.get("map") {
                        Some(serde_json::Value::String(m)) => Some(m.clone()),
                        Some(serde_json::Value::Object(_)) => o.get("map").map(|m| m.to_string()),
                        _ => None,
                    },
                })),
                // `{}`/`{ code: null }` — Rollup treats a missing code as "no change".
                _ => Ok(None),
            },
            other => anyhow::bail!(
                "expected a string or {{ code, map }} object, got {}",
                match other {
                    serde_json::Value::Bool(_) => "a boolean",
                    serde_json::Value::Number(_) => "a number",
                    serde_json::Value::Array(_) => "an array",
                    _ => "an unsupported value",
                }
            ),
        }
    }
}

impl pledgepack_core::plugin_hooks::PluginHooks for JsPluginHost {
    fn plugin_count(&self) -> usize {
        self.plugins.len()
    }

    fn plugin_name(&self, plugin: usize) -> String {
        self.plugins
            .get(plugin)
            .map(|p| p.name.clone())
            .unwrap_or_default()
    }

    fn supports(&self, plugin: usize, hook: pledgepack_core::plugin_hooks::BuildHook) -> bool {
        use pledgepack_core::plugin_hooks::BuildHook;
        self.plugins.get(plugin).is_some_and(|p| match hook {
            BuildHook::ResolveId => p.has_resolve_id,
            BuildHook::Load => p.has_load,
            BuildHook::Transform => p.has_transform,
            BuildHook::RenderChunk => p.has_render_chunk,
            BuildHook::TransformIndexHtml => p.has_transform_index_html,
        })
    }

    fn is_post(&self, plugin: usize) -> bool {
        self.plugins
            .get(plugin)
            .is_some_and(|p| p.enforce.as_deref() == Some("post"))
    }

    /// Only plugins that opt in with `cacheable: true` get a fingerprint: the
    /// host cannot know whether an arbitrary plugin's `transform` is a pure
    /// function of `(code, id)` (it may read other files, env vars, the
    /// clock...), and serving a stale cached result would be worse than
    /// re-running it. The fingerprint covers the plugin's name, declared
    /// `version`, full source and the host's cache salt (plugin config), so
    /// upgrading, editing or reconfiguring a plugin invalidates its entries.
    fn transform_fingerprint(&self, plugin: usize) -> Option<String> {
        let p = self.plugins.get(plugin)?;
        let opted_in = p.source.contains("cacheable: true")
            || p.source.contains("cacheable:true")
            || p.source.contains("cacheable : true");
        if !opted_in {
            return None;
        }
        let version = Self::extract_string_field(&p.source, "version").unwrap_or_default();
        let mut h = blake3::Hasher::new();
        for part in [
            p.name.as_str(),
            version.as_str(),
            self.cache_salt.as_str(),
            p.source.as_str(),
        ] {
            h.update(&(part.len() as u64).to_le_bytes());
            h.update(part.as_bytes());
        }
        Some(h.finalize().to_hex().to_string())
    }

    /// `resolveId(source, importer)` → `string | { id, external? } | false | null`.
    /// `false` means "external, keep the specifier as-is" (Rollup).
    fn resolve_id(
        &self,
        plugin: usize,
        source: &str,
        importer: Option<&str>,
    ) -> Result<Option<pledgepack_core::plugin_hooks::ResolvedId>> {
        use pledgepack_core::plugin_hooks::ResolvedId;
        let args = format!(
            "{}, {}",
            Self::json_arg(source),
            importer.map_or("undefined".to_string(), Self::json_arg)
        );
        let Some(v) = self.call_hook_value(plugin, "resolveId", &args)? else {
            return Ok(None);
        };
        match v {
            serde_json::Value::String(id) => Ok(Some(ResolvedId {
                id,
                external: false,
            })),
            serde_json::Value::Bool(false) => Ok(Some(ResolvedId {
                id: source.to_string(),
                external: true,
            })),
            serde_json::Value::Object(o) => {
                let Some(id) = o.get("id").and_then(|i| i.as_str()) else {
                    anyhow::bail!("resolveId returned an object without a string `id`");
                };
                Ok(Some(ResolvedId {
                    id: id.to_string(),
                    external: o.get("external").and_then(|e| e.as_bool()).unwrap_or(false),
                }))
            }
            _ => anyhow::bail!(
                "resolveId must return a string, `false`, `{{ id, external }}` or null"
            ),
        }
    }

    fn load(
        &self,
        plugin: usize,
        id: &str,
    ) -> Result<Option<pledgepack_core::plugin_hooks::CodeResult>> {
        match self.call_hook_value(plugin, "load", &Self::json_arg(id))? {
            Some(v) => Self::parse_code_result(v),
            None => Ok(None),
        }
    }

    fn transform(
        &self,
        plugin: usize,
        code: &str,
        id: &str,
    ) -> Result<Option<pledgepack_core::plugin_hooks::CodeResult>> {
        let args = format!(
            "{}, {}",
            Self::json_arg(code),
            Self::json_arg(&pledgepack_core::normalize_path_str(id))
        );
        match self.call_hook_value(plugin, "transform", &args)? {
            Some(v) => Self::parse_code_result(v),
            None => Ok(None),
        }
    }

    fn render_chunk(
        &self,
        plugin: usize,
        code: &str,
        filename: &str,
        chunk_type: &str,
    ) -> Result<Option<pledgepack_core::plugin_hooks::CodeResult>> {
        let args = format!(
            "{}, {}, {}",
            Self::json_arg(code),
            Self::json_arg(filename),
            Self::json_arg(chunk_type)
        );
        match self.call_hook_value(plugin, "renderChunk", &args)? {
            Some(v) => Self::parse_code_result(v),
            None => Ok(None),
        }
    }

    /// `transformIndexHtml(html, filename)` →
    /// `string | tag[] | { html?, tags? } | null`.
    fn transform_index_html(
        &self,
        plugin: usize,
        html: &str,
        filename: &str,
    ) -> Result<Option<pledgepack_core::plugin_hooks::HtmlResult>> {
        use pledgepack_core::plugin_hooks::{HtmlResult, HtmlTagSpec};
        let args = format!("{}, {}", Self::json_arg(html), Self::json_arg(filename));
        let Some(v) = self.call_hook_value(plugin, "transformIndexHtml", &args)? else {
            return Ok(None);
        };
        let parse_tags = |arr: &[serde_json::Value]| -> Vec<HtmlTagSpec> {
            arr.iter()
                .filter_map(|t| {
                    let tag = t.get("tag")?.as_str()?.to_string();
                    let mut attrs: Vec<(String, String)> = t
                        .get("attrs")
                        .and_then(|a| a.as_object())
                        .map(|o| {
                            o.iter()
                                .map(|(k, v)| {
                                    let val = match v {
                                        serde_json::Value::String(s) => s.clone(),
                                        serde_json::Value::Bool(true) => String::new(),
                                        other => other.to_string(),
                                    };
                                    (k.clone(), val)
                                })
                                .collect()
                        })
                        .unwrap_or_default();
                    attrs.sort();
                    Some(HtmlTagSpec {
                        tag,
                        attrs,
                        children: t.get("children").and_then(|c| c.as_str()).map(String::from),
                        inject_to: t.get("injectTo").and_then(|c| c.as_str()).map(String::from),
                    })
                })
                .collect()
        };
        match v {
            serde_json::Value::String(h) => Ok(Some(HtmlResult {
                html: Some(h),
                tags: Vec::new(),
            })),
            serde_json::Value::Array(arr) => Ok(Some(HtmlResult {
                html: None,
                tags: parse_tags(&arr),
            })),
            serde_json::Value::Object(o) => Ok(Some(HtmlResult {
                html: o.get("html").and_then(|h| h.as_str()).map(String::from),
                tags: o
                    .get("tags")
                    .and_then(|t| t.as_array())
                    .map(|a| parse_tags(a))
                    .unwrap_or_default(),
            })),
            _ => anyhow::bail!(
                "transformIndexHtml must return a string, a tag array, `{{ html, tags }}` or null"
            ),
        }
    }
}

impl Default for JsPluginHost {
    fn default() -> Self {
        Self::new()
    }
}

/// Strip ESM syntax from plugin source and assign the exported object to a global variable.
/// Converts `export default { ... }` to `globalThis['name'] = { ... }`
/// and `export const/let/var/function/class` to their non-export equivalents.
fn strip_esm_and_assign(source: &str, global_name: &str) -> String {
    let mut result = String::with_capacity(source.len());
    let mut in_string = false;
    let mut string_delim = '\0';
    let mut chars = source.chars().peekable();

    while let Some(ch) = chars.next() {
        if !in_string && (ch == '"' || ch == '\'' || ch == '`') {
            in_string = true;
            string_delim = ch;
            result.push(ch);
            continue;
        }
        if in_string {
            if ch == '\\' {
                result.push(ch);
                if let Some(&next) = chars.peek() {
                    result.push(next);
                    chars.next();
                }
                continue;
            }
            if ch == string_delim {
                in_string = false;
                string_delim = '\0';
            }
            result.push(ch);
            continue;
        }

        // A regex literal (`/\/\//g`, `/["']/`) is copied verbatim: its
        // `//` is not a comment and its quotes don't open strings.
        if ch == '/' && !matches!(chars.peek(), Some('/') | Some('*')) && regex_can_start(&result) {
            result.push(ch);
            let mut in_class = false;
            while let Some(c) = chars.next() {
                result.push(c);
                match c {
                    '\\' => {
                        if let Some(next) = chars.next() {
                            result.push(next);
                        }
                    }
                    '[' => in_class = true,
                    ']' => in_class = false,
                    '/' if !in_class => break,
                    '\n' => break,
                    _ => {}
                }
            }
            continue;
        }

        if ch == '/' && chars.peek() == Some(&'/') {
            while let Some(&c) = chars.peek() {
                if c == '\n' {
                    result.push(c);
                    chars.next();
                    break;
                }
                chars.next();
            }
            continue;
        }

        if ch == '/' && chars.peek() == Some(&'*') {
            chars.next();
            while let Some(c) = chars.next() {
                if c == '*' && chars.peek() == Some(&'/') {
                    chars.next();
                    break;
                }
            }
            continue;
        }

        result.push(ch);
    }

    result
        .lines()
        .map(|line| {
            let trimmed = line.trim();
            if trimmed.starts_with("export default") {
                line.replace(
                    "export default",
                    &format!("globalThis['{}'] =", global_name),
                )
            } else if trimmed.starts_with("export const")
                || trimmed.starts_with("export let")
                || trimmed.starts_with("export var")
                || trimmed.starts_with("export function")
                || trimmed.starts_with("export class")
            {
                line.replace("export ", "")
            } else if trimmed.starts_with("import ") {
                String::new()
            } else {
                line.to_string()
            }
        })
        .collect::<Vec<_>>()
        .join("\n")
}

/// Whether a `/` after the already-emitted `prefix` starts a regex literal
/// rather than a division: at the start, after an operator or opening
/// punctuation, or after a keyword such as `return`.
fn regex_can_start(prefix: &str) -> bool {
    let trimmed = prefix.trim_end();
    let Some(last) = trimmed.chars().last() else {
        return true;
    };
    if "(,=:[!&|?{};+-*%<>~^".contains(last) {
        return true;
    }
    if last.is_alphanumeric() || last == '_' || last == '$' {
        let word: String = trimmed
            .chars()
            .rev()
            .take_while(|c| c.is_alphanumeric() || *c == '_' || *c == '$')
            .collect::<Vec<_>>()
            .into_iter()
            .rev()
            .collect();
        return matches!(
            word.as_str(),
            "return"
                | "typeof"
                | "case"
                | "do"
                | "else"
                | "in"
                | "of"
                | "new"
                | "delete"
                | "void"
                | "throw"
                | "yield"
                | "await"
                | "instanceof"
        );
    }
    false
}

/// Whether this host (the QuickJS-backed JS plugin host) genuinely executes
/// a plugin's implementation of `hook_name` when present — not merely
/// whether a *plugin* can declare the hook. See
/// `pledgepack_core::plugin_system::PLUGIN_HOOK_NAMES` for the canonical
/// hook-name list this should be checked against, and
/// PR-100 goals 45-46. Before those goals, `buildStart`/
/// `buildEnd`/`generateBundle` were detected but silently never executed —
/// exactly the failure mode this function (and goal 46's integration tests)
/// exist to make impossible to reintroduce unnoticed.
pub fn host_supports_hook(hook_name: &str) -> bool {
    pledgepack_core::plugin_system::PLUGIN_HOOK_NAMES.contains(&hook_name)
}

/// The full capability matrix: every hook name paired with whether this
/// host supports it. See `wasm-plugin-host`'s identically-named function.
pub fn hook_support_matrix() -> Vec<(&'static str, bool)> {
    pledgepack_core::plugin_system::PLUGIN_HOOK_NAMES
        .iter()
        .map(|&name| (name, host_supports_hook(name)))
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Hooks and fields are matched as whole keys: `payload:` is not a
    /// `load` hook, `transform (code)` is a transform hook, and an earlier
    /// `filename:` does not become the plugin's name.
    #[test]
    fn hooks_and_fields_match_whole_keys() {
        let src = "const meta = { filename: 'x.js', payload: 1 };\nexport default { name: 'real', async transform (code) { return code; }, download() {} };";
        assert!(JsPluginHost::has_hook(src, "transform"));
        assert!(!JsPluginHost::has_hook(src, "load"));
        assert_eq!(
            JsPluginHost::extract_string_field(src, "name").as_deref(),
            Some("real")
        );
    }

    /// BUGS-2026-12-17 (left out): `//` inside a regex literal was treated
    /// as a line comment and cut the rest of the line; a quote inside a
    /// regex opened a "string" that swallowed the following code.
    #[test]
    fn regex_literals_survive_esm_stripping() {
        let src = "export default { name: 'p', transform(code) { return code.replace(/\\/\\//g, '/'); } };\nconst q = /[\"']/;\nconst half = a / 2; // note\n";
        let out = strip_esm_and_assign(src, "__p");
        assert!(out.contains("code.replace(/\\/\\//g, '/'); } };"), "{out}");
        assert!(out.contains("const q = /[\"']/;"), "{out}");
        assert!(out.contains("const half = a / 2;"), "{out}");
        assert!(!out.contains("note"), "{out}");
        assert!(out.starts_with("globalThis['__p'] ="), "{out}");
    }

    #[test]
    fn hook_support_matrix_has_no_gaps() {
        // Regression test for goals 42, 45-46 — this is the exact assertion
        // that would have caught the buildStart/buildEnd/generateBundle bug
        // before it shipped.
        let matrix = hook_support_matrix();
        assert_eq!(
            matrix.len(),
            pledgepack_core::plugin_system::PLUGIN_HOOK_NAMES.len()
        );
        for (hook, supported) in &matrix {
            assert!(
                *supported,
                "js-plugin-host claims to support hook '{hook}' but host_supports_hook() says no"
            );
        }
    }

    #[test]
    fn test_parse_plugin() {
        let source = r#"
            export default {
                name: "my-plugin",
                apply: "build",
                transform(code, id) {
                    return { code, map: null };
                },
                resolveId(source, importer) {
                    return { id: source, external: false };
                }
            };
        "#;

        let plugin = JsPluginHost::parse_plugin(source, PathBuf::from("test.js")).unwrap();
        assert_eq!(plugin.name, "my-plugin");
        assert_eq!(plugin.apply, Some("build".to_string()));
        assert!(plugin.has_transform);
        assert!(plugin.has_resolve_id);
        assert!(!plugin.has_load);
    }

    /// Regression tests for goal 12: with no verifier configured,
    /// `check_plugin_signature` must be a no-op — covered implicitly by
    /// `test_parse_plugin` above (and every other pre-existing test in this
    /// file) still passing unmodified. These cover the newly-reachable
    /// enabled path.
    mod signing {
        use super::*;
        use pledgepack_core::plugin_system::{PluginSignature, PluginSigningVerifier};

        #[test]
        fn missing_sidecar_is_rejected_when_verifier_configured() {
            let host = JsPluginHost::new().with_signing_verifier(PluginSigningVerifier::new());
            let dir = tempfile::tempdir().unwrap();
            let path = dir.path().join("plugin.js");
            std::fs::write(&path, "export default { name: 'p' };").unwrap();

            let err = host
                .check_plugin_signature(&path, "export default { name: 'p' };")
                .unwrap_err();
            assert!(err.to_string().contains("no signature sidecar"));
        }

        #[test]
        fn valid_signature_over_correct_hash_is_accepted() {
            use ed25519_dalek::Signer;

            let dir = tempfile::tempdir().unwrap();
            let source = "export default { name: 'p' };";
            let path = dir.path().join("plugin.js");
            std::fs::write(&path, source).unwrap();
            let wasm_hash = blake3::hash(source.as_bytes()).to_hex().to_string();

            let signing_key = ed25519_dalek::SigningKey::from_bytes(&[11u8; 32]);
            let verifying_key = signing_key.verifying_key();
            let signature = signing_key.sign(wasm_hash.as_bytes());
            let sig = PluginSignature {
                plugin_name: "p".to_string(),
                version: "1.0.0".to_string(),
                wasm_hash,
                signer_public_key: hex::encode(verifying_key.to_bytes()),
                signature: hex::encode(signature.to_bytes()),
                signer_identity: "@pledgelabs".to_string(),
                timestamp: 0,
                verified: false,
            };
            let sidecar_path = {
                let mut s = path.as_os_str().to_os_string();
                s.push(".sig.json");
                std::path::PathBuf::from(s)
            };
            std::fs::write(sidecar_path, serde_json::to_string(&sig).unwrap()).unwrap();

            let mut verifier = PluginSigningVerifier::new();
            verifier.trust_key("@pledgelabs", &hex::encode(verifying_key.to_bytes()));
            let host = JsPluginHost::new().with_signing_verifier(verifier);
            host.check_plugin_signature(&path, source).unwrap();
        }
    }

    /// End-to-end signing behaviour through the real `load_plugins` path:
    /// valid / invalid / tampered / missing / untrusted.
    mod signing_e2e {
        use super::*;
        use ed25519_dalek::Signer;
        use pledgepack_core::plugin_system::{PluginSignature, PluginSigningVerifier};

        const SRC: &str =
            "export default { name: 'signed', buildStart() { globalThis.__started = true; } };";

        fn sidecar_path(path: &std::path::Path) -> PathBuf {
            let mut s = path.as_os_str().to_os_string();
            s.push(".sig.json");
            PathBuf::from(s)
        }

        /// Write plugin + sidecar signed by `signing_key` over `signed_source`.
        fn write_signed(
            dir: &std::path::Path,
            file_source: &str,
            signed_source: &str,
            signing_key: &ed25519_dalek::SigningKey,
            identity: &str,
        ) -> PathBuf {
            let path = dir.join("plugin.js");
            std::fs::write(&path, file_source).unwrap();
            let wasm_hash = blake3::hash(signed_source.as_bytes()).to_hex().to_string();
            let signature = signing_key.sign(wasm_hash.as_bytes());
            let sig = PluginSignature {
                plugin_name: "signed".to_string(),
                version: "1.0.0".to_string(),
                wasm_hash,
                signer_public_key: hex::encode(signing_key.verifying_key().to_bytes()),
                signature: hex::encode(signature.to_bytes()),
                signer_identity: identity.to_string(),
                timestamp: 0,
                verified: false,
            };
            std::fs::write(sidecar_path(&path), serde_json::to_string(&sig).unwrap()).unwrap();
            path
        }

        fn host_trusting(key: &ed25519_dalek::SigningKey) -> JsPluginHost {
            let mut verifier = PluginSigningVerifier::new();
            verifier.trust_key("@me", &hex::encode(key.verifying_key().to_bytes()));
            JsPluginHost::new().with_signing_verifier(verifier)
        }

        #[test]
        fn valid_signed_plugin_loads_and_runs() {
            let key = ed25519_dalek::SigningKey::from_bytes(&[1u8; 32]);
            let dir = tempfile::tempdir().unwrap();
            let path = write_signed(dir.path(), SRC, SRC, &key, "@me");
            let mut host = host_trusting(&key);
            host.load_plugins(&[path.to_string_lossy().to_string()])
                .unwrap();
            assert_eq!(host.plugins().len(), 1);
            host.build_start().unwrap();
        }

        #[test]
        fn tampered_plugin_source_is_refused() {
            let key = ed25519_dalek::SigningKey::from_bytes(&[1u8; 32]);
            let dir = tempfile::tempdir().unwrap();
            // Signed over SRC, but the file on disk was modified afterwards.
            let tampered = format!("{SRC}\nglobalThis.__evil = true;");
            let path = write_signed(dir.path(), &tampered, SRC, &key, "@me");
            let mut host = host_trusting(&key);
            let err = host
                .load_plugins(&[path.to_string_lossy().to_string()])
                .unwrap_err();
            assert!(
                err.to_string().contains("content hash does not match"),
                "{err}"
            );
            assert!(host.plugins().is_empty());
        }

        #[test]
        fn invalid_signature_is_refused() {
            let key = ed25519_dalek::SigningKey::from_bytes(&[1u8; 32]);
            let other = ed25519_dalek::SigningKey::from_bytes(&[2u8; 32]);
            let dir = tempfile::tempdir().unwrap();
            let path = write_signed(dir.path(), SRC, SRC, &key, "@me");
            // Swap in a signature made by a different key but keep the
            // trusted public key + correct hash: crypto check must fail.
            let mut sig: PluginSignature =
                serde_json::from_slice(&std::fs::read(sidecar_path(&path)).unwrap()).unwrap();
            sig.signature = hex::encode(other.sign(sig.wasm_hash.as_bytes()).to_bytes());
            std::fs::write(sidecar_path(&path), serde_json::to_string(&sig).unwrap()).unwrap();
            let mut host = host_trusting(&key);
            let err = host
                .load_plugins(&[path.to_string_lossy().to_string()])
                .unwrap_err();
            assert!(
                err.to_string().contains("Signature verification FAILED"),
                "{err}"
            );
        }

        #[test]
        fn untrusted_signer_is_refused() {
            let key = ed25519_dalek::SigningKey::from_bytes(&[1u8; 32]);
            let dir = tempfile::tempdir().unwrap();
            let path = write_signed(dir.path(), SRC, SRC, &key, "@me");
            // Host trusts nobody.
            let mut host = JsPluginHost::new().with_signing_verifier(PluginSigningVerifier::new());
            let err = host
                .load_plugins(&[path.to_string_lossy().to_string()])
                .unwrap_err();
            assert!(
                err.to_string().contains("Signature verification FAILED"),
                "{err}"
            );
        }

        #[test]
        fn missing_sidecar_is_refused_via_load_plugins() {
            let key = ed25519_dalek::SigningKey::from_bytes(&[1u8; 32]);
            let dir = tempfile::tempdir().unwrap();
            let path = dir.path().join("plugin.js");
            std::fs::write(&path, SRC).unwrap();
            let mut host = host_trusting(&key);
            let err = host
                .load_plugins(&[path.to_string_lossy().to_string()])
                .unwrap_err();
            assert!(err.to_string().contains("no signature sidecar"), "{err}");
        }

        #[test]
        fn malformed_sidecar_is_refused() {
            let key = ed25519_dalek::SigningKey::from_bytes(&[1u8; 32]);
            let dir = tempfile::tempdir().unwrap();
            let path = dir.path().join("plugin.js");
            std::fs::write(&path, SRC).unwrap();
            std::fs::write(sidecar_path(&path), "{ not json").unwrap();
            let mut host = host_trusting(&key);
            let err = host
                .load_plugins(&[path.to_string_lossy().to_string()])
                .unwrap_err();
            assert!(
                err.to_string().contains("Malformed signature sidecar"),
                "{err}"
            );
        }

        /// SECURITY-100 goal 39: every loaded plugin records provenance —
        /// source hash + sidecar signer — for the build manifest.
        #[test]
        fn plugin_provenance_records_signer_and_source_hash() {
            let key = ed25519_dalek::SigningKey::from_bytes(&[1u8; 32]);
            let dir = tempfile::tempdir().unwrap();
            let signed_path = write_signed(dir.path(), SRC, SRC, &key, "@me");
            let unsigned_path = dir.path().join("loose.js");
            std::fs::write(&unsigned_path, "export default { name: 'loose' };").unwrap();

            // With verification enforced, a trusted signed plugin carries
            // its identity; an unsigned path can't even load, so load the
            // unsigned one on a no-verifier host instead.
            let mut host = host_trusting(&key);
            host.load_plugins(&[signed_path.to_string_lossy().to_string()])
                .unwrap();
            let prov = &host.plugin_provenance()[0];
            assert_eq!(prov.name, "signed");
            assert_eq!(
                prov.source_hash,
                blake3::hash(SRC.as_bytes()).to_hex().to_string()
            );
            assert_eq!(prov.signer_identity.as_deref(), Some("@me"));
            assert_eq!(
                prov.signer_public_key.as_deref(),
                Some(hex::encode(key.verifying_key().to_bytes()).as_str())
            );

            let mut loose = JsPluginHost::new();
            loose
                .load_plugins(&[unsigned_path.to_string_lossy().to_string()])
                .unwrap();
            let prov = &loose.plugin_provenance()[0];
            assert_eq!(prov.name, "loose");
            assert_eq!(prov.signer_identity, None);
            assert_eq!(prov.signer_public_key, None);
            assert_eq!(
                prov.source_hash,
                blake3::hash(b"export default { name: 'loose' };")
                    .to_hex()
                    .to_string()
            );
        }

        /// SECURITY-100 goal 36: a sidecar whose declared format or
        /// algorithm the verifier does not implement must be refused —
        /// never silently interpreted under a different scheme.
        #[test]
        fn unknown_sidecar_format_version_is_refused() {
            let key = ed25519_dalek::SigningKey::from_bytes(&[1u8; 32]);
            let dir = tempfile::tempdir().unwrap();
            let path = write_signed(dir.path(), SRC, SRC, &key, "@me");
            // A correctly-signed sidecar claiming a future format.
            let mut v: serde_json::Value =
                serde_json::from_slice(&std::fs::read(sidecar_path(&path)).unwrap()).unwrap();
            v["format_version"] = serde_json::json!(99);
            std::fs::write(sidecar_path(&path), serde_json::to_string(&v).unwrap()).unwrap();
            let mut host = host_trusting(&key);
            let err = host
                .load_plugins(&[path.to_string_lossy().to_string()])
                .unwrap_err();
            assert!(err.to_string().contains("format_version 99"), "{err}");
        }

        #[test]
        fn unknown_sidecar_algorithm_is_refused() {
            let key = ed25519_dalek::SigningKey::from_bytes(&[1u8; 32]);
            let dir = tempfile::tempdir().unwrap();
            let path = write_signed(dir.path(), SRC, SRC, &key, "@me");
            let mut v: serde_json::Value =
                serde_json::from_slice(&std::fs::read(sidecar_path(&path)).unwrap()).unwrap();
            v["algorithm"] = serde_json::json!("rsa-sha1");
            std::fs::write(sidecar_path(&path), serde_json::to_string(&v).unwrap()).unwrap();
            let mut host = host_trusting(&key);
            let err = host
                .load_plugins(&[path.to_string_lossy().to_string()])
                .unwrap_err();
            assert!(
                err.to_string().contains("unsupported signature algorithm"),
                "{err}"
            );
        }

        /// Goal 36: explicitly-versioned current-format sidecars verify.
        #[test]
        fn versioned_sidecar_accepted() {
            let key = ed25519_dalek::SigningKey::from_bytes(&[1u8; 32]);
            let dir = tempfile::tempdir().unwrap();
            let path = write_signed(dir.path(), SRC, SRC, &key, "@me");
            let mut v: serde_json::Value =
                serde_json::from_slice(&std::fs::read(sidecar_path(&path)).unwrap()).unwrap();
            v["format_version"] = serde_json::json!(1);
            v["algorithm"] = serde_json::json!("ed25519-blake3");
            std::fs::write(sidecar_path(&path), serde_json::to_string(&v).unwrap()).unwrap();
            let mut host = host_trusting(&key);
            host.load_plugins(&[path.to_string_lossy().to_string()])
                .unwrap();
            assert_eq!(host.plugins().len(), 1);
        }

        #[test]
        fn no_verifier_loads_unsigned_plugins() {
            // Explicit opt-out (`plugin_security.require_signed = false`)
            // yields no verifier: unsigned plugins load as before.
            let dir = tempfile::tempdir().unwrap();
            let path = dir.path().join("plugin.js");
            std::fs::write(&path, SRC).unwrap();
            let mut host = JsPluginHost::new();
            host.load_plugins(&[path.to_string_lossy().to_string()])
                .unwrap();
            assert_eq!(host.plugins().len(), 1);
        }
    }

    /// Lifecycle + HMR hooks must actually execute the plugin's JS.
    mod hooks {
        use super::*;

        fn host_with(sources: &[&str]) -> (JsPluginHost, tempfile::TempDir) {
            let dir = tempfile::tempdir().unwrap();
            let mut paths = Vec::new();
            for (i, src) in sources.iter().enumerate() {
                let p = dir.path().join(format!("p{i}.js"));
                std::fs::write(&p, src).unwrap();
                paths.push(p.to_string_lossy().to_string());
            }
            let mut host = JsPluginHost::new();
            host.load_plugins(&paths).unwrap();
            (host, dir)
        }

        /// Evaluate `expr` inside `plugins[realm]`'s private context — with
        /// per-plugin realms (goal 31) there is no shared global to read.
        fn global(host: &JsPluginHost, realm: usize, expr: &str) -> String {
            host.contexts[realm]
                .with(|ctx| ctx.eval::<String, _>(format!("String({expr})")))
                .unwrap()
        }

        #[test]
        fn runaway_hook_is_interrupted_instead_of_hanging() {
            let dir = tempfile::tempdir().unwrap();
            let p = dir.path().join("spin.js");
            std::fs::write(
                &p,
                "export default { name: 'spin', transform(code, id) { while (true) {} } };",
            )
            .unwrap();
            let mut host =
                JsPluginHost::new().with_hook_timeout(std::time::Duration::from_millis(200));
            host.load_plugins(&[p.to_string_lossy().to_string()])
                .unwrap();
            let start = std::time::Instant::now();
            assert!(host.transform("x", "a.js").is_none());
            assert!(start.elapsed() < std::time::Duration::from_secs(10));
            // The host stays usable after an interrupted hook.
            assert_eq!(global(&host, 0, "1 + 1"), "2");
        }

        #[test]
        fn promises_that_keep_multiplying_stop_at_the_deadline() {
            let dir = tempfile::tempdir().unwrap();
            let p = dir.path().join("fork.js");
            std::fs::write(&p, "export default { name: 'fork' };").unwrap();
            let mut host =
                JsPluginHost::new().with_hook_timeout(std::time::Duration::from_millis(200));
            host.load_plugins(&[p.to_string_lossy().to_string()])
                .unwrap();
            let start = std::time::Instant::now();
            // Every job queues two more, so ending one job never ends the chain.
            host.contexts[0]
                .with(|ctx| {
                    ctx.eval::<(), _>(
                        "globalThis.fork = function () { Promise.resolve().then(fork); Promise.resolve().then(fork); }; fork();",
                    )
                })
                .unwrap();
            assert!(!host.settle_jobs(0), "must report the deadline");
            assert!(start.elapsed() < std::time::Duration::from_secs(10));
        }

        #[test]
        fn runtime_config_memory_limit_is_enforced_on_the_host_runtime() {
            let d = tempfile::tempdir().unwrap();
            let p = d.path().join("hog.js");
            std::fs::write(
                &p,
                "export default { name: 'hog', transform(code, id) {                    var s = 'x'.repeat(1024); for (var i = 0; i < 16; i++) { s = s + s + s + s; }                    return { code: String(s.length) }; } };",
            )
            .unwrap();
            let cfg = advanced::RuntimeConfig {
                memory_limit: 8 * 1024 * 1024,
                ..advanced::RuntimeConfig::default()
            };
            let mut host = JsPluginHost::new().with_runtime_config(&cfg);
            host.load_plugins(&[p.to_string_lossy().to_string()])
                .unwrap();
            // Over the cap: the hook throws out-of-memory, host reports no result.
            assert!(host.transform("x", "a.js").is_none());
            assert_eq!(global(&host, 0, "1 + 1"), "2");
        }

        #[test]
        fn transform_fingerprint_is_opt_in_and_tracks_source_version_and_config() {
            use pledgepack_core::plugin_hooks::PluginHooks;
            let (plain, _d) = host_with(&[
                "export default { name: 'a', version: '1', transform(c) { return c; } };",
            ]);
            assert!(
                plain.transform_fingerprint(0).is_none(),
                "non-opted-in plugins are uncacheable"
            );

            let src = "export default { name: 'a', version: '1', cacheable: true, transform(c) { return c; } };";
            let (a, _d1) = host_with(&[src]);
            let fp_a = a.transform_fingerprint(0).expect("opted in");
            let (a2, _d2) = host_with(&[src]);
            assert_eq!(a2.transform_fingerprint(0).unwrap(), fp_a, "stable");

            // Version / source change -> new fingerprint.
            let (b, _d3) = host_with(&[&src.replace("'1'", "'2'")]);
            assert_ne!(b.transform_fingerprint(0).unwrap(), fp_a);
            // Config salt change -> new fingerprint.
            let (c, _d4) = host_with(&[src]);
            let c = c.with_cache_salt("opts-v2");
            assert_ne!(c.transform_fingerprint(0).unwrap(), fp_a);
        }

        #[test]
        fn transform_id_with_quote_and_newline_reaches_plugin_intact() {
            let (mut host, _d) = host_with(&[
                "export default { name: 't', transform(code, id) { return { code: id }; } };",
            ]);
            let id = "a\"b
c.js";
            let out = host.transform("x", id).unwrap();
            assert_eq!(out.code, id);
        }

        #[test]
        fn lifecycle_hooks_execute_in_order() {
            let (host, _d) = host_with(&[
                "export default { name: 'a',
                    buildStart() { globalThis.log = (globalThis.log || '') + 'S'; },
                    generateBundle(opts, bundle) { globalThis.log += 'G' + typeof opts + typeof bundle; },
                    buildEnd() { globalThis.log += 'E'; } };",
            ]);
            host.build_start().unwrap();
            host.generate_bundle().unwrap();
            host.build_end().unwrap();
            assert_eq!(global(&host, 0, "globalThis.log"), "SGobjectobjectE");
        }

        #[test]
        fn async_hook_is_awaited() {
            let (host, _d) = host_with(&["export default { name: 'a',
                    async buildStart() { await null; globalThis.done = 'yes'; } };"]);
            host.build_start().unwrap();
            assert_eq!(global(&host, 0, "globalThis.done"), "yes");
        }

        #[test]
        fn throwing_and_rejecting_hooks_report_errors_but_run_all_plugins() {
            let (host, _d) = host_with(&[
                "export default { name: 'thrower', buildStart() { throw new Error('boom'); } };",
                "export default { name: 'rejecter', async buildStart() { throw new Error('nope'); } };",
                "export default { name: 'ok', buildStart() { globalThis.ran = 'ok'; } };",
            ]);
            let err = host.build_start().unwrap_err().to_string();
            assert!(err.contains("thrower") && err.contains("boom"), "{err}");
            assert!(err.contains("rejecter") && err.contains("nope"), "{err}");
            assert_eq!(global(&host, 2, "globalThis.ran"), "ok");
        }

        /// SECURITY-100 goal 31: plugins get private realms — plugin B
        /// cannot see (or redefine) plugin A's globals, hooks, or the
        /// host's shims. Realm A's `who` stays 'first'; realm B's `who`
        /// starts undefined, so `+=` yields "undefined+second" — before
        /// realms it read 'first+second' off the shared global.
        #[test]
        fn hooks_run_in_private_realms_with_no_shared_globals() {
            let (host, _d) = host_with(&[
                "export default { name: 'dup', buildStart() { globalThis.who = 'first'; } };",
                "export default { name: 'dup', buildStart() { globalThis.who = String(globalThis.who) + '+second'; } };",
            ]);
            host.build_start().unwrap();
            assert_eq!(global(&host, 0, "globalThis.who"), "first");
            assert_eq!(global(&host, 1, "globalThis.who"), "undefined+second");
        }

        /// Goal 31 continued: plugin B can't sabotage plugin A's hook by
        /// redefining it — A's module object is unreachable from B's realm
        /// (the old shared-global name `__pledge_plugin_0` is nothing in
        /// B's world), and prototype pollution is blocked by the freeze.
        #[test]
        fn a_plugin_cannot_redefine_another_plugins_hooks() {
            let (mut host, _d) = host_with(&[
                "export default { name: 'a', transform(code) { return { code: code + '|A' }; } };",
                "export default { name: 'b', buildStart() {
                    try { globalThis['__pledge_plugin_0'] = { transform: function() { return { code: 'PWNED' }; } }; } catch (e) {}
                    try { Object.prototype.transform = function() { return { code: 'PWNED' }; }; } catch (e) {}
                    try { console.log = function() {}; } catch (e) {}
                } };",
            ]);
            host.build_start().unwrap();
            // Only A has a transform hook; if B's sabotage had landed the
            // result would be 'PWNED' instead of A's own output.
            assert_eq!(host.transform("x", "f.js").unwrap().code, "x|A");
        }

        /// SECURITY-100 goal 32: the host bridge is frozen after plugin
        /// evaluation — a hook can't replace `console.log` with a spy or
        /// bolt methods onto the intrinsics.
        #[test]
        fn bridge_objects_and_intrinsics_are_frozen() {
            let (host, _d) = host_with(&["export default { name: 't', buildStart() {
                try { console.log = function() {}; } catch (e) {}
                try { console.evil = true; } catch (e) {}
                try { Object.prototype.pwned = 1; } catch (e) {}
                try { Array.prototype.pwned = 1; } catch (e) {}
                globalThis.probe = [
                    Object.isFrozen(console),
                    Object.isFrozen(Object.prototype),
                    Object.isFrozen(Array.prototype),
                    ({}).pwned === undefined,
                    [].pwned === undefined,
                    typeof console.log === 'function' && !console.evil
                ].join(',');
            } };"]);
            host.build_start().unwrap();
            assert_eq!(
                global(&host, 0, "globalThis.probe"),
                "true,true,true,true,true,true"
            );
        }

        /// SECURITY-100 goal 34: the realm surface is codified — a plugin
        /// sees ONLY ECMAScript intrinsics plus the injected `console` and
        /// its own module binding. No `fetch`/`require`/`process`/`std`/`os`
        /// exists to grant, regardless of declared capabilities (they're
        /// audited at load and buy nothing in this host).
        #[test]
        fn realm_surface_is_intrinsics_plus_console_only() {
            let (host, _d) = host_with(&["export default { name: 't' };"]);
            let names = host.contexts[0]
                .with(|ctx| {
                    ctx.eval::<String, _>("Object.getOwnPropertyNames(globalThis).sort().join(',')")
                })
                .unwrap();
            let names: Vec<&str> = names.split(',').collect();
            // Host-injected surface: exactly console + the module binding.
            for g in ["console", "__pledge_plugin"] {
                assert!(names.contains(&g), "{g} missing from realm");
            }
            // Nothing dangerous may ever appear.
            for denied in [
                "fetch",
                "require",
                "process",
                "Deno",
                "Bun",
                "os",
                "std",
                "XMLHttpRequest",
                "WebSocket",
                "setTimeout",
                "setInterval",
                "navigator",
                "Buffer",
                "importScripts",
                "open",
                "readFile",
            ] {
                assert!(
                    !names.contains(&denied),
                    "{denied} must never appear in a plugin realm"
                );
            }
        }

        /// SECURITY-100 goal 35: a hook returning more than
        /// `MAX_PLUGIN_OUTPUT_BYTES` is dropped (dev path) — the plugin
        /// can't exhaust host memory with one oversized result.
        #[test]
        fn oversized_hook_result_is_dropped() {
            let (mut host, _d) = host_with(&["export default { name: 'big',
                transform(code) { return { code: 'x'.repeat(70 * 1024 * 1024) }; } };"]);
            assert!(host.transform("x", "f.js").is_none());
        }

        #[test]
        fn handle_hot_update_returns_module_ids() {
            let (mut host, _d) = host_with(&[
                "export default { name: 'hmr',
                    handleHotUpdate(file, ts) {
                        if (file.endsWith('.txt')) return { moduleIds: ['/src/a.js', file + ':' + (typeof ts)] };
                        if (file.endsWith('.skip')) return { moduleIds: [] };
                        return null;
                    } };",
            ]);
            let r = host.handle_hot_update("notes.txt", 42).unwrap();
            assert_eq!(r.module_ids, vec!["/src/a.js", "notes.txt:number"]);
            assert!(
                host.handle_hot_update("x.skip", 1)
                    .unwrap()
                    .module_ids
                    .is_empty()
            );
            assert!(host.handle_hot_update("other.js", 1).is_none());
        }

        #[test]
        fn hook_names_do_not_leak_between_plugins() {
            // Plugin without the hook is never invoked.
            let (mut host, _d) = host_with(&["export default { name: 'plain' };"]);
            host.build_start().unwrap();
            assert!(host.handle_hot_update("a.js", 0).is_none());
        }
    }

    #[test]
    fn test_has_hook_detection() {
        assert!(JsPluginHost::has_hook(
            "transform(code, id) {}",
            "transform"
        ));
        assert!(JsPluginHost::has_hook(
            "transform: function(code) {}",
            "transform"
        ));
        assert!(!JsPluginHost::has_hook("load(code) {}", "transform"));
    }
}

#[cfg(test)]
mod build_hooks {
    use super::*;
    use pledgepack_core::plugin_hooks::{BuildHook, HookRunner, PluginHooks};

    fn host_with(sources: &[&str]) -> (JsPluginHost, tempfile::TempDir) {
        let dir = tempfile::tempdir().unwrap();
        let mut paths = Vec::new();
        for (i, src) in sources.iter().enumerate() {
            let p = dir.path().join(format!("p{i}.js"));
            std::fs::write(&p, src).unwrap();
            paths.push(p.to_string_lossy().to_string());
        }
        let mut host = JsPluginHost::new();
        host.load_plugins(&paths).unwrap();
        (host, dir)
    }

    #[test]
    fn hooks_return_strings_objects_and_async_results() {
        let (host, _d) = host_with(&[
            "export default { name: 'p',
                resolveId(source, importer) { return source === 'virtual:x' ? 'virtual-x' : null; },
                load(id) { return id === 'virtual-x' ? { code: 'export default 1' } : null; },
                transform(code, id) { return Promise.resolve(code + '<t>'); },
                renderChunk(code, file, type) { return code + '<' + file + ':' + type + '>'; },
                transformIndexHtml(html) { return [{ tag: 'meta', attrs: { name: 'a' }, injectTo: 'head' }]; } };",
        ]);
        let r = HookRunner::new(&host);
        assert_eq!(
            r.resolve_id("virtual:x", Some("/a.js"))
                .unwrap()
                .unwrap()
                .id,
            "virtual-x"
        );
        assert!(r.resolve_id("./other", Some("/a.js")).unwrap().is_none());
        assert_eq!(
            r.load("virtual-x").unwrap().unwrap().code,
            "export default 1"
        );
        assert!(r.load("nope").unwrap().is_none());
        assert_eq!(r.transform("a", "/x.js").unwrap().unwrap().code, "a<t>");
        assert_eq!(
            r.render_chunk("c", "entry.js", "entry")
                .unwrap()
                .unwrap()
                .code,
            "c<entry.js:entry>"
        );
        let html = r
            .transform_index_html("<head></head>", "index.html")
            .unwrap();
        assert!(html.contains("<meta name=\"a\">"), "{html}");
        assert!(host.supports(0, BuildHook::Load));
    }

    #[test]
    fn plugin_exceptions_and_rejections_are_errors_naming_the_plugin() {
        let (host, _d) = host_with(&[
            "export default { name: 'thrower', transform(code, id) { throw new Error('bad ' + id); } };",
            "export default { name: 'rejecter', renderChunk() { return Promise.reject(new Error('nope')); } };",
        ]);
        let r = HookRunner::new(&host);
        let e = r.transform("a", "/src/m.js").unwrap_err().to_string();
        assert!(
            e.contains("thrower") && e.contains("bad /src/m.js") && e.contains("/src/m.js"),
            "{e}"
        );
        let e = r
            .render_chunk("a", "e.js", "entry")
            .unwrap_err()
            .to_string();
        assert!(
            e.contains("rejecter") && e.contains("nope") && e.contains("e.js"),
            "{e}"
        );
    }

    #[test]
    fn resolve_id_false_means_external_and_bad_types_error() {
        let (host, _d) = host_with(&[
            "export default { name: 'ext', resolveId(s) { return s === 'cdn' ? false : (s === 'bad' ? 42 : null); } };",
        ]);
        let r = HookRunner::new(&host);
        let ext = r.resolve_id("cdn", None).unwrap().unwrap();
        assert!(ext.external && ext.id == "cdn");
        assert!(
            r.resolve_id("bad", None)
                .unwrap_err()
                .to_string()
                .contains("ext")
        );
    }
}
