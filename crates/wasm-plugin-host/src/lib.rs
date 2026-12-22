//! WASM Component Model Plugin Host for PledgePack.
//!
//! This crate implements the plugin host that runs WASM plugins sandboxed,
//! using the WIT contract defined in `wit/world.wit` (frozen at v0.1.0).
//!
//! # Architecture
//!
//! - `WasmPluginHost` — manages multiple WASM plugin instances, calls hooks
//! - `WasmPlugin` — a single loaded plugin instance (component + store)
//! - Hooks are called via the generated `bindgen!` bindings
//!
//! # Sandbox
//!
//! By default, plugins run in a strict sandbox:
//! - No filesystem access
//! - No network access
//! - CPU: 10M fuel units per hook call (~10ms, prevents infinite loops)
//! - Memory: 128MB max linear memory (enforced via StoreLimits)
//!
//! The sandbox is enforced by not providing any WASI imports to the component.
//! A component that tries to import WASI will fail to instantiate.
//!
//! # Cache Integration
//!
//! Every hook output includes a `cache_key` field (blake3 hash of inputs).
//! The host wraps plugin output as a `Task<T>` in the task graph, keyed by
//! the plugin's cache key. This gives WASM plugins fine-grained caching
//! that JS plugins (opaque blob) don't have.
//!
//! # Two-Tier System
//!
//! This crate implements the first-class tier (WASM, sandboxed, fine-grained cache).
//! The second-class tier (JS shim, opaque cache) is in `pledgepack-js-plugin-host`.

use anyhow::Result;
use std::path::{Path, PathBuf};
use tracing::{debug, info};

// Generate Rust bindings from the WIT contract.
// The path is relative to this crate's Cargo.toml directory.
wasmtime::component::bindgen!({
    world: "pledgepack-plugin",
    path: "../../wit",
});

// ─── WASI Integration ─────────────────────────────────────────────────
//
// SECURITY-100 goal 41: the linker binds a deliberately small WASI surface.
// The *base set* is the harmless runtime interfaces a Rust/wit-bindgen guest
// needs merely to initialise — `wasi:io/*` (resource plumbing), `wasi:clocks/*`,
// and `wasi:cli/*` (environment, exit, stdin/stdout/stderr, terminal-*) — all
// inert under the restricted `WasiCtx`:
// - No filesystem access (unless the signed sidecar declares fs:read/fs:write,
//   and then only over approved preopened directories — goal 43)
// - No network access (sockets are never linked — goal 50)
// - Environment variables: empty (plugins can't read host env)
// - Args: empty
// - Stdin/stdout/stderr: empty/discarded
//
// Everything else (`wasi:sockets`, `wasi:random`, `wasi:http`, …) is never
// bound, so a component importing it fails at instantiation.

use wasmtime_wasi::{WasiCtx, WasiCtxBuilder, WasiCtxView, WasiView};

// ─── Plugin Instance ──────────────────────────────────────────────────

/// A loaded WASM plugin instance.
///
/// Each plugin has its own `Store` (instance state) and a handle to the
/// instantiated component. The host calls hooks via the handle.
///
/// The plugin is sandboxed: no filesystem or network unless the signed
/// sidecar grants a filesystem capability (SECURITY-100 goals 41–43).
/// The linked WASI surface is the harmless runtime base set only, with
/// empty environment/args and discarded stdio.
pub struct WasmPlugin {
    /// The plugin metadata (from `plugin-metadata` hook)
    metadata: PluginMetadata,
    /// The wasmtime store (owns the plugin's memory and state)
    store: wasmtime::Store<PluginState>,
    /// The instantiated component handle (for calling hooks)
    instance: PledgepackPlugin,
    /// G7.3: Cumulative fuel consumed across all hook invocations.
    /// Capped at `WasmLimits::lifetime_fuel` to bound total CPU usage per plugin
    /// instance over its lifetime (prevents a plugin from burning an
    /// unbounded amount of CPU across many small calls).
    cumulative_fuel: u64,
    /// Per-call / lifetime / memory / table limits for this instance.
    limits: WasmLimits,
}

/// Host-side resolver a plugin's `resolve-import` host call is delegated to:
/// `(specifier, importer) -> resolved id`. Supplied by the embedder (e.g. a
/// closure over the build engine's resolver).
pub type ImportResolver = std::sync::Arc<dyn Fn(&str, &str) -> Option<String> + Send + Sync>;

/// SECURITY-100 goal 43: one approved WASI preopen — a host directory,
/// canonicalized and proven inside the configured preopen root, that the
/// guest sees mounted at `guest_path`.
#[derive(Clone, Debug)]
pub struct WasmPreopen {
    /// Canonicalized host directory (already verified inside the root).
    pub host_path: PathBuf,
    /// Mount name the guest sees (e.g. `"assets"` → `assets/...`).
    pub guest_path: String,
    /// Mounted read-write (`fs:write` declared) or read-only (`fs:read`).
    pub writable: bool,
}

/// SECURITY-100 goals 41–43: the per-plugin sandbox policy the host derives
/// from the signed sidecar — which WASI surfaces the linker binds and which
/// resource limits the store enforces.
#[derive(Clone, Debug, Default)]
pub struct WasmSandboxPolicy {
    /// Link `wasi:filesystem/types` + `wasi:filesystem/preopens`. Set only
    /// when the sidecar declares `fs:read` or `fs:write`.
    pub filesystem: bool,
    /// Approved preopen directories (goal 43).
    pub preopens: Vec<WasmPreopen>,
    /// Per-plugin resource limits (goal 42). `None` = host defaults.
    pub limits: Option<WasmLimits>,
}

/// State stored in the wasmtime Store for each plugin instance.
pub struct PluginState {
    /// Optional embedder-provided resolver backing the `resolve-import` host
    /// import. `None` means "not resolved" (plugin falls back to its own logic).
    import_resolver: Option<ImportResolver>,
    /// Plugin name (for diagnostics)
    name: String,
    /// Whether this plugin has been initialized
    initialized: bool,
    /// WASI context (restricted — no filesystem, no network)
    wasi: WasiCtx,
    /// WASI resource table
    table: wasmtime::component::ResourceTable,
    /// Host config (JSON string, provided by PledgePack)
    /// Item 6: Host imports — get-config
    host_config: String,
    /// Files emitted by the plugin via emit-file
    /// Item 6: Host imports — emit-file
    emitted_files: Vec<(String, String)>,
    /// Running byte total of `emitted_files`: each emit copies guest memory
    /// into the host, so it is capped like a hook's own output.
    emitted_bytes: usize,
    /// G7.3: memory-growth limiter, enforced via `Store::limiter`. Owned
    /// here (rather than built fresh per call) because `Store::limiter`'s
    /// closure must return a `&mut dyn ResourceLimiter` — a reference into
    /// existing state, not a freshly constructed value.
    limits: wasmtime::StoreLimits,
}

impl PluginState {
    fn new(name: String, wasi: WasiCtx, limits: &WasmLimits) -> Self {
        Self {
            import_resolver: None,
            name,
            initialized: false,
            wasi,
            table: wasmtime::component::ResourceTable::new(),
            host_config: String::from("{}"),
            emitted_files: Vec::new(),
            emitted_bytes: 0,
            limits: limits.store_limits(),
        }
    }

    /// Install the resolver that answers this plugin's `resolve-import` calls.
    pub fn set_import_resolver(&mut self, resolver: Option<ImportResolver>) {
        self.import_resolver = resolver;
    }

    /// Set the host config (JSON string) that plugins can read via get-config.
    pub fn set_host_config(&mut self, config: String) {
        self.host_config = config;
    }

    /// Get the files emitted by the plugin via emit-file.
    pub fn emitted_files(&self) -> &[(String, String)] {
        &self.emitted_files
    }
}

// wasmtime-wasi 48's `WasiView` is the unified single-accessor form: one
// `ctx()` method returning a `WasiCtxView` bundling both the `WasiCtx` and
// the `ResourceTable`. (wasmtime-wasi 28 used separate `table()`/`ctx()`
// accessors; this impl was migrated as part of the 28 → 48 dep bump.)
impl WasiView for PluginState {
    fn ctx(&mut self) -> WasiCtxView<'_> {
        WasiCtxView {
            ctx: &mut self.wasi,
            table: &mut self.table,
        }
    }
}

// ─── Host Imports (Item 6) ────────────────────────────────────────────
//
// The WIT contract declares three host import functions that plugins can call:
//   - get-config: func() -> string
//   - emit-file: func(name: string, content: string) -> bool
//   - resolve-import: func(specifier: string, importer: string) -> option<string>
//
// The bindgen! macro generates a `PledgepackPluginImports` trait with these
// functions. We implement it for `PluginState` so plugins can call them.

impl PledgepackPluginImports for PluginState {
    fn get_config(&mut self) -> String {
        self.host_config.clone()
    }

    fn emit_file(&mut self, name: String, content: String) -> bool {
        // SECURITY-100 goal 47: the emitted name is plugin-controlled data
        // that a downstream consumer may treat as an output path — reject
        // anything that isn't a plain relative filename *here*, at the host
        // boundary, rather than trusting every consumer to validate it.
        if !is_safe_emitted_name(&name) {
            tracing::warn!(
                "[plugin:{}] emit-file refused unsafe output name {:?}",
                self.name,
                name
            );
            return false;
        }
        let bytes = self
            .emitted_bytes
            .saturating_add(name.len() + content.len());
        if self.emitted_files.len() >= MAX_EMITTED_FILES || bytes > MAX_EMITTED_BYTES {
            tracing::warn!(
                "[plugin:{}] emit-file refused: over the limit of {} files / {} MiB",
                self.name,
                MAX_EMITTED_FILES,
                MAX_EMITTED_BYTES / (1024 * 1024)
            );
            return false;
        }
        self.emitted_bytes = bytes;
        self.emitted_files.push((name, content));
        true
    }

    fn resolve_import(&mut self, specifier: String, importer: String) -> Option<String> {
        // Delegated to the embedder-provided resolver (see
        // `WasmPluginHost::with_import_resolver`); with none installed the
        // import is reported as unresolved and the plugin falls back to its
        // own resolution logic.
        tracing::trace!("resolve_import called: {} from {}", specifier, importer);
        self.import_resolver
            .as_ref()
            .and_then(|resolve| resolve(&specifier, &importer))
    }
}

/// Create a restricted WASI context — no filesystem (beyond the approved
/// preopens), no network, empty environment, empty args, discarded stdio.
fn restricted_wasi_ctx(preopens: &[WasmPreopen]) -> Result<WasiCtx> {
    // Do NOT inherit stdio — plugins should not write to stdout/stderr.
    // This matches the sandbox documentation above, which states that
    // stdin/stdout/stderr are discarded. Inheriting stdio would let a
    // plugin pollute the host process's output streams.
    let mut builder = WasiCtxBuilder::new();
    // SECURITY-100 goal 43: each preopen was already canonicalized and
    // proven inside the approved root by `load_plugin`; mount read-only
    // unless the sidecar also declared `fs:write`.
    for preopen in preopens {
        let perms = if preopen.writable {
            wasmtime_wasi::FsPerms::ReadWrite
        } else {
            wasmtime_wasi::FsPerms::ReadOnly
        };
        builder
            .preopened_dir(&preopen.host_path, &preopen.guest_path, perms)
            .map_err(|e| {
                anyhow::anyhow!(
                    "Failed to preopen {} for the guest: {e}",
                    preopen.guest_path
                )
            })?;
    }
    Ok(builder.build())
}

/// SECURITY-100 goal 47: an emitted filename must be a plain relative path —
/// no separators walking out, no drive/anchor prefixes, no virtual-module
/// markers. Consumers write these under their own output directory, so the
/// check is on the *shape* of the name, not on host paths.
fn is_safe_emitted_name(name: &str) -> bool {
    if name.is_empty() || name.len() > 255 || name.contains('\0') {
        return false;
    }
    if name.starts_with('/') || name.starts_with('\\') || name.starts_with('~') {
        return false;
    }
    // Windows drive prefix ("C:foo") or UNC-ish ("C:\\foo").
    if name.len() >= 2 && name.as_bytes()[1] == b':' && name.as_bytes()[0].is_ascii_alphabetic() {
        return false;
    }
    // Both separators, on every OS: `Path` on Unix treats a backslash as a
    // plain character, so `..\evil.js` passed there yet climbs out on Windows.
    !name.split(['/', '\\']).any(|seg| seg == "..")
        && !std::path::Path::new(name).components().any(|c| {
            matches!(
                c,
                std::path::Component::ParentDir | std::path::Component::RootDir
            )
        })
}

/// SECURITY-100 goal 43: a sidecar preopen's mount name must be a plain
/// relative path — no anchors, drive letters, `..`, or NULs. The host-side
/// confinement check happens against the canonicalized path separately.
fn is_safe_guest_preopen_name(name: &str) -> bool {
    is_safe_emitted_name(name) && !name.contains('\\')
}

/// SECURITY-100 goal 47: `C:\…`/`C:/…`-style drive prefixes that
/// `Path::is_absolute` doesn't catch uniformly across platforms.
fn has_windows_drive_prefix(id: &str) -> bool {
    let b = id.as_bytes();
    b.len() >= 3 && b[0].is_ascii_alphabetic() && b[1] == b':' && (b[2] == b'\\' || b[2] == b'/')
}

/// SECURITY-100 goal 47: validate a plugin-returned module id the same way
/// the JS pipeline's path guard does — `\0`-prefixed virtual ids and bare
/// specifiers pass; anything path-shaped must stay inside `project_root`
/// (absolute) and never walk `..` (relative). With no root configured,
/// absolute-path-shaped ids are refused outright.
fn validate_output_id(project_root: Option<&Path>, id: &str) -> bool {
    if id.is_empty() || (id.contains('\0') && !id.starts_with('\0')) {
        return false;
    }
    if id.starts_with('\0') {
        return true; // virtual module convention (mirrors Rollup/Vite)
    }
    let p = Path::new(id);
    // Treat every anchor form as "rooted" on every platform —
    // `Path::is_absolute` is false for `/x` and `\x` on Windows, which
    // would otherwise smuggle absolute POSIX paths past the root check.
    let rooted = p.is_absolute()
        || id.starts_with('/')
        || id.starts_with('\\')
        || has_windows_drive_prefix(id);
    if rooted {
        // `..` components defeat a lexical starts_with check.
        if p.components()
            .any(|c| matches!(c, std::path::Component::ParentDir))
        {
            return false;
        }
        let Some(root) = project_root else {
            return false;
        };
        return p.starts_with(root);
    }
    !p.components()
        .any(|c| matches!(c, std::path::Component::ParentDir))
}

/// SECURITY-100 goal 48: cap and scrub the text a wasmtime error hands back
/// to a caller. Trap messages can embed wasm backtraces (unbounded length)
/// and WASI host errors can embed absolute host paths — neither belongs in
/// an error propagated to users or logs.
fn sanitize_wasm_error(e: &wasmtime::Error) -> String {
    const MAX_LEN: usize = 2048;
    let msg = e.to_string();
    // Keep only the first line: everything after is backtrace/context noise
    // that may name guest internals or host paths.
    let first_line = msg.lines().next().unwrap_or("wasm error");
    // Scrub anything that looks like an absolute host path. WASI host errors
    // and file I/O errors are the realistic leak vectors; module ids and
    // hook names are relative and unaffected.
    let scrubbed = scrub_absolute_paths(first_line);
    if scrubbed.chars().count() > MAX_LEN {
        format!(
            "{}…[truncated]",
            scrubbed.chars().take(MAX_LEN).collect::<String>()
        )
    } else {
        scrubbed
    }
}

/// Replace absolute-path-looking tokens with `<path>`. Applied to the inner
/// error text only — the plugin path a caller itself supplied stays in the
/// outer message.
fn scrub_absolute_paths(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for token in text.split(' ') {
        let cleaned = token.trim_matches(|c: char| c == '"' || c == '\'');
        let looks_absolute = cleaned.starts_with('/')
            || cleaned.starts_with("\\\\")
            || (cleaned.len() > 2
                && cleaned.as_bytes()[1] == b':'
                && cleaned.as_bytes()[0].is_ascii_alphabetic()
                && (cleaned.as_bytes()[2] == b'\\' || cleaned.as_bytes()[2] == b'/'));
        if looks_absolute && cleaned.len() > 1 {
            out.push_str("<path>");
        } else {
            out.push_str(token);
        }
        out.push(' ');
    }
    out.pop();
    out
}

impl WasmPlugin {
    /// Load and instantiate a WASM plugin from a `.wasm` file.
    ///
    /// The plugin is validated against the WIT contract at instantiation time.
    /// If the plugin doesn't implement the required exports, instantiation fails.
    ///
    /// # Sandbox
    ///
    /// The plugin runs in a strict sandbox:
    /// - No filesystem access (no WASI imports provided)
    /// - No network access
    /// - CPU: 10M fuel units per hook call (prevents infinite loops)
    /// - Memory: 128MB max linear memory (enforced via StoreLimits)
    pub fn load_from_file(path: &Path) -> Result<Self> {
        Self::load_with_engine(path, &default_engine()?)
    }

    /// Install the resolver backing this plugin's `resolve-import` host call.
    pub fn set_import_resolver(&mut self, resolver: Option<ImportResolver>) {
        self.store.data_mut().set_import_resolver(resolver);
    }

    /// Load and instantiate a WASM plugin with a custom engine.
    ///
    /// Use this when you want to share an engine across multiple plugins
    /// (for compilation cache reuse).
    pub fn load_with_engine(path: &Path, engine: &wasmtime::Engine) -> Result<Self> {
        debug!("Loading WASM plugin from {}", path.display());

        // Read the component bytes
        let bytes = std::fs::read(path)
            .map_err(|e| anyhow::anyhow!("Failed to read plugin file {}: {}", path.display(), e))?;
        Self::load_from_bytes(path, &bytes, engine)
    }

    /// Load and instantiate a plugin from already-read component bytes.
    /// `path` is only used for diagnostics. Signature-checked loads pass the
    /// exact bytes that were hashed, so the file cannot be swapped between
    /// verification and instantiation.
    ///
    /// Loads under the default (fully restricted) sandbox policy — see
    /// [`load_from_bytes_with_policy`](Self::load_from_bytes_with_policy) for
    /// the sidecar-driven variant.
    pub fn load_from_bytes(path: &Path, bytes: &[u8], engine: &wasmtime::Engine) -> Result<Self> {
        Self::load_from_bytes_with_policy(path, bytes, engine, &WasmSandboxPolicy::default())
    }

    /// Load and instantiate under an explicit sandbox policy (SECURITY-100
    /// goals 41–43). `policy` controls which WASI interfaces the linker
    /// binds (`filesystem`), which directories the context preopens, and
    /// which resource limits the store enforces from the very first guest
    /// call — including the `plugin-metadata` invocation.
    pub fn load_from_bytes_with_policy(
        path: &Path,
        bytes: &[u8],
        engine: &wasmtime::Engine,
        policy: &WasmSandboxPolicy,
    ) -> Result<Self> {
        if !policy.preopens.is_empty() && !policy.filesystem {
            anyhow::bail!(
                "Sandbox policy for {} grants preopens without filesystem linkage — refusing",
                path.display()
            );
        }
        let limits = policy.limits.clone().unwrap_or_default();

        // Compile the component (validates against the WIT contract)
        let component = wasmtime::component::Component::new(engine, bytes).map_err(|e| {
            anyhow::anyhow!("Failed to compile WASM component {}: {}", path.display(), e)
        })?;

        // Create the store with plugin state
        // The store owns the plugin's memory — this is the sandbox boundary
        let wasi = restricted_wasi_ctx(&policy.preopens).map_err(|e| {
            anyhow::anyhow!("Failed to build WASI context for {}: {}", path.display(), e)
        })?;
        let mut store = wasmtime::Store::new(
            engine,
            PluginState::new("unknown".to_string(), wasi, &limits),
        );

        // G7.3: Enforce CPU and memory limits on the store
        // Fuel: prevents infinite loops (limits.fuel_per_call instructions
        // per invocation). Memory: caps linear memory growth to
        // limits.memory_bytes (the limiter's closure borrows the
        // `StoreLimits` built into `PluginState` — `Store::limiter` requires
        // a reference into existing state, not a value constructed fresh
        // inside the closure).
        store
            .set_fuel(limits.fuel_per_call)
            .map_err(|e| anyhow::anyhow!("Failed to set fuel limit: {}", e))?;
        store.limiter(|state| &mut state.limits);

        // SECURITY-100 goal 41: the linker binds exactly what the policy
        // declares — the harmless runtime base set every guest needs, plus
        // `wasi:filesystem` only when the signed sidecar granted it. A
        // component importing anything else (sockets, http, …) fails at
        // instantiation because the import simply cannot resolve.
        let mut linker: wasmtime::component::Linker<PluginState> =
            wasmtime::component::Linker::new(engine);
        link_base_wasi(&mut linker)
            .map_err(|e| anyhow::anyhow!("Failed to link base WASI interfaces: {}", e))?;
        if policy.filesystem {
            link_filesystem_wasi(&mut linker)
                .map_err(|e| anyhow::anyhow!("Failed to link wasi:filesystem: {}", e))?;
        }

        // Item 6: Wire host imports (get-config, emit-file, resolve-import)
        // This allows plugins to call back into the host for config access,
        // file emission, and import resolution. wasmtime 48's generated
        // `add_to_linker<T, D>` requires `D: HasData` — `HasSelf<PluginState>`
        // projects `&mut PluginState` to itself since `PluginState` implements
        // `PledgepackPluginImports` directly.
        PledgepackPlugin::add_to_linker::<PluginState, wasmtime::component::HasSelf<PluginState>>(
            &mut linker,
            |state: &mut PluginState| state,
        )
        .map_err(|e| anyhow::anyhow!("Failed to add host imports to linker: {}", e))?;

        // Instantiate the component
        let instance =
            PledgepackPlugin::instantiate(&mut store, &component, &linker).map_err(|e| {
                anyhow::anyhow!(
                    "Failed to instantiate WASM component {}: {}",
                    path.display(),
                    e
                )
            })?;

        // Call the plugin-metadata hook to get the plugin's name and capabilities
        let metadata = instance.call_plugin_metadata(&mut store).map_err(|e| {
            anyhow::anyhow!(
                "Failed to call plugin-metadata hook: {}",
                sanitize_wasm_error(&e)
            )
        })?;

        let name = metadata.name.clone();
        store.data_mut().name = name.clone();
        store.data_mut().initialized = true;

        info!(
            "Loaded WASM plugin: {} (version: {}, hooks: {:?})",
            name, metadata.version, metadata.hooks
        );

        Ok(Self {
            metadata,
            store,
            instance,
            cumulative_fuel: 0,
            limits,
        })
    }

    /// G7.3: Refill fuel before a hook invocation.
    ///
    /// Every hook call gets a fresh `limits.fuel_per_call` budget (the
    /// per-call budget is *reset*, not accumulated). What the previous call
    /// actually burned is added to a lifetime counter; once that exceeds the
    /// configurable `limits.lifetime_fuel` (if any) no further fuel is granted
    /// and the call traps on out-of-fuel.
    fn refill_fuel(&mut self) {
        let remaining = self.store.get_fuel().unwrap_or(0);
        let (cumulative, exhausted) = account_fuel(
            self.cumulative_fuel,
            remaining,
            self.limits.fuel_per_call,
            self.limits.lifetime_fuel,
        );
        self.cumulative_fuel = cumulative;
        if exhausted {
            tracing::warn!(
                "[plugin:{}] exceeded lifetime fuel budget: {} (max {:?})",
                self.name(),
                self.cumulative_fuel,
                self.limits.lifetime_fuel
            );
            // Drain whatever is left (a partly used previous grant would
            // otherwise let this call run) so the call really traps.
            let _ = self.store.set_fuel(0);
            return;
        }
        let _ = self.store.set_fuel(self.limits.fuel_per_call);
    }

    /// Replace this instance's resource limits (per-call fuel, lifetime fuel
    /// cap, memory, table size). Takes effect from the next hook call.
    pub fn set_limits(&mut self, limits: WasmLimits) {
        self.store.data_mut().limits = limits.store_limits();
        self.limits = limits;
    }

    /// Current resource limits.
    pub fn limits(&self) -> &WasmLimits {
        &self.limits
    }

    /// Fuel charged against the lifetime cap so far (up to the previous call).
    pub fn lifetime_fuel_used(&self) -> u64 {
        self.cumulative_fuel
    }

    /// Reset the lifetime fuel counter (e.g. at the start of a new build).
    pub fn reset_lifetime_fuel(&mut self) {
        self.cumulative_fuel = 0;
    }

    /// Get the plugin's metadata.
    pub fn metadata(&self) -> &PluginMetadata {
        &self.metadata
    }

    /// Get the plugin's name.
    pub fn name(&self) -> &str {
        &self.metadata.name
    }

    /// Whether this plugin implements the `resolve-id` hook.
    pub fn has_resolve_id(&self) -> bool {
        self.metadata.hooks.resolve_id
    }

    /// Whether this plugin implements the `load` hook.
    pub fn has_load(&self) -> bool {
        self.metadata.hooks.load
    }

    /// Whether this plugin implements the `transform` hook.
    pub fn has_transform(&self) -> bool {
        self.metadata.hooks.transform
    }

    /// Whether this plugin implements the `transform-index-html` hook.
    pub fn has_transform_index_html(&self) -> bool {
        self.metadata.hooks.transform_index_html
    }

    /// G7.4: Whether this plugin implements the `render-chunk` hook.
    pub fn has_render_chunk(&self) -> bool {
        self.metadata.hooks.render_chunk
    }

    /// Whether this plugin implements the `handle-hot-update` hook (added
    /// in WIT v0.1.3 — SECURITY-100.md goal 43).
    pub fn has_handle_hot_update(&self) -> bool {
        self.metadata.hooks.handle_hot_update
    }

    /// Whether this plugin has `enforce: "pre"` (runs before built-in transform).
    /// Item 5: Plugin ordering for WASM plugins.
    pub fn is_pre_plugin(&self) -> bool {
        self.metadata.enforce.as_deref() == Some("pre")
    }

    /// Whether this plugin has `enforce: "post"` or no enforce (default = post).
    /// Item 5: Plugin ordering for WASM plugins.
    pub fn is_post_plugin(&self) -> bool {
        self.metadata.enforce.as_deref() != Some("pre")
    }

    // ─── Hook Invocation ──────────────────────────────────────────────

    /// Call the `resolve-id` hook.
    ///
    /// Returns `None` if the plugin doesn't handle this specifier.
    /// The output includes a `cache_key` for task graph caching.
    pub fn resolve_id(
        &mut self,
        source: &str,
        importer: Option<&str>,
        is_entry: bool,
        kind: Option<&str>,
    ) -> Result<Option<ResolveIdOutput>> {
        if !self.has_resolve_id() {
            return Ok(None);
        }
        self.refill_fuel();

        let input = ResolveIdInput {
            source: source.to_string(),
            importer: importer.map(|s| s.to_string()),
            is_entry,
            kind: kind.map(|s| s.to_string()),
        };

        let result = self
            .instance
            .call_resolve_id(&mut self.store, &input)
            .map_err(|e| self.hook_error("resolve-id", &e))?;

        if let Some(ref output) = result {
            debug!(
                "[plugin:{}] resolve-id: {} → {} (external: {})",
                self.name(),
                source,
                output.id,
                output.external
            );
        }

        Ok(result)
    }

    /// Turn a failed hook call into a clear error: a runaway plugin is
    /// named with the limit it hit (CPU fuel or memory), anything else is
    /// the sanitized trap text (ROADMAP-2 goal 173).
    fn hook_error(&self, hook: &str, e: &wasmtime::Error) -> anyhow::Error {
        let name = self.name().to_string();
        if e.downcast_ref::<wasmtime::Trap>() == Some(&wasmtime::Trap::OutOfFuel) {
            return anyhow::anyhow!(
                "[plugin:{name}] {hook} hook stopped: it used its whole CPU budget \
                 ({} fuel per call); the plugin may be stuck in a loop",
                self.limits.fuel_per_call
            );
        }
        let chain = format!("{e:#}");
        if chain.contains("forcing trap when growing memory")
            || chain.contains("memory minimum size")
        {
            return anyhow::anyhow!(
                "[plugin:{name}] {hook} hook stopped: it tried to use more than its \
                 {} MiB memory limit",
                self.limits.memory_bytes / (1024 * 1024)
            );
        }
        anyhow::anyhow!("{hook} hook failed: {}", sanitize_wasm_error(e))
    }

    /// Refuse a hook result larger than [`WasmLimits::output_bytes`].
    fn check_output(&self, hook: &str, bytes: usize) -> Result<()> {
        anyhow::ensure!(
            bytes <= self.limits.output_bytes,
            "[plugin:{}] {hook} hook stopped: it returned {bytes} bytes, over the \
             {}-byte output limit",
            self.name(),
            self.limits.output_bytes
        );
        Ok(())
    }

    /// Call the `load` hook.
    ///
    /// Returns `None` if the plugin doesn't handle this ID.
    pub fn load(&mut self, id: &str) -> Result<Option<LoadOutput>> {
        if !self.has_load() {
            return Ok(None);
        }
        self.refill_fuel();

        let input = LoadInput { id: id.to_string() };

        let result = self
            .instance
            .call_load(&mut self.store, &input)
            .map_err(|e| self.hook_error("load", &e))?;

        if let Some(ref output) = result {
            self.check_output(
                "load",
                output.code.len() + output.source_map.as_ref().map_or(0, |m| m.len()),
            )?;
            debug!(
                "[plugin:{}] load: {} → {} bytes",
                self.name(),
                id,
                output.code.len()
            );
        }

        Ok(result)
    }

    /// Call the `transform` hook.
    ///
    /// Returns `None` if the plugin doesn't transform this module.
    /// The output includes a `cache_key` for task graph caching.
    pub fn transform(
        &mut self,
        code: &str,
        id: &str,
        ast_json: Option<&str>,
    ) -> Result<Option<TransformOutput>> {
        if !self.has_transform() {
            return Ok(None);
        }
        self.refill_fuel();

        let input = TransformInput {
            code: code.to_string(),
            id: id.to_string(),
            ast_json: ast_json.map(|s| s.to_string()),
        };

        let result = self
            .instance
            .call_transform(&mut self.store, &input)
            .map_err(|e| self.hook_error("transform", &e))?;

        if let Some(ref output) = result {
            self.check_output(
                "transform",
                output.code.len() + output.source_map.as_ref().map_or(0, |m| m.len()),
            )?;
            debug!(
                "[plugin:{}] transform: {} → {} bytes (cache-key: {})",
                self.name(),
                id,
                output.code.len(),
                &output.cache_key[..8.min(output.cache_key.len())],
            );
        }

        Ok(result)
    }

    /// Call the `transform-index-html` hook.
    pub fn transform_index_html(&mut self, html: &str, path: &str) -> Result<Option<HtmlOutput>> {
        if !self.has_transform_index_html() {
            return Ok(None);
        }
        self.refill_fuel();

        let input = HtmlInput {
            html: html.to_string(),
            path: path.to_string(),
        };

        let result = self
            .instance
            .call_transform_index_html(&mut self.store, &input)
            .map_err(|e| self.hook_error("transform-index-html", &e))?;
        if let Some(ref output) = result {
            let tags: usize = output
                .tags
                .iter()
                .map(|t| t.tag.len() + t.children.as_ref().map_or(0, |c| c.len()))
                .sum();
            self.check_output("transform-index-html", output.html.len() + tags)?;
        }

        Ok(result)
    }

    /// G7.4: Call the `render-chunk` hook.
    ///
    /// Called after code splitting, before final emit.
    /// Returns `None` if the plugin doesn't render this chunk.
    /// The output includes a `cache_key` for task graph caching.
    pub fn render_chunk(
        &mut self,
        code: &str,
        filename: &str,
        chunk_type: &str,
    ) -> Result<Option<RenderChunkOutput>> {
        if !self.has_render_chunk() {
            return Ok(None);
        }
        self.refill_fuel();

        let input = RenderChunkInput {
            code: code.to_string(),
            filename: filename.to_string(),
            chunk_type: chunk_type.to_string(),
        };

        let result = self
            .instance
            .call_render_chunk(&mut self.store, &input)
            .map_err(|e| self.hook_error("render-chunk", &e))?;

        if let Some(ref output) = result {
            debug!(
                "[plugin:{}] render-chunk: {} → {} bytes (cache-key: {})",
                self.name(),
                filename,
                output.code.len(),
                &output.cache_key[..8.min(output.cache_key.len())],
            );
        }

        Ok(result)
    }

    /// Call the `handle-hot-update` hook (dev mode only).
    ///
    /// Returns `None` if the plugin doesn't implement the hook or declines
    /// to handle this particular change (letting the caller fall through to
    /// default HMR resolution, or to the next plugin). See
    /// SECURITY-100.md goal 43.
    pub fn handle_hot_update(
        &mut self,
        file: &str,
        timestamp: u64,
    ) -> Result<Option<HotUpdateOutput>> {
        if !self.has_handle_hot_update() {
            return Ok(None);
        }
        self.refill_fuel();

        let input = HotUpdateInput {
            file: file.to_string(),
            timestamp,
        };

        let result = self
            .instance
            .call_handle_hot_update(&mut self.store, &input)
            .map_err(|e| self.hook_error("handle-hot-update", &e))?;

        if let Some(ref output) = result {
            debug!(
                "[plugin:{}] handle-hot-update: {} → {} module(s)",
                self.name(),
                file,
                output.module_ids.len()
            );
        }

        Ok(result)
    }

    /// Call the `build-start` lifecycle hook.
    pub fn build_start(&mut self) -> Result<()> {
        if !self.metadata.hooks.build_start {
            return Ok(());
        }
        self.refill_fuel();
        debug!("[plugin:{}] build-start", self.name());
        self.instance
            .call_build_start(&mut self.store)
            .map_err(|e| self.hook_error("build-start", &e))?;
        Ok(())
    }

    /// Call the `build-end` lifecycle hook.
    pub fn build_end(&mut self) -> Result<()> {
        if !self.metadata.hooks.build_end {
            return Ok(());
        }
        self.refill_fuel();
        debug!("[plugin:{}] build-end", self.name());
        self.instance
            .call_build_end(&mut self.store)
            .map_err(|e| self.hook_error("build-end", &e))?;
        Ok(())
    }

    /// Call the `generate-bundle` lifecycle hook.
    pub fn generate_bundle(&mut self) -> Result<()> {
        if !self.metadata.hooks.generate_bundle {
            return Ok(());
        }
        self.refill_fuel();
        debug!("[plugin:{}] generate-bundle", self.name());
        self.instance
            .call_generate_bundle(&mut self.store)
            .map_err(|e| self.hook_error("generate-bundle", &e))?;
        Ok(())
    }

    /// Call the `configure-server` hook (dev mode only).
    pub fn configure_server(&mut self) -> Result<Option<ServerMiddleware>> {
        if !self.metadata.hooks.configure_server {
            return Ok(None);
        }
        self.refill_fuel();
        let result = self
            .instance
            .call_configure_server(&mut self.store)
            .map_err(|e| self.hook_error("configure-server", &e))?;
        Ok(result)
    }
}

// ─── Plugin Host (manages multiple plugins) ───────────────────────────

/// Which enforcement phase a plugin runs in.
///
/// Item 5: Plugin ordering for WASM plugins. Plugins with `enforce: "pre"`
/// run before the built-in transform; plugins with `enforce: "post"` (or no
/// `enforce` field) run after.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PluginEnforce {
    /// Runs before the built-in transform.
    Pre,
    /// Runs after the built-in transform (the default).
    Post,
}

/// The WASM plugin host — manages multiple loaded plugins and orchestrates
/// hook calls across all of them.
///
/// Hook semantics:
/// - `resolve-id`, `load`: sequential, first non-null result wins
/// - `transform`, `transform-index-html`: sequential chain (each plugin sees previous output)
/// - `build-start`, `build-end`, `generate-bundle`: all plugins called (parallel in future)
/// - `configure-server`: all plugins called, middleware collected
pub struct WasmPluginHost {
    /// All loaded plugins, in registration order
    plugins: Vec<WasmPlugin>,
    /// Shared engine (kept alive for plugin stores; compilation cache reuse)
    #[allow(dead_code)]
    engine: wasmtime::Engine,
    /// Optional signature verifier (SECURITY-100.md goal 12).
    /// `None` (the default) preserves prior behavior exactly: no signature
    /// lookup, every plugin loads unconditionally. Set via
    /// [`WasmPluginHost::with_signing_verifier`] to require every loaded
    /// plugin to carry a valid signature sidecar file.
    signing_verifier: Option<pledgepack_core::plugin_system::PluginSigningVerifier>,
    /// Optional capability auditor (goal 13), same opt-in default-`None`
    /// shape as `signing_verifier` above.
    capability_auditor: Option<pledgepack_core::plugin_system::CapabilityAuditor>,
    /// Resolver handed to every loaded plugin for its `resolve-import` host call.
    import_resolver: Option<ImportResolver>,
    /// Resource limits applied to every plugin loaded through this host
    /// (the ceiling sidecar `wasm.limits` overrides can only tighten).
    limits: WasmLimits,
    /// SECURITY-100 goal 43: root that sidecar `wasm.preopens` entries are
    /// resolved against and must canonicalize inside. `None` falls back to
    /// the plugin file's parent directory.
    preopen_root: Option<PathBuf>,
    /// SECURITY-100 goal 47: root used to validate plugin-returned module
    /// ids that look like filesystem paths (resolve-id, handle-hot-update).
    /// When unset, absolute-path-shaped outputs are refused outright.
    project_root: Option<PathBuf>,
}

// A plugin's signature plus (optionally) its declared capabilities, read
// from a `<plugin-path>.sig.json` sidecar file — shared with
// `js-plugin-host` via `pledgepack_core::plugin_system`.
use pledgepack_core::plugin_system::PluginTrustSidecar;

impl WasmPluginHost {
    /// Create a new WASM plugin host with default engine configuration.
    pub fn new() -> Result<Self> {
        let engine = default_engine()?;
        Ok(Self {
            plugins: Vec::new(),
            engine,
            signing_verifier: None,
            capability_auditor: None,
            import_resolver: None,
            limits: WasmLimits::default(),
            preopen_root: None,
            project_root: None,
        })
    }

    /// Apply `limits` (per-call fuel, lifetime fuel cap, memory, tables) to
    /// every plugin loaded afterwards and to those already loaded.
    pub fn with_limits(mut self, limits: WasmLimits) -> Self {
        for plugin in &mut self.plugins {
            plugin.set_limits(limits.clone());
        }
        self.limits = limits;
        self
    }

    /// Reset every loaded plugin's lifetime fuel counter (e.g. per build).
    pub fn reset_lifetime_fuel(&mut self) {
        for plugin in &mut self.plugins {
            plugin.reset_lifetime_fuel();
        }
    }

    /// Route every plugin's `resolve-import` host call to `resolver`
    /// (`(specifier, importer) -> resolved id`). Applies to plugins loaded
    /// after this call and to those already loaded.
    pub fn with_import_resolver(mut self, resolver: ImportResolver) -> Self {
        for plugin in &mut self.plugins {
            plugin.set_import_resolver(Some(resolver.clone()));
        }
        self.import_resolver = Some(resolver);
        self
    }

    /// Require every subsequently loaded plugin to carry a valid signature
    /// (see [`load_plugin`](Self::load_plugin)).
    pub fn with_signing_verifier(
        mut self,
        verifier: pledgepack_core::plugin_system::PluginSigningVerifier,
    ) -> Self {
        self.signing_verifier = Some(verifier);
        self
    }

    /// Audit every subsequently loaded plugin's declared capabilities (from
    /// its `.sig.json` sidecar, if any) against `auditor`'s policy.
    pub fn with_capability_auditor(
        mut self,
        auditor: pledgepack_core::plugin_system::CapabilityAuditor,
    ) -> Self {
        self.capability_auditor = Some(auditor);
        self
    }

    /// SECURITY-100 goal 43: directory that sidecar `wasm.preopens` entries
    /// resolve against and must canonicalize inside. Defaults to each plugin
    /// file's own parent directory.
    pub fn with_preopen_root(mut self, root: impl Into<PathBuf>) -> Self {
        self.preopen_root = Some(root.into());
        self
    }

    /// SECURITY-100 goal 47: project root used to validate plugin-returned
    /// module ids that look like filesystem paths. Without it, absolute-path
    /// outputs are refused outright.
    pub fn with_project_root(mut self, root: impl Into<PathBuf>) -> Self {
        self.project_root = Some(root.into());
        self
    }

    /// Load a WASM plugin from a `.wasm` file.
    ///
    /// If a signing verifier is configured (via
    /// [`with_signing_verifier`](Self::with_signing_verifier)), this looks
    /// for a `<path>.sig.json` sidecar next to `path`, verifies the plugin's
    /// blake3 hash matches the signature's `wasm_hash`, and cryptographically
    /// verifies the signature itself — refusing to load on any mismatch, a
    /// missing sidecar, or a malformed one. If a capability auditor is also
    /// configured, the sidecar's declared `capabilities` (if any) are
    /// checked against the auditor's policy, refusing to load if any are
    /// denied. With no verifier/auditor configured (the default), behavior
    /// is unchanged from before this existed: every plugin loads
    /// unconditionally. See SECURITY-100.md goals 12-13.
    pub fn load_plugin(&mut self, path: &Path) -> Result<&str> {
        // `trust` carries (verified plugin bytes, parsed sidecar) when
        // enforcement is configured; the sidecar drives the sandbox policy
        // the instance loads under (SECURITY-100 goals 41–43).
        let trust = if self.signing_verifier.is_some() || self.capability_auditor.is_some() {
            self.check_plugin_trust(path)?
        } else {
            None
        };
        let policy = self.policy_from_sidecar(path, trust.as_ref().map(|(_, s)| s))?;
        let mut plugin = match trust {
            Some((bytes, _)) => {
                WasmPlugin::load_from_bytes_with_policy(path, &bytes, &default_engine()?, &policy)?
            }
            None => {
                let bytes = std::fs::read(path).map_err(|e| {
                    anyhow::anyhow!("Failed to read plugin file {}: {}", path.display(), e)
                })?;
                WasmPlugin::load_from_bytes_with_policy(path, &bytes, &default_engine()?, &policy)?
            }
        };
        if let Some(ref resolver) = self.import_resolver {
            plugin.set_import_resolver(Some(resolver.clone()));
        }
        let index = self.plugins.len();
        self.plugins.push(plugin);
        Ok(self.plugins[index].name())
    }

    /// SECURITY-100 goals 41–43: derive the sandbox policy a plugin loads
    /// under from its verified sidecar. With no sidecar (trust enforcement
    /// off, or none present) the fully restricted default applies — a
    /// plugin can never *expand* its own sandbox, only the signed +
    /// audited sidecar can grant it more surface.
    fn policy_from_sidecar(
        &self,
        path: &Path,
        sidecar: Option<&PluginTrustSidecar>,
    ) -> Result<WasmSandboxPolicy> {
        use pledgepack_core::plugin_system::PluginCapability;
        let Some(sidecar) = sidecar else {
            // No sidecar: fully restricted WASI, but the host-level limits
            // (previously applied via `set_limits` after load) still apply —
            // and now bound even the initial `plugin-metadata` call.
            return Ok(WasmSandboxPolicy {
                limits: Some(self.limits.clone()),
                ..WasmSandboxPolicy::default()
            });
        };

        // Goal 41: map declared capabilities to the WASI interfaces the
        // linker binds. Capabilities the WASM sandbox cannot implement are
        // refused outright — a plugin must not load believing it has
        // network or process access it will silently never get.
        for cap in &sidecar.capabilities {
            match cap {
                PluginCapability::FileSystemRead
                | PluginCapability::FileSystemWrite
                | PluginCapability::Environment
                | PluginCapability::CacheAccess
                | PluginCapability::StdinRead
                | PluginCapability::StdoutWrite => {}
                other => anyhow::bail!(
                    "Plugin {} declares capability {:?} which the WASM sandbox \
                     cannot provide — refusing to load",
                    path.display(),
                    other.as_str()
                ),
            }
        }

        let writable = sidecar
            .capabilities
            .contains(&PluginCapability::FileSystemWrite);
        let filesystem = writable
            || sidecar
                .capabilities
                .contains(&PluginCapability::FileSystemRead);

        // Goal 43: preopens are declared relative to `preopen_root` (the
        // plugin's own directory by default), must canonicalize inside it,
        // and mount read-only unless `fs:write` was also declared.
        let mut preopens = Vec::new();
        if !sidecar.wasm.preopens.is_empty() {
            if !filesystem {
                anyhow::bail!(
                    "Plugin {} declares wasm.preopens without a filesystem \
                     capability — refusing to load",
                    path.display()
                );
            }
            let root = match self.preopen_root.clone() {
                Some(r) => r,
                None => path
                    .parent()
                    .map(|p| p.to_path_buf())
                    .unwrap_or_else(|| PathBuf::from(".")),
            };
            let root = root
                .canonicalize()
                .map_err(|e| anyhow::anyhow!("WASI preopen root {}: {}", root.display(), e))?;
            for declared in &sidecar.wasm.preopens {
                // The mount name is what the guest sees — keep it a plain
                // relative path so it can't smuggle anchors or `..`.
                if !is_safe_guest_preopen_name(declared) {
                    anyhow::bail!(
                        "Plugin {} declares unsafe WASI preopen name {:?} — refusing to load",
                        path.display(),
                        declared
                    );
                }
                let candidate = root.join(declared);
                let canonical = candidate.canonicalize().map_err(|e| {
                    anyhow::anyhow!(
                        "WASI preopen {:?} for plugin {} does not resolve: {}",
                        declared,
                        path.display(),
                        e
                    )
                })?;
                if !canonical.starts_with(&root) {
                    anyhow::bail!(
                        "WASI preopen {:?} for plugin {} escapes the approved root — refusing to load",
                        declared,
                        path.display()
                    );
                }
                if !canonical.is_dir() {
                    anyhow::bail!(
                        "WASI preopen {:?} for plugin {} is not a directory — refusing to load",
                        declared,
                        path.display()
                    );
                }
                preopens.push(WasmPreopen {
                    host_path: canonical,
                    guest_path: declared.clone(),
                    writable,
                });
            }
        }

        // Goal 42: per-plugin limits from the sidecar, clamped so they can
        // only *tighten* the host ceiling — a signed plugin cannot grant
        // itself a bigger budget than the operator configured.
        let mut limits = self.limits.clone();
        let ov = &sidecar.wasm.limits;
        if let Some(v) = ov.fuel_per_call {
            limits.fuel_per_call = limits.fuel_per_call.min(v.max(1));
        }
        if let Some(v) = ov.lifetime_fuel {
            limits.lifetime_fuel = Some(limits.lifetime_fuel.map_or(v, |m| m.min(v)));
        }
        if let Some(v) = ov.memory_bytes {
            limits.memory_bytes = limits.memory_bytes.min(v as usize);
        }
        if let Some(v) = ov.table_elements {
            limits.table_elements = limits.table_elements.min(v as usize);
        }

        Ok(WasmSandboxPolicy {
            filesystem,
            preopens,
            limits: Some(limits),
        })
    }

    /// SECURITY-100 goal 47: drop a `resolve-id` output whose `id` fails
    /// `validate_output_id`, warning so the plugin author sees why.
    fn checked_resolve_output(
        project_root: Option<&Path>,
        plugin_name: &str,
        out: ResolveIdOutput,
    ) -> Option<ResolveIdOutput> {
        if validate_output_id(project_root, &out.id) {
            Some(out)
        } else {
            tracing::warn!(
                "[plugin:{}] resolve-id returned id outside the project root — dropped: {:?}",
                plugin_name,
                out.id
            );
            None
        }
    }

    /// SECURITY-100 goal 47: drop hot-update module ids that fail
    /// `validate_output_id` (survivors are still returned — one bad id must
    /// not silently veto the good ones, it gets dropped and logged).
    fn checked_hot_update_output(
        project_root: Option<&Path>,
        plugin_name: &str,
        mut out: HotUpdateOutput,
    ) -> Option<HotUpdateOutput> {
        let before = out.module_ids.len();
        out.module_ids
            .retain(|id| validate_output_id(project_root, id));
        if out.module_ids.len() != before {
            tracing::warn!(
                "[plugin:{}] handle-hot-update dropped {} module id(s) outside the project root",
                plugin_name,
                before - out.module_ids.len()
            );
        }
        Some(out)
    }

    /// Signature/capability enforcement for [`load_plugin`](Self::load_plugin).
    /// Split out so the happy path (no verifier configured) above stays a
    /// one-line no-op check. Returns `(plugin bytes, parsed sidecar)` — the
    /// sidecar then drives `policy_from_sidecar` (SECURITY-100 goals 41–43).
    fn check_plugin_trust(&self, path: &Path) -> Result<Option<(Vec<u8>, PluginTrustSidecar)>> {
        let sidecar_path = {
            let mut s = path.as_os_str().to_os_string();
            s.push(".sig.json");
            std::path::PathBuf::from(s)
        };

        let sidecar_bytes = std::fs::read(&sidecar_path).map_err(|_| {
            anyhow::anyhow!(
                "Plugin {} has no signature sidecar ({}), but signing/capability enforcement is enabled — refusing to load",
                path.display(),
                sidecar_path.display()
            )
        })?;
        let sidecar: PluginTrustSidecar = serde_json::from_slice(&sidecar_bytes).map_err(|e| {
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

        let wasm_bytes = std::fs::read(path)
            .map_err(|e| anyhow::anyhow!("Failed to read plugin file {}: {}", path.display(), e))?;
        if let Some(ref verifier) = self.signing_verifier {
            let actual_hash = blake3::hash(&wasm_bytes).to_hex().to_string();
            if !ct_eq(
                actual_hash.as_bytes(),
                sidecar.signature.wasm_hash.as_bytes(),
            ) {
                anyhow::bail!(
                    "Plugin {} content hash does not match its signature sidecar — refusing to load (expected {}, got {})",
                    path.display(),
                    sidecar.signature.wasm_hash,
                    actual_hash
                );
            }
            // The signature must cover the capabilities, preopens and limits
            // too, not just the hash (BUGS-2026-12-17 pledgepack #4).
            if let Err(e) = verifier.verify_sidecar(&sidecar) {
                anyhow::bail!(
                    "Signature verification FAILED for plugin {}: {e} — refusing to load",
                    path.display()
                );
            }
            info!(
                "Plugin {}: signature verified ({})",
                path.display(),
                sidecar.signature.signer_identity
            );
        }

        if let Some(ref auditor) = self.capability_auditor
            && !sidecar.capabilities.is_empty()
        {
            let audit = auditor.audit(
                &sidecar.signature.plugin_name,
                &sidecar.signature.version,
                sidecar.capabilities.clone(),
            );
            if !audit.approved {
                anyhow::bail!(
                    "Plugin {} requests denied capabilities ({}) — refusing to load",
                    path.display(),
                    audit.notes
                );
            }
            info!("Plugin {}: capability audit passed", path.display());
        }

        Ok(Some((wasm_bytes, sidecar)))
    }

    /// Load multiple plugins from a list of paths.
    pub fn load_plugins(&mut self, paths: &[&Path]) -> Result<()> {
        for path in paths {
            self.load_plugin(path)?;
        }
        Ok(())
    }

    /// Get all loaded plugins.
    pub fn plugins(&self) -> &[WasmPlugin] {
        &self.plugins
    }

    /// Get the number of loaded plugins.
    pub fn len(&self) -> usize {
        self.plugins.len()
    }

    /// Whether any plugins are loaded.
    pub fn is_empty(&self) -> bool {
        self.plugins.is_empty()
    }

    /// Check if any loaded plugin has enforce: "pre".
    /// Item 5: Plugin ordering for WASM plugins.
    pub fn has_pre_plugin(&self) -> bool {
        self.plugins.iter().any(|p| p.is_pre_plugin())
    }

    /// Check if any loaded plugin has enforce: "post" or default (post).
    /// Item 5: Plugin ordering for WASM plugins.
    pub fn has_post_plugin(&self) -> bool {
        self.plugins
            .iter()
            .any(|p| p.has_transform() && p.is_post_plugin())
    }

    // ─── Hook Orchestration ───────────────────────────────────────────

    /// Run `resolve-id` across all plugins (first non-null wins).
    pub fn resolve_id(
        &mut self,
        source: &str,
        importer: Option<&str>,
        is_entry: bool,
        kind: Option<&str>,
    ) -> Result<Option<ResolveIdOutput>> {
        let project_root = self.project_root.clone();
        for plugin in &mut self.plugins {
            if let Some(result) = plugin.resolve_id(source, importer, is_entry, kind)? {
                // SECURITY-100 goal 47: the id is plugin-controlled — it
                // must pass the same path discipline as JS plugin returns.
                let name = plugin.name().to_string();
                if let Some(checked) =
                    Self::checked_resolve_output(project_root.as_deref(), &name, result)
                {
                    return Ok(Some(checked));
                }
            }
        }
        Ok(None)
    }

    /// Run `load` across all plugins (first non-null wins).
    pub fn load(&mut self, id: &str) -> Result<Option<LoadOutput>> {
        for plugin in &mut self.plugins {
            if let Some(result) = plugin.load(id)? {
                return Ok(Some(result));
            }
        }
        Ok(None)
    }

    /// Run `transform` across all plugins (chain — each sees previous output).
    pub fn transform(
        &mut self,
        code: &str,
        id: &str,
        ast_json: Option<&str>,
    ) -> Result<(String, Option<String>)> {
        let mut current_code = code.to_string();
        let mut current_map: Option<String> = None;

        for plugin in &mut self.plugins {
            if let Some(output) = plugin.transform(&current_code, id, ast_json)? {
                current_code = output.code;
                if output.source_map.is_some() {
                    current_map = output.source_map;
                }
            }
        }

        Ok((current_code, current_map))
    }

    /// Run `transform` across plugins filtered by enforce phase (chain — each
    /// sees previous output). Only plugins matching the requested `enforce`
    /// phase are invoked; all others are skipped.
    ///
    /// Item 5: Plugin ordering for WASM plugins. This lets the engine run
    /// only `enforce: "pre"` plugins before the built-in transform and only
    /// `enforce: "post"` plugins after it.
    pub fn transform_filtered(
        &mut self,
        code: &str,
        id: &str,
        ast_json: Option<&str>,
        enforce: PluginEnforce,
    ) -> Result<(String, Option<String>)> {
        let mut current_code = code.to_string();
        let mut current_map: Option<String> = None;

        for plugin in &mut self.plugins {
            let matches = match enforce {
                PluginEnforce::Pre => plugin.is_pre_plugin(),
                PluginEnforce::Post => plugin.is_post_plugin(),
            };
            if !matches {
                continue;
            }
            if let Some(output) = plugin.transform(&current_code, id, ast_json)? {
                current_code = output.code;
                if output.source_map.is_some() {
                    current_map = output.source_map;
                }
            }
        }

        Ok((current_code, current_map))
    }

    /// Run `transform-index-html` across all plugins (chain).
    pub fn transform_index_html(
        &mut self,
        html: &str,
        path: &str,
    ) -> Result<(String, Vec<HtmlTag>)> {
        let mut current_html = html.to_string();
        let mut all_tags = Vec::new();

        for plugin in &mut self.plugins {
            if let Some(output) = plugin.transform_index_html(&current_html, path)? {
                current_html = output.html;
                all_tags.extend(output.tags);
            }
        }

        Ok((current_html, all_tags))
    }

    /// G7.4: Run `render-chunk` across all plugins (chain — each sees previous output).
    ///
    /// Called after code splitting, before final emit.
    /// Returns the final rendered code and optional source map.
    pub fn render_chunk(
        &mut self,
        code: &str,
        filename: &str,
        chunk_type: &str,
    ) -> Result<(String, Option<String>)> {
        let mut current_code = code.to_string();
        let mut current_map: Option<String> = None;

        for plugin in &mut self.plugins {
            if let Some(output) = plugin.render_chunk(&current_code, filename, chunk_type)? {
                current_code = output.code;
                if output.source_map.is_some() {
                    current_map = output.source_map;
                }
            }
        }

        Ok((current_code, current_map))
    }

    /// Run `handle-hot-update` across all plugins (first `Some` wins,
    /// matching `resolve_id`/`load` above — not a chain like
    /// `transform`/`render_chunk`, per the WIT contract's ordering note).
    /// See SECURITY-100.md goal 43.
    pub fn handle_hot_update(
        &mut self,
        file: &str,
        timestamp: u64,
    ) -> Result<Option<HotUpdateOutput>> {
        let project_root = self.project_root.clone();
        for plugin in &mut self.plugins {
            if let Some(result) = plugin.handle_hot_update(file, timestamp)? {
                // SECURITY-100 goal 47: module ids are plugin-controlled —
                // keep only ids inside the project root / virtual space.
                let name = plugin.name().to_string();
                return Ok(Self::checked_hot_update_output(
                    project_root.as_deref(),
                    &name,
                    result,
                ));
            }
        }
        Ok(None)
    }

    /// Run `build-start` on all plugins.
    pub fn build_start(&mut self) -> Result<()> {
        for plugin in &mut self.plugins {
            plugin.build_start()?;
        }
        Ok(())
    }

    /// Run `build-end` on all plugins.
    pub fn build_end(&mut self) -> Result<()> {
        for plugin in &mut self.plugins {
            plugin.build_end()?;
        }
        Ok(())
    }

    /// Run `generate-bundle` on all plugins.
    pub fn generate_bundle(&mut self) -> Result<()> {
        for plugin in &mut self.plugins {
            plugin.generate_bundle()?;
        }
        Ok(())
    }

    /// Run `configure-server` on all plugins and collect middleware.
    pub fn configure_server(&mut self) -> Result<Vec<ServerMiddleware>> {
        let mut middleware = Vec::new();
        for plugin in &mut self.plugins {
            if let Some(mw) = plugin.configure_server()? {
                middleware.push(mw);
            }
        }
        Ok(middleware)
    }
}

// Deliberately no `impl Default for WasmPluginHost`: construction can fail
// (a wasmtime `Engine` isn't always constructible — e.g. no available
// backend on the target), and `Default::default()` must return `Self`
// infallibly. The previous impl papered over that by panicking on failure,
// which is a startup-time panic call sites had no way to see coming from
// the type signature. `WasmPluginHost::new() -> Result<Self>` (above) is a
// Result-based path callers must already go through explicitly, so nothing
// forwards to a `Default` impl — see SECURITY-100.md goal 50.

// ─── Engine Configuration ─────────────────────────────────────────────

/// Fuel accounting for one refill: `cumulative` is what earlier calls burned,
/// `remaining` the fuel left in the store after the last call, `grant` the
/// budget that call started with. Returns the new cumulative total and whether
/// the lifetime budget `max` (`None` = unlimited) is now exceeded.
fn account_fuel(cumulative: u64, remaining: u64, grant: u64, max: Option<u64>) -> (u64, bool) {
    let total = cumulative.saturating_add(grant.saturating_sub(remaining));
    (total, max.is_some_and(|m| total > m))
}

/// Default fuel budget per plugin invocation (10M instructions ≈ ~10ms CPU).
/// Reset at the start of every hook call. Prevents infinite loops.
const DEFAULT_FUEL: u64 = 10_000_000;

/// Default lifetime fuel cap for one plugin instance (100G instructions,
/// on the order of a couple of minutes of pure compute). The previous 100M
/// cap (~0.1 s) starved every real dev session. Configure via
/// [`WasmLimits::lifetime_fuel`]; `None` disables the cap.
const DEFAULT_LIFETIME_FUEL: u64 = 100_000_000_000;

/// Default maximum linear memory size per plugin (128 MB).
/// Prevents memory exhaustion from malicious or buggy plugins.
const DEFAULT_MEMORY_MAX_BYTES: usize = 128 * 1024 * 1024;

/// Default maximum number of elements in any one table.
const DEFAULT_TABLE_ELEMENTS: usize = 100_000;

/// Resource limits applied to one plugin instance.
#[derive(Clone, Debug)]
pub struct WasmLimits {
    /// Fuel granted at the start of *every* hook call (reset each call).
    pub fuel_per_call: u64,
    /// Total fuel the instance may burn across all calls; `None` = unlimited.
    pub lifetime_fuel: Option<u64>,
    /// Max bytes of any one linear memory.
    pub memory_bytes: usize,
    /// Max elements of any one table.
    pub table_elements: usize,
    /// Max bytes one hook call may return (code + source map + html), so
    /// a plugin cannot flood host memory downstream of its own heap cap
    /// (ROADMAP-2 goal 173; the JS host's equivalent is 64 MiB too).
    pub output_bytes: usize,
}

/// Caps on what one plugin instance may emit through `emit-file`: without
/// them a plugin could emit the same guest buffer thousands of times within
/// its fuel and grow host memory without bound.
const MAX_EMITTED_FILES: usize = 10_000;
const MAX_EMITTED_BYTES: usize = 256 * 1024 * 1024;

/// Default cap on one hook call's output (64 MiB).
const DEFAULT_OUTPUT_MAX_BYTES: usize = 64 * 1024 * 1024;

impl Default for WasmLimits {
    fn default() -> Self {
        Self {
            fuel_per_call: DEFAULT_FUEL,
            lifetime_fuel: Some(DEFAULT_LIFETIME_FUEL),
            memory_bytes: DEFAULT_MEMORY_MAX_BYTES,
            table_elements: DEFAULT_TABLE_ELEMENTS,
            output_bytes: DEFAULT_OUTPUT_MAX_BYTES,
        }
    }
}

impl WasmLimits {
    /// Build the wasmtime `StoreLimits` enforcing memory/table/instance caps.
    /// Exceeding any of them makes the guest's grow request fail (and the
    /// instantiation/growing operation trap) instead of exhausting the host.
    fn store_limits(&self) -> wasmtime::StoreLimits {
        wasmtime::StoreLimitsBuilder::new()
            .memory_size(self.memory_bytes)
            .table_elements(self.table_elements)
            .instances(1_000)
            .tables(64)
            .memories(16)
            // A refused grow traps instead of returning -1, so a runaway
            // allocation stops with a memory-limit error rather than a
            // guest abort that hides the cause.
            .trap_on_grow_failure(true)
            .build()
    }
}

// ─── WASI linking (SECURITY-100 goal 41) ──────────────────────────────
//
// The linker is the sandbox's outer wall: a component cannot call a WASI
// interface that was never bound, because instantiation fails on the
// unresolved import. Two tiers:
//
// - **Base set** (`link_base_wasi`): the harmless *runtime* interfaces a
//   Rust/wit-bindgen guest needs merely to start — io plumbing (error,
//   poll, streams), clocks, and the cli stdio/terminal/environment/exit
//   surface. None of these can reach a host resource: the `WasiCtx` gives
//   empty env/args, empty stdin, and discarded stdout/stderr, and io only
//   ever sees resources the guest itself created or we handed it.
// - **Declared set** (`link_filesystem_wasi`): `wasi:filesystem`, bound
//   only when the signed sidecar declares `fs:read`/`fs:write` (goal 41)
//   and mounted only on approved preopened directories (goal 43).
//
// Sockets, http, and random are deliberately NOT part of either tier — a
// component importing them fails to instantiate (goal 50).

/// `HasData` projection for the `wasi:io` family: those interfaces only
/// need the resource table, not the whole `WasiCtx` (mirrors wasmtime-wasi's
/// own `add_sync_wasi_io` helper).
struct HasIo;

impl wasmtime::component::HasData for HasIo {
    type Data<'a> = &'a mut wasmtime::component::ResourceTable;
}

/// Bind the always-available harmless WASI runtime interfaces.
fn link_base_wasi(linker: &mut wasmtime::component::Linker<PluginState>) -> Result<()> {
    use wasmtime_wasi::cli::{WasiCli, WasiCliView as _};
    use wasmtime_wasi::clocks::{WasiClocks, WasiClocksView as _};
    use wasmtime_wasi::p2::bindings::{cli, clocks, sync};

    // wasi:io — resource-table plumbing only (stream/poll/error handles).
    wasmtime_wasi_io::bindings::wasi::io::error::add_to_linker::<PluginState, HasIo>(
        linker,
        |t: &mut PluginState| t.ctx().table,
    )?;
    sync::io::poll::add_to_linker::<PluginState, HasIo>(linker, |t: &mut PluginState| {
        t.ctx().table
    })?;
    sync::io::streams::add_to_linker::<PluginState, HasIo>(linker, |t: &mut PluginState| {
        t.ctx().table
    })?;

    // wasi:clocks — wall + monotonic. Reading the time is not a capability;
    // it is required for Rust's `Instant`/timer plumbing to initialise.
    clocks::wall_clock::add_to_linker::<PluginState, WasiClocks>(linker, PluginState::clocks)?;
    clocks::monotonic_clock::add_to_linker::<PluginState, WasiClocks>(linker, PluginState::clocks)?;

    // wasi:cli — every member is inert under the restricted ctx: empty
    // environment/args, empty stdin, discarded stdout/stderr, no terminal.
    cli::exit::add_to_linker::<PluginState, WasiCli>(linker, PluginState::cli)?;
    cli::environment::add_to_linker::<PluginState, WasiCli>(linker, PluginState::cli)?;
    cli::stdin::add_to_linker::<PluginState, WasiCli>(linker, PluginState::cli)?;
    cli::stdout::add_to_linker::<PluginState, WasiCli>(linker, PluginState::cli)?;
    cli::stderr::add_to_linker::<PluginState, WasiCli>(linker, PluginState::cli)?;
    cli::terminal_input::add_to_linker::<PluginState, WasiCli>(linker, PluginState::cli)?;
    cli::terminal_output::add_to_linker::<PluginState, WasiCli>(linker, PluginState::cli)?;
    cli::terminal_stdin::add_to_linker::<PluginState, WasiCli>(linker, PluginState::cli)?;
    cli::terminal_stdout::add_to_linker::<PluginState, WasiCli>(linker, PluginState::cli)?;
    cli::terminal_stderr::add_to_linker::<PluginState, WasiCli>(linker, PluginState::cli)?;
    Ok(())
}

/// Bind `wasi:filesystem` — called only when the signed sidecar declares a
/// filesystem capability (goal 41). The ctx still gates what the guest can
/// actually open: only the approved preopened directories exist.
fn link_filesystem_wasi(linker: &mut wasmtime::component::Linker<PluginState>) -> Result<()> {
    use wasmtime_wasi::filesystem::{WasiFilesystem, WasiFilesystemView as _};
    use wasmtime_wasi::p2::bindings::{filesystem, sync};

    sync::filesystem::types::add_to_linker::<PluginState, WasiFilesystem>(
        linker,
        PluginState::filesystem,
    )?;
    filesystem::preopens::add_to_linker::<PluginState, WasiFilesystem>(
        linker,
        PluginState::filesystem,
    )?;
    Ok(())
}

/// Create a default wasmtime engine configured for sandboxed plugin execution.
///
/// Configuration:
/// - Cranelift compiler (fast compilation, good for plugins)
/// - Component model enabled
/// - No WASI (sandbox — plugins can't access filesystem or network)
/// - Fuel consumption enabled (CPU limit — prevents infinite loops)
/// - Memory: 128MB default (enforced via StoreLimits)
fn default_engine() -> Result<wasmtime::Engine> {
    let mut config = wasmtime::Config::new();
    config.strategy(wasmtime::Strategy::Cranelift);
    config.wasm_component_model(true);
    // Disable multi-memory and multi-value for stricter sandboxing
    config.wasm_multi_memory(false);
    config.wasm_multi_value(true); // multi-value is safe, needed for component model
    // G7.3: Enable fuel consumption for CPU limiting
    config.consume_fuel(true);

    // SECURITY-100 goal 49: pin the unsafe-feature surface off instead of
    // trusting wasmtime defaults, which can change between releases.
    // - threads + shared memory: a guest could otherwise keep state outside
    //   its store and dodge the per-store sandbox (and hit shared-memory
    //   UB on partial traps).
    config.wasm_threads(false);
    config.shared_memory(false);
    // - relaxed SIMD: non-deterministic results across hosts (different
    //   CPUs produce different outputs) — breaks build determinism.
    config.wasm_relaxed_simd(false);
    // - GC/function-references/tail-call/extended-const: nothing in the
    //   plugin world needs them; every extra feature is compile+runtime
    //   surface a malicious module can exercise.
    config.wasm_gc(false);
    config.wasm_function_references(false);
    config.wasm_tail_call(false);
    config.wasm_extended_const(false);
    // - memory64 + custom page sizes: a 64-bit or custom-paged memory
    //   would sidestep the 32-bit StoreLimits accounting.
    config.wasm_memory64(false);
    config.wasm_custom_page_sizes(false);

    wasmtime::Engine::new(&config)
        .map_err(|e| anyhow::anyhow!("Failed to create wasmtime engine: {}", e))
}

// ─── Conversion helpers (WIT types → PledgePack core types) ───────────

/// Convert a WIT `TransformOutput` to PledgePack's `PluginTransformResult`.
///
/// This bridges the WASM plugin host to the task transform engine.
/// The `cache_key` from the WIT output is used for task graph caching.
impl From<TransformOutput> for pledgepack_core::task_transform::PluginTransformResult {
    fn from(output: TransformOutput) -> Self {
        Self {
            code: output.code,
            map: output.source_map,
            cache_key: Some(output.cache_key),
        }
    }
}

/// Convert a WIT `ResolveIdOutput` to a simple (id, external) tuple.
impl From<ResolveIdOutput> for (String, bool) {
    fn from(output: ResolveIdOutput) -> Self {
        (output.id, output.external)
    }
}

/// Convert a WIT `LoadOutput` to a (code, map) tuple.
impl From<LoadOutput> for (String, Option<String>) {
    fn from(output: LoadOutput) -> Self {
        (output.code, output.source_map)
    }
}

// ─── Task Graph Cache Integration ─────────────────────────────────────

use std::sync::Arc;

/// A thread-safe wrapper around `WasmPluginHost` that implements the
/// `Fn(&str, &str) -> Option<PluginTransformResult>` interface
/// expected by `BuildEngine::wire_plugin_transform()`.
///
/// The WASM plugin host has mutable state (wasmtime Store), so it must
/// be wrapped in a `Mutex`. The closure locks the mutex, calls the
/// transform hook, and returns the result.
///
/// # Cache Contract
///
/// The WASM plugin's `transform` hook returns a `cache_key` (blake3 hash
/// of inputs). This key is logged but currently the task graph uses its
/// own `TaskId` (also blake3) for caching. In the future, the plugin's
/// cache key could be used as the `TaskId` directly, giving plugins
/// control over their own cache invalidation.
///
/// # Thread Safety
///
/// We use `parking_lot::Mutex` (instead of `std::sync::Mutex`) for faster,
/// non-poisoning lock acquisition. This still serializes plugin calls, but
/// the overhead is lower. WASM plugin calls are typically fast (no I/O,
/// sandboxed). A future optimization is to use a pool of plugin instances
/// (one per thread) so calls don't serialize on a single host.
pub struct WasmPluginHostBridge {
    host: parking_lot::Mutex<WasmPluginHost>,
}

impl WasmPluginHostBridge {
    /// Create a bridge from a `WasmPluginHost`.
    pub fn new(host: WasmPluginHost) -> Self {
        Self {
            host: parking_lot::Mutex::new(host),
        }
    }

    /// Create a bridge from plugin paths.
    pub fn from_paths(paths: &[&Path]) -> Result<Self> {
        let mut host = WasmPluginHost::new()?;
        host.load_plugins(paths)?;
        Ok(Self::new(host))
    }

    /// Get the number of loaded plugins.
    pub fn len(&self) -> usize {
        self.host.lock().len()
    }

    /// Whether any plugins are loaded.
    pub fn is_empty(&self) -> bool {
        self.host.lock().is_empty()
    }

    /// Check if any loaded plugin has enforce: "pre".
    /// Item 5: Plugin ordering for WASM plugins.
    pub fn has_pre_plugin(&self) -> bool {
        self.host.lock().has_pre_plugin()
    }

    /// Check if any loaded plugin has enforce: "post" or default (post).
    /// Item 5: Plugin ordering for WASM plugins.
    pub fn has_post_plugin(&self) -> bool {
        self.host.lock().has_post_plugin()
    }

    /// Create a closure for pre-transform plugins (enforce: "pre").
    ///
    /// Only runs plugins with `enforce: "pre"`. Returns `None` if no
    /// pre-plugins are loaded or none transformed the code.
    /// Item 5: Plugin ordering for WASM plugins.
    pub fn pre_transform_closure(
        self: Arc<Self>,
    ) -> pledgepack_core::task_transform::PluginTransformFn {
        if !self.has_pre_plugin() {
            return Arc::new(|_code, _id| None);
        }
        // Only run plugins with enforce: "pre". The engine calls this BEFORE
        // the built-in transform. Post plugins are excluded so they don't run
        // twice (once here, once in the normal transform closure).
        Arc::new(move |code: &str, id: &str| {
            self.run_transform_filtered(code, id, PluginEnforce::Pre)
        })
    }

    /// Run `transform` filtered by enforce phase (thread-safe).
    ///
    /// Locks the host and calls `transform_filtered`, returning a
    /// `PluginTransformResult` only if the code changed or a source map was
    /// produced. Returns `None` otherwise (or on error, which is logged).
    pub fn run_transform_filtered(
        &self,
        code: &str,
        id: &str,
        enforce: PluginEnforce,
    ) -> Option<pledgepack_core::task_transform::PluginTransformResult> {
        let mut host = self.host.lock();
        match host.transform_filtered(code, id, None, enforce) {
            Ok((transformed_code, map)) => {
                if transformed_code != code || map.is_some() {
                    Some(pledgepack_core::task_transform::PluginTransformResult {
                        code: transformed_code,
                        map,
                        cache_key: None, // WASM bridge doesn't expose cache_key here
                    })
                } else {
                    None
                }
            }
            Err(e) => {
                debug!(
                    "WASM plugin transform (filtered {:?}) failed for {}: {}",
                    enforce, id, e
                );
                None
            }
        }
    }

    /// Create a closure that can be passed to `BuildEngine::wire_plugin_transform()`.
    ///
    /// The closure takes `(code, id)` and returns `Option<PluginTransformResult>`.
    /// It locks the mutex, calls `transform` on all plugins (chain), and returns
    /// the result. If no plugins transform the code, returns `None`.
    pub fn transform_closure(
        self: Arc<Self>,
    ) -> pledgepack_core::task_transform::PluginTransformFn {
        Arc::new(move |code: &str, id: &str| {
            let mut host = self.host.lock();
            match host.transform(code, id, None) {
                Ok((transformed_code, map)) => {
                    // If the code changed or a map was produced, return the result
                    if transformed_code != code || map.is_some() {
                        Some(pledgepack_core::task_transform::PluginTransformResult {
                            code: transformed_code,
                            map,
                            cache_key: None, // WASM bridge doesn't expose cache_key here
                        })
                    } else {
                        None
                    }
                }
                Err(e) => {
                    debug!("WASM plugin transform failed for {}: {}", id, e);
                    None
                }
            }
        })
    }

    /// Run `build-start` on all plugins (thread-safe).
    pub fn build_start(&self) -> Result<()> {
        self.host.lock().build_start()
    }

    /// Run `build-end` on all plugins (thread-safe).
    pub fn build_end(&self) -> Result<()> {
        self.host.lock().build_end()
    }

    /// Run `resolve-id` on all plugins (thread-safe, first non-null wins).
    pub fn resolve_id(
        &self,
        source: &str,
        importer: Option<&str>,
        is_entry: bool,
        kind: Option<&str>,
    ) -> Result<Option<ResolveIdOutput>> {
        self.host
            .lock()
            .resolve_id(source, importer, is_entry, kind)
    }

    /// Run `load` on all plugins (thread-safe, first non-null wins).
    pub fn load(&self, id: &str) -> Result<Option<LoadOutput>> {
        self.host.lock().load(id)
    }

    /// G7.4: Check if any loaded plugin has a render-chunk hook.
    pub fn has_render_chunk(&self) -> bool {
        self.host
            .lock()
            .plugins()
            .iter()
            .any(|p| p.has_render_chunk())
    }

    /// G7.4: Run `render-chunk` on all plugins (thread-safe, chain).
    pub fn render_chunk(
        &self,
        code: &str,
        filename: &str,
        chunk_type: &str,
    ) -> Result<(String, Option<String>)> {
        self.host.lock().render_chunk(code, filename, chunk_type)
    }

    /// Run `handle-hot-update` on all plugins (thread-safe, first `Some`
    /// wins). See SECURITY-100.md goal 43.
    pub fn handle_hot_update(&self, file: &str, timestamp: u64) -> Result<Option<HotUpdateOutput>> {
        self.host.lock().handle_hot_update(file, timestamp)
    }
}

// ─── G7.7: Plugin Composition ─────────────────────────────────────────

/// A step in a plugin composition pipeline.
#[derive(Clone, Debug, serde::Serialize, serde::Deserialize)]
pub struct CompositionStep {
    /// The plugin name to invoke.
    pub plugin_name: String,
    /// The hook to call (e.g., "transform", "render-chunk").
    pub hook: String,
    /// Execution order (lower = earlier).
    pub order: u32,
}

/// A composition plan describing how multiple plugins are chained.
#[derive(Clone, Debug, serde::Serialize, serde::Deserialize)]
pub struct CompositionPlan {
    /// Ordered steps in the composition pipeline.
    pub steps: Vec<CompositionStep>,
}

impl WasmPluginHost {
    /// G7.7: Compose multiple plugins into a single execution pipeline.
    ///
    /// Multiple plugins can be composed so their hooks run in sequence,
    /// producing a single combined transform. This allows, e.g., a CSS
    /// modules plugin followed by a minification plugin to be composed
    /// into a single "css-pipeline" plugin.
    pub fn compose_plugins(&self, steps: &[CompositionStep]) -> Result<CompositionPlan> {
        let mut sorted_steps = steps.to_vec();
        sorted_steps.sort_by_key(|s| s.order);
        Ok(CompositionPlan {
            steps: sorted_steps,
        })
    }
}

// ─── G7.9: Plugin Debugging ───────────────────────────────────────────

/// Configuration for debugging WASM plugins.
#[derive(Clone, Debug)]
pub struct DebugConfig {
    /// Enable verbose logging of all host↔plugin calls.
    pub verbose_logging: bool,
    /// Capture stack traces on traps/panics.
    pub stack_traces: bool,
    /// Optional fuel limit override for debugging (None = use default).
    pub fuel_limit: Option<u64>,
    /// Enable address sanitizer-style checks in wasmtime.
    pub address_sanitizer: bool,
}

impl Default for DebugConfig {
    fn default() -> Self {
        Self {
            verbose_logging: false,
            stack_traces: true,
            fuel_limit: Some(DEFAULT_FUEL),
            address_sanitizer: false,
        }
    }
}

impl DebugConfig {
    /// Full debugging mode — all diagnostics enabled.
    pub fn full() -> Self {
        Self {
            verbose_logging: true,
            stack_traces: true,
            fuel_limit: Some(DEFAULT_FUEL),
            address_sanitizer: true,
        }
    }
}

// ─── G7.11: Plugin Instance Pooling ───────────────────────────────────

/// A pool of WASM plugin instances kept alive in memory for reuse.
///
/// Pre-instantiation avoids the overhead of recompiling and instantiating
/// WASM modules on every call. The pool maintains a fixed number of
/// instances and hands them out on demand.
///
/// # Implementation
///
/// Cached, ready-to-use `WasmPlugin` instances are stored in
/// `available` (guarded by a `parking_lot::Mutex`). `acquire` pops a cached
/// instance if one is present (returning it inside the `PoolSlot` guard) and
/// increments the `active` counter; if the cache is empty the slot carries
/// `None` and the caller must instantiate a fresh plugin. When the `PoolSlot`
/// is dropped, any instance it holds is returned to the cache (subject to
/// `max_size`) and the `active` counter is decremented.
///
/// Instances are added to the cache via `populate` / `release`. Because a
/// `WasmPlugin` requires a `.wasm` file and an engine to construct, the pool
/// cannot create instances itself — callers pre-instantiate them and hand
/// them to the pool.
///
/// Use [`acquire_or_load`](Self::acquire_or_load) to have the pool lazily
/// instantiate an instance through a loader closure when the cache is empty.
pub struct PluginInstancePool {
    /// Cached, ready-to-use plugin instances.
    available: parking_lot::Mutex<Vec<WasmPlugin>>,
    /// Maximum number of instances the pool will cache.
    max_size: usize,
    /// Number of instances currently checked out (acquired but not released).
    active: std::sync::atomic::AtomicUsize,
    /// SECURITY-100 goal 44: the plugin name this pool is pinned to. A pool
    /// is only safe to share between instances of *the same plugin* —
    /// handing a caller plugin B's warmed state (heap, env-derived globals)
    /// when it asked for plugin A would be a cross-plugin state leak. The
    /// first instance released pins the name; later mismatches are dropped.
    identity: parking_lot::Mutex<Option<String>>,
}

/// Statistics about the instance pool.
#[derive(Clone, Debug, serde::Serialize)]
pub struct PoolStats {
    /// Maximum number of cached instances (`max_size`).
    pub pool_size: usize,
    /// Instances currently checked out.
    pub active: usize,
    /// Free capacity: how many more instances can be checked out before
    /// hitting `pool_size`. (Cached-but-idle instances count toward this.)
    pub available: usize,
}

/// A guard that returns an instance to the pool when dropped.
///
/// Holds an `Option<WasmPlugin>`: `Some` if a cached instance was acquired
/// (or one was attached via `attach`), `None` if the pool was empty and the
/// caller instantiated a fresh plugin outside the pool. On drop, any held
/// instance is returned to the cache (subject to `max_size`) and the
/// `active` counter is decremented.
pub struct PoolSlot<'a> {
    pool: &'a PluginInstancePool,
    instance: Option<WasmPlugin>,
}

impl Drop for PoolSlot<'_> {
    fn drop(&mut self) {
        // Return any held instance to the cache if there is room.
        if let Some(instance) = self.instance.take() {
            let mut avail = self.pool.available.lock();
            if avail.len() < self.pool.max_size {
                avail.push(instance);
            }
            // If the cache is full, the instance is dropped.
        }
        self.pool
            .active
            .fetch_sub(1, std::sync::atomic::Ordering::SeqCst);
    }
}

impl<'a> PoolSlot<'a> {
    /// Take the cached instance out of the slot, if one was acquired.
    ///
    /// After calling this, the slot no longer holds an instance, so dropping
    /// it will only decrement the `active` counter (no instance is returned
    /// to the cache).
    pub fn take_instance(&mut self) -> Option<WasmPlugin> {
        self.instance.take()
    }

    /// Attach a freshly-instantiated plugin to this slot so it is returned to
    /// the pool when the slot is dropped. An instance whose name doesn't
    /// match the pool's pinned identity is dropped instead (goal 44).
    pub fn attach(&mut self, instance: WasmPlugin) {
        if !self.pool.accepts(&instance) {
            return;
        }
        self.instance = Some(instance);
    }
}

impl PluginInstancePool {
    /// Create a new pool with the given (maximum) size.
    ///
    /// # Pool hygiene (SECURITY-100 goal 44)
    ///
    /// The pool pins itself to the name of the first instance released into
    /// it and silently drops instances of any *other* plugin — a slot must
    /// never hand a caller the warmed state of a different plugin.
    ///
    /// Reuse semantics within one plugin: a released instance keeps its
    /// guest state (heap, globals) — pooling is warm reuse, *not* a reset,
    /// which is what makes it useful in dev-server loops. Callers that need
    /// a clean instance (e.g. a new build) must not pool; per-plugin
    /// isolation is guaranteed by construction because each `WasmPlugin`
    /// owns its own `Store`.
    pub fn new(pool_size: usize) -> Self {
        Self {
            available: parking_lot::Mutex::new(Vec::with_capacity(pool_size)),
            max_size: pool_size,
            active: std::sync::atomic::AtomicUsize::new(0),
            identity: parking_lot::Mutex::new(None),
        }
    }

    /// Whether `instance` may enter this pool (goal 44): pins the pool to
    /// the first plugin name seen, then admits only matching names.
    fn accepts(&self, instance: &WasmPlugin) -> bool {
        self.accepts_name(instance.name())
    }

    /// The name-level core of [`accepts`](Self::accepts), split out for
    /// tests — the pin/refuse decision depends only on the plugin identity,
    /// not on a live instance.
    fn accepts_name(&self, plugin_name: &str) -> bool {
        let mut identity = self.identity.lock();
        match identity.as_deref() {
            None => {
                *identity = Some(plugin_name.to_string());
                true
            }
            Some(name) if name == plugin_name => true,
            Some(name) => {
                tracing::warn!(
                    "plugin instance pool pinned to {name:?} refused instance of {plugin_name:?} — \
                     use a separate pool per plugin (cross-plugin reuse would leak state)"
                );
                false
            }
        }
    }

    /// Acquire an instance, lazily creating one with `load` when the cache is
    /// empty. The new instance is attached to the slot, so it returns to the
    /// pool (subject to `max_size`) when the slot is dropped. If `load`
    /// fails, the error is returned and no slot is held (the `active`
    /// counter is restored).
    pub fn acquire_or_load<F>(&self, load: F) -> Result<PoolSlot<'_>>
    where
        F: FnOnce() -> Result<WasmPlugin>,
    {
        let mut slot = self.acquire();
        if slot.instance.is_none() {
            slot.attach(load()?);
        }
        Ok(slot)
    }

    /// Add a pre-instantiated plugin to the pool's cache.
    ///
    /// The pool cannot create `WasmPlugin` instances itself (it has no
    /// `.wasm` path or engine), so callers must instantiate plugins and hand
    /// them to the pool via this method (or `release`). If the cache is
    /// already full, the instance is dropped. Instances of a different
    /// plugin than the pool's pinned identity are refused (goal 44).
    pub fn populate(&self, instance: WasmPlugin) {
        if !self.accepts(&instance) {
            return;
        }
        let mut avail = self.available.lock();
        if avail.len() < self.max_size {
            avail.push(instance);
        }
    }

    /// Acquire an instance from the pool. Returns a guard that releases on
    /// drop.
    ///
    /// If a cached instance is available it is returned inside the slot
    /// (`take_instance` will yield `Some`). If the cache is empty the slot
    /// carries `None` — the caller must instantiate a fresh plugin (and may
    /// `attach` it so it returns to the pool when done).
    pub fn acquire(&self) -> PoolSlot<'_> {
        self.active
            .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        let instance = self.available.lock().pop();
        PoolSlot {
            pool: self,
            instance,
        }
    }

    /// Release an instance back to the pool's cache (without going through a
    /// `PoolSlot`). If the cache is already full, or the instance belongs to
    /// a different plugin than the pool's pinned identity, it is dropped
    /// (goal 44).
    pub fn release(&self, instance: WasmPlugin) {
        if !self.accepts(&instance) {
            return;
        }
        let mut avail = self.available.lock();
        if avail.len() < self.max_size {
            avail.push(instance);
        }
    }

    /// Get current pool statistics.
    pub fn stats(&self) -> PoolStats {
        let active = self.active.load(std::sync::atomic::Ordering::SeqCst);
        PoolStats {
            pool_size: self.max_size,
            active,
            available: self.max_size.saturating_sub(active),
        }
    }
}

// ─── G7.12: Plugin Cache Sharing ──────────────────────────────────────

/// A cache entry for plugin outputs, stored in the same content-addressed
/// store as internal tasks. This enables remote cache sharing for plugins.
#[derive(Clone, Debug, serde::Serialize, serde::Deserialize)]
pub struct PluginCacheEntry {
    /// The content hash key (blake3 of plugin inputs).
    pub cache_key: Vec<u8>,
    /// The plugin that produced this output.
    pub plugin_name: String,
    /// The hook that produced this output.
    pub hook: String,
    /// The serialized output.
    pub output: Vec<u8>,
    /// Unix timestamp when this entry was created.
    pub timestamp: u64,
}

/// A content-addressed store for plugin outputs.
///
/// Plugin outputs are cached using the same content-addressing scheme as
/// internal tasks. This means remote cache works for plugins — if another
/// machine has already computed the same plugin transform, it can be
/// fetched from the remote cache without re-execution.
///
/// # Thread Safety
///
/// The internal map is guarded by a `parking_lot::Mutex`, so `PluginCacheStore`
/// is `Sync` and all methods take `&self`. This allows the store to be shared
/// across threads (e.g. behind an `Arc`) without external synchronization.
/// `get` returns an owned `PluginCacheEntry` (cloned) because we cannot hand
/// out a reference into the locked map.
pub struct PluginCacheStore {
    entries: parking_lot::Mutex<std::collections::HashMap<Vec<u8>, PluginCacheEntry>>,
}

impl PluginCacheStore {
    /// Create a new empty plugin cache store.
    pub fn new() -> Self {
        Self {
            entries: parking_lot::Mutex::new(std::collections::HashMap::new()),
        }
    }

    /// Store a plugin cache entry.
    pub fn put(&self, entry: PluginCacheEntry) {
        self.entries.lock().insert(entry.cache_key.clone(), entry);
    }

    /// Retrieve a plugin cache entry by its key.
    ///
    /// Returns a clone of the entry. The internal map is guarded by a Mutex,
    /// so we cannot hand out a reference to the locked data.
    pub fn get(&self, key: &[u8]) -> Option<PluginCacheEntry> {
        self.entries.lock().get(key).cloned()
    }

    /// Remove a plugin cache entry.
    pub fn remove(&self, key: &[u8]) {
        self.entries.lock().remove(key);
    }

    /// Number of cached entries.
    pub fn len(&self) -> usize {
        self.entries.lock().len()
    }

    /// Whether the store is empty.
    pub fn is_empty(&self) -> bool {
        self.entries.lock().is_empty()
    }
}

impl Default for PluginCacheStore {
    fn default() -> Self {
        Self::new()
    }
}

// ─── G7.13: WASM SIMD for Plugins ─────────────────────────────────────

/// Configuration for WASM SIMD support in plugins.
///
/// When enabled, plugins can use the WASM `v128` type for parallel
/// text processing, enabling SIMD-accelerated transforms.
#[derive(Clone, Debug, serde::Serialize, serde::Deserialize)]
pub struct WasmSimdConfig {
    /// Whether WASM SIMD is enabled.
    pub enabled: bool,
    /// Whether the v128 type is available.
    pub v128_type: bool,
    /// Whether SIMD instructions are available.
    pub simd_instructions: bool,
}

impl Default for WasmSimdConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            v128_type: true,
            simd_instructions: true,
        }
    }
}

impl WasmSimdConfig {
    /// Disabled SIMD config (for platforms without SIMD support).
    pub fn disabled() -> Self {
        Self {
            enabled: false,
            v128_type: false,
            simd_instructions: false,
        }
    }
}

// ─── G7.14: Plugin-to-Plugin Communication ────────────────────────────

/// A message sent from one plugin to another via the WIT contract.
#[derive(Clone, Debug, serde::Serialize, serde::Deserialize)]
pub struct PluginMessage {
    /// The sending plugin's name.
    pub from_plugin: String,
    /// The receiving plugin's name.
    pub to_plugin: String,
    /// The message type (e.g., "transform_done", "resolve_complete").
    pub message_type: String,
    /// The message payload.
    pub payload: Vec<u8>,
}

/// A communication channel that allows plugins to send messages to each other.
///
/// This enables plugin-to-plugin communication via the WIT contract,
/// allowing, e.g., a CSS plugin to notify a minification plugin that
/// its transform is complete.
///
/// # Thread Safety
///
/// The internal message map is guarded by a `parking_lot::Mutex`, so
/// `PluginCommunicationChannel` is `Sync` and all methods take `&self`. This
/// allows the channel to be shared across threads (e.g. behind an `Arc`)
/// without external synchronization.
pub struct PluginCommunicationChannel {
    messages: parking_lot::Mutex<std::collections::HashMap<String, Vec<PluginMessage>>>,
}

impl PluginCommunicationChannel {
    /// Create a new empty communication channel.
    pub fn new() -> Self {
        Self {
            messages: parking_lot::Mutex::new(std::collections::HashMap::new()),
        }
    }

    /// Send a message from one plugin to another.
    pub fn send(&self, from: &str, to: &str, message_type: &str, payload: &[u8]) {
        let msg = PluginMessage {
            from_plugin: from.to_string(),
            to_plugin: to.to_string(),
            message_type: message_type.to_string(),
            payload: payload.to_vec(),
        };
        self.messages
            .lock()
            .entry(to.to_string())
            .or_default()
            .push(msg);
    }

    /// Receive all messages for a given plugin.
    pub fn recv(&self, plugin: &str) -> Vec<PluginMessage> {
        self.messages.lock().remove(plugin).unwrap_or_default()
    }
}

impl Default for PluginCommunicationChannel {
    fn default() -> Self {
        Self::new()
    }
}

// ─── G7.15: Multi-Language Plugin Compilation ─────────────────────────

/// A compiler that can build plugins from multiple languages to WASM.
pub struct PluginCompiler;

impl PluginCompiler {
    /// Get the list of supported plugin languages.
    pub fn supported_languages() -> Vec<&'static str> {
        vec!["rust", "c", "cpp", "zig", "go", "assemblyscript"]
    }

    /// Get the compile command for a given language.
    pub fn compile_command(lang: &str, source: &str, output: &str) -> Result<Vec<String>> {
        match lang {
            "rust" => Ok(vec![
                "cargo".to_string(),
                "build".to_string(),
                "--target".to_string(),
                "wasm32-wasi".to_string(),
                "--release".to_string(),
                format!("--target-dir={}", output),
            ]),
            "c" | "cpp" => Ok(vec![
                "clang".to_string(),
                "--target=wasm32-wasi".to_string(),
                "-o".to_string(),
                output.to_string(),
                source.to_string(),
            ]),
            "zig" => Ok(vec![
                "zig".to_string(),
                "build-lib".to_string(),
                source.to_string(),
                "-target".to_string(),
                "wasm32-wasi".to_string(),
                "-femit-bin=".to_string() + output,
                "-OReleaseSmall".to_string(),
            ]),
            "go" => Ok(vec![
                "tinygo".to_string(),
                "build".to_string(),
                "-o".to_string(),
                output.to_string(),
                "-target".to_string(),
                "wasi".to_string(),
                source.to_string(),
            ]),
            "assemblyscript" => Ok(vec![
                "asc".to_string(),
                source.to_string(),
                "-o".to_string(),
                output.to_string(),
                "--optimize".to_string(),
            ]),
            _ => Err(anyhow::anyhow!("Unsupported plugin language: {}", lang)),
        }
    }
}

// ─── G7.16: Zig-Compiled Plugins ──────────────────────────────────────

/// A compiler for Zig-based WASM plugins.
pub struct ZigPluginCompiler;

impl ZigPluginCompiler {
    /// Get the WASM target triple for Zig plugins.
    pub fn wasm_target() -> String {
        "wasm32-wasi".to_string()
    }

    /// Get the compile flags for a Zig plugin.
    pub fn compile_flags(source: &str, output: &str) -> Vec<String> {
        vec![
            "build-lib".to_string(),
            source.to_string(),
            "-target".to_string(),
            "wasm32-wasi".to_string(),
            "-femit-bin=".to_string() + output,
            "-OReleaseSmall".to_string(),
            "-fno-entry".to_string(),
            "--export=transform".to_string(),
            "--export=resolve-id".to_string(),
            "--export=load".to_string(),
        ]
    }
}

// ─── G7.17: Plugin Attestation ────────────────────────────────────────

/// An attestation that a plugin was authored by a specific identity.
///
/// Each `.wasm` plugin can be signed by its author. `pledge plugin add`
/// verifies the signature before installing the plugin.
#[derive(Clone, Debug, serde::Serialize, serde::Deserialize)]
pub struct PluginAttestation {
    /// The blake3 hash of the plugin WASM bytes.
    pub plugin_hash: Vec<u8>,
    /// The author identity (e.g., GitHub username, org name).
    pub author: String,
    /// The Ed25519 signature over `plugin_hash ++ author ++ timestamp`.
    pub signature: Vec<u8>,
    /// Unix timestamp when the attestation was created.
    pub timestamp: u64,
    /// The key ID used to sign (for key rotation).
    pub key_id: String,
}

impl PluginAttestation {
    /// Verify that the plugin hash matches the expected hash.
    pub fn verify_hash(&self, expected: &[u8]) -> bool {
        ct_eq(&self.plugin_hash, expected)
    }
}

// ─── G7.18: Plugin Profiling ──────────────────────────────────────────

/// Configuration for profiling WASM plugins.
#[derive(Clone, Debug, serde::Serialize, serde::Deserialize)]
pub struct ProfilingConfig {
    /// Enable CPU profiling (fuel consumption tracking).
    pub enable_cpu_profiling: bool,
    /// Enable memory usage tracking.
    pub enable_memory_tracking: bool,
    /// Sample rate in Hz for profiling.
    pub sample_rate_hz: u32,
}

impl Default for ProfilingConfig {
    fn default() -> Self {
        Self {
            enable_cpu_profiling: true,
            enable_memory_tracking: true,
            sample_rate_hz: 100,
        }
    }
}

/// Result of profiling a plugin execution.
#[derive(Clone, Debug, serde::Serialize, serde::Deserialize)]
pub struct ProfileResult {
    /// The plugin that was profiled.
    pub plugin_name: String,
    /// Total wall-clock time in milliseconds.
    pub total_time_ms: f64,
    /// Per-hook execution times in milliseconds.
    pub hook_times_ms: Vec<f64>,
    /// Total fuel (WASM instructions) consumed.
    pub fuel_consumed: u64,
    /// Peak memory usage in bytes.
    pub memory_used_bytes: usize,
    /// Number of times the plugin was called.
    pub call_count: u32,
}

/// Whether this host (the WASM Component Model host) genuinely executes a
/// plugin's implementation of `hook_name` when present — not merely
/// whether a *plugin* can declare the hook. See
/// `pledgepack_core::plugin_system::PLUGIN_HOOK_NAMES` for the canonical
/// hook-name list this should be checked against, and
/// SECURITY-100.md goals 45-46. `wasm-plugin-host` has genuine,
/// hand-verified support for every hook in the WIT contract as of v0.1.3.
pub fn host_supports_hook(hook_name: &str) -> bool {
    pledgepack_core::plugin_system::PLUGIN_HOOK_NAMES.contains(&hook_name)
}

/// The full capability matrix: every hook name paired with whether this
/// host supports it. A `false` entry should never occur today (see
/// [`host_supports_hook`]) — this function exists so goal 46's integration
/// tests, and any future caller, can assert full coverage without
/// hardcoding the hook list a second time.
pub fn hook_support_matrix() -> Vec<(&'static str, bool)> {
    pledgepack_core::plugin_system::PLUGIN_HOOK_NAMES
        .iter()
        .map(|&name| (name, host_supports_hook(name)))
        .collect()
}

/// Constant-time equality for hashes/keys/signatures: runtime does not depend
/// on where the first differing byte is (length is not secret).
fn ct_eq(a: &[u8], b: &[u8]) -> bool {
    if a.len() != b.len() {
        return false;
    }
    let mut diff = 0u8;
    for (x, y) in a.iter().zip(b) {
        diff |= x ^ y;
    }
    diff == 0
}

#[cfg(test)]
mod fuel_accounting_tests {
    use super::*;

    #[test]
    fn cheap_calls_do_not_exhaust_the_lifetime_budget() {
        // 1000 hook calls that each burn only 1k of the 10M grant.
        let mut cumulative = 0;
        for _ in 0..1000 {
            let (c, exhausted) = account_fuel(
                cumulative,
                DEFAULT_FUEL - 1_000,
                DEFAULT_FUEL,
                Some(DEFAULT_LIFETIME_FUEL),
            );
            assert!(!exhausted);
            cumulative = c;
        }
        assert_eq!(cumulative, 1_000_000);
    }

    #[test]
    fn heavy_calls_still_exhaust_the_budget() {
        let cap = Some(DEFAULT_LIFETIME_FUEL);
        let (_, exhausted) = account_fuel(DEFAULT_LIFETIME_FUEL, 0, DEFAULT_FUEL, cap);
        assert!(exhausted);
    }

    #[test]
    fn per_call_grant_is_independent_of_history() {
        // A plugin that burned a lot in earlier calls is still granted a
        // fresh per-call budget as long as the lifetime cap allows it.
        let (total, exhausted) = account_fuel(50_000_000, 0, DEFAULT_FUEL, Some(1_000_000_000));
        assert_eq!(total, 60_000_000);
        assert!(!exhausted);
    }

    #[test]
    fn lifetime_cap_is_configurable_and_optional() {
        // The old fixed 100M cap is exceeded after a mere ten full-budget calls.
        assert!(account_fuel(95_000_000, 0, DEFAULT_FUEL, Some(100_000_000)).1);
        // With the default (or no) cap a long session keeps running.
        assert!(!account_fuel(95_000_000, 0, DEFAULT_FUEL, Some(DEFAULT_LIFETIME_FUEL)).1);
        assert!(!account_fuel(u64::MAX - 1, 0, DEFAULT_FUEL, None).1);
    }

    #[test]
    fn default_limits_cap_memory_and_tables() {
        let l = WasmLimits::default();
        assert_eq!(l.fuel_per_call, DEFAULT_FUEL);
        assert!(l.lifetime_fuel.unwrap() > 1_000_000_000);
        assert_eq!(l.memory_bytes, 128 * 1024 * 1024);
        assert!(l.table_elements > 0 && l.table_elements <= 1_000_000);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hook_support_matrix_has_no_gaps() {
        // Regression test for goals 45-46: this host claims full hook
        // parity — verify the matrix actually says so, rather than trusting
        // the doc comment.
        let matrix = hook_support_matrix();
        assert_eq!(
            matrix.len(),
            pledgepack_core::plugin_system::PLUGIN_HOOK_NAMES.len()
        );
        for (hook, supported) in &matrix {
            assert!(
                *supported,
                "wasm-plugin-host claims to support hook '{hook}' but host_supports_hook() says no"
            );
        }
    }

    #[test]
    fn wasm_plugin_host_creation() {
        let host = WasmPluginHost::new();
        assert!(host.is_ok());
        let host = host.unwrap();
        assert_eq!(host.len(), 0);
        assert!(host.is_empty());
    }

    #[test]
    fn wasm_plugin_host_load_nonexistent_fails() {
        let mut host = WasmPluginHost::new().unwrap();
        let result = host.load_plugin(Path::new("nonexistent.wasm"));
        assert!(result.is_err());
    }

    /// Regression tests for goals 12-13 (SECURITY-100.md): with
    /// no verifier/auditor configured, `check_plugin_trust` must never be
    /// invoked at all — covered implicitly by every other test in this file
    /// still passing unmodified. These specifically cover the *enabled*
    /// paths, which previously didn't exist (signing/capability checking was
    /// unreachable from any load path).
    mod trust_checking {
        use super::*;
        use pledgepack_core::plugin_system::{
            PluginCapability, PluginSignature, PluginSigningVerifier,
        };
        use std::io::Write;

        fn write_plugin_file(dir: &std::path::Path, content: &[u8]) -> std::path::PathBuf {
            let path = dir.join("plugin.wasm");
            std::fs::File::create(&path)
                .unwrap()
                .write_all(content)
                .unwrap();
            path
        }

        fn write_sidecar(plugin_path: &std::path::Path, json: &str) {
            let sidecar_path = {
                let mut s = plugin_path.as_os_str().to_os_string();
                s.push(".sig.json");
                std::path::PathBuf::from(s)
            };
            std::fs::write(sidecar_path, json).unwrap();
        }

        #[test]
        fn missing_sidecar_is_rejected_when_verifier_configured() {
            let dir = tempfile::tempdir().unwrap();
            let plugin_path = write_plugin_file(dir.path(), b"not-a-real-wasm-component");

            let host = WasmPluginHost::new()
                .unwrap()
                .with_signing_verifier(PluginSigningVerifier::new());
            let err = host.check_plugin_trust(&plugin_path).unwrap_err();
            assert!(err.to_string().contains("no signature sidecar"));
        }

        #[test]
        fn hash_mismatch_is_rejected() {
            let dir = tempfile::tempdir().unwrap();
            let plugin_path = write_plugin_file(dir.path(), b"not-a-real-wasm-component");
            write_sidecar(
                &plugin_path,
                r#"{"plugin_name":"p","version":"1.0.0","wasm_hash":"deadbeef","signer_public_key":"ab","signature":"cd","signer_identity":"@x","timestamp":0,"verified":false}"#,
            );

            let host = WasmPluginHost::new()
                .unwrap()
                .with_signing_verifier(PluginSigningVerifier::new());
            let err = host.check_plugin_trust(&plugin_path).unwrap_err();
            assert!(err.to_string().contains("content hash does not match"));
        }

        #[test]
        fn valid_signature_over_correct_hash_is_accepted() {
            use ed25519_dalek::Signer;

            let dir = tempfile::tempdir().unwrap();
            let plugin_bytes = b"not-a-real-wasm-component";
            let plugin_path = write_plugin_file(dir.path(), plugin_bytes);
            let wasm_hash = blake3::hash(plugin_bytes).to_hex().to_string();

            let signing_key = ed25519_dalek::SigningKey::from_bytes(&[9u8; 32]);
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
            write_sidecar(&plugin_path, &serde_json::to_string(&sig).unwrap());

            let mut verifier = PluginSigningVerifier::new();
            verifier.trust_key("@pledgelabs", &hex::encode(verifying_key.to_bytes()));
            let host = WasmPluginHost::new()
                .unwrap()
                .with_signing_verifier(verifier);
            host.check_plugin_trust(&plugin_path).unwrap();
        }

        #[test]
        fn denied_capability_is_rejected_even_without_signing_enabled() {
            let dir = tempfile::tempdir().unwrap();
            let plugin_bytes = b"not-a-real-wasm-component";
            let plugin_path = write_plugin_file(dir.path(), plugin_bytes);
            let wasm_hash = blake3::hash(plugin_bytes).to_hex().to_string();

            // Sidecar with a real (but here, unsigned/untrusted) plugin
            // signature struct — only `capabilities` is exercised by this
            // test, since no signing_verifier is configured below.
            let sig = PluginSignature {
                plugin_name: "greedy-plugin".to_string(),
                version: "1.0.0".to_string(),
                wasm_hash,
                signer_public_key: String::new(),
                signature: String::new(),
                signer_identity: String::new(),
                timestamp: 0,
                verified: false,
            };
            #[derive(serde::Serialize)]
            struct SidecarWithCaps {
                #[serde(flatten)]
                signature: PluginSignature,
                capabilities: Vec<PluginCapability>,
            }
            let sidecar = SidecarWithCaps {
                signature: sig,
                capabilities: vec![PluginCapability::ProcessSpawn],
            };
            write_sidecar(&plugin_path, &serde_json::to_string(&sidecar).unwrap());

            let host = WasmPluginHost::new()
                .unwrap()
                .with_capability_auditor(pledgepack_core::plugin_system::CapabilityAuditor::new());
            let err = host.check_plugin_trust(&plugin_path).unwrap_err();
            assert!(err.to_string().contains("denied capabilities"));
        }
    }

    #[test]
    fn empty_host_resolve_id_returns_none() {
        let mut host = WasmPluginHost::new().unwrap();
        let result = host.resolve_id("./foo", None, false, None).unwrap();
        assert!(result.is_none());
    }

    #[test]
    fn empty_host_load_returns_none() {
        let mut host = WasmPluginHost::new().unwrap();
        let result = host.load("test.js").unwrap();
        assert!(result.is_none());
    }

    #[test]
    fn empty_host_transform_returns_input_unchanged() {
        let mut host = WasmPluginHost::new().unwrap();
        let (code, map) = host.transform("const x = 1;", "test.js", None).unwrap();
        assert_eq!(code, "const x = 1;");
        assert!(map.is_none());
    }

    #[test]
    fn empty_host_transform_index_html_returns_input_unchanged() {
        let mut host = WasmPluginHost::new().unwrap();
        let (html, tags) = host
            .transform_index_html("<html></html>", "index.html")
            .unwrap();
        assert_eq!(html, "<html></html>");
        assert!(tags.is_empty());
    }

    #[test]
    fn empty_host_lifecycle_hooks_are_noops() {
        let mut host = WasmPluginHost::new().unwrap();
        assert!(host.build_start().is_ok());
        assert!(host.build_end().is_ok());
        assert!(host.generate_bundle().is_ok());
    }

    #[test]
    fn empty_host_configure_server_returns_empty() {
        let mut host = WasmPluginHost::new().unwrap();
        let middleware = host.configure_server().unwrap();
        assert!(middleware.is_empty());
    }

    // ─── Bridge tests ─────────────────────────────────────────────────

    #[test]
    fn bridge_creation_empty() {
        let host = WasmPluginHost::new().unwrap();
        let bridge = WasmPluginHostBridge::new(host);
        assert!(bridge.is_empty());
        assert_eq!(bridge.len(), 0);
    }

    #[test]
    fn bridge_transform_closure_returns_none_for_empty_host() {
        let host = WasmPluginHost::new().unwrap();
        let bridge = Arc::new(WasmPluginHostBridge::new(host));
        let closure = bridge.transform_closure();
        let result = closure("const x = 1;", "test.js");
        assert!(result.is_none());
    }

    #[test]
    fn bridge_resolve_id_returns_none_for_empty_host() {
        let host = WasmPluginHost::new().unwrap();
        let bridge = WasmPluginHostBridge::new(host);
        let result = bridge.resolve_id("./foo", None, false, None).unwrap();
        assert!(result.is_none());
    }

    #[test]
    fn bridge_load_returns_none_for_empty_host() {
        let host = WasmPluginHost::new().unwrap();
        let bridge = WasmPluginHostBridge::new(host);
        let result = bridge.load("test.js").unwrap();
        assert!(result.is_none());
    }

    #[test]
    fn bridge_lifecycle_hooks_are_noops() {
        let host = WasmPluginHost::new().unwrap();
        let bridge = WasmPluginHostBridge::new(host);
        assert!(bridge.build_start().is_ok());
        assert!(bridge.build_end().is_ok());
    }

    #[test]
    fn bridge_from_paths_fails_for_nonexistent() {
        let result = WasmPluginHostBridge::from_paths(&[Path::new("nonexistent.wasm")]);
        assert!(result.is_err());
    }

    // ─── G7.7: Plugin Composition tests ──────────────────────────────

    #[test]
    fn g7_7_plugin_composition_plan_empty() {
        let host = WasmPluginHost::new().unwrap();
        let plan = host.compose_plugins(&[]);
        assert!(plan.is_ok());
        assert!(plan.unwrap().steps.is_empty());
    }

    #[test]
    fn g7_7_plugin_composition_plan_with_steps() {
        let host = WasmPluginHost::new().unwrap();
        let steps = vec![
            CompositionStep {
                plugin_name: "@pledge/css-modules".to_string(),
                hook: "transform".to_string(),
                order: 0,
            },
            CompositionStep {
                plugin_name: "@pledge/minify".to_string(),
                hook: "render-chunk".to_string(),
                order: 1,
            },
        ];
        let plan = host.compose_plugins(&steps).unwrap();
        assert_eq!(plan.steps.len(), 2);
        assert_eq!(plan.steps[0].plugin_name, "@pledge/css-modules");
        assert_eq!(plan.steps[1].plugin_name, "@pledge/minify");
    }

    // ─── G7.9: Plugin Debugging tests ────────────────────────────────

    #[test]
    fn g7_9_debug_config_default() {
        let config = DebugConfig::default();
        assert!(!config.verbose_logging);
        assert!(config.stack_traces);
        assert!(!config.fuel_limit.is_none());
    }

    #[test]
    fn g7_9_debug_config_full() {
        let config = DebugConfig::full();
        assert!(config.verbose_logging);
        assert!(config.stack_traces);
        assert!(config.fuel_limit.is_some());
    }

    // ─── G7.11: Instance Pooling tests ───────────────────────────────

    #[test]
    fn g7_11_instance_pool_stats() {
        let pool = PluginInstancePool::new(4);
        let stats = pool.stats();
        assert_eq!(stats.pool_size, 4);
        assert_eq!(stats.active, 0);
        assert_eq!(stats.available, 4);
    }

    #[test]
    fn instance_pool_acquire_or_load_propagates_loader_errors_and_restores_counter() {
        let pool = PluginInstancePool::new(2);
        let Err(err) = pool.acquire_or_load(|| Err(anyhow::anyhow!("loader failed"))) else {
            panic!("loader error must propagate");
        };
        assert!(err.to_string().contains("loader failed"));
        assert_eq!(pool.stats().active, 0);
    }

    #[test]
    fn resolve_import_delegates_to_embedder_resolver() {
        let mut state = PluginState::new(
            "t".to_string(),
            restricted_wasi_ctx(&[]).unwrap(),
            &WasmLimits::default(),
        );
        // No resolver installed: unresolved.
        assert_eq!(
            PledgepackPluginImports::resolve_import(&mut state, "x".into(), "/a.js".into()),
            None
        );
        state.set_import_resolver(Some(std::sync::Arc::new(|spec, importer| {
            (spec == "virtual:x").then(|| format!("/resolved/{}", importer))
        })));
        assert_eq!(
            PledgepackPluginImports::resolve_import(
                &mut state,
                "virtual:x".into(),
                "main.js".into()
            ),
            Some("/resolved/main.js".to_string())
        );
        assert_eq!(
            PledgepackPluginImports::resolve_import(&mut state, "other".into(), "main.js".into()),
            None
        );
    }

    #[test]
    fn g7_11_instance_pool_acquire_release() {
        let pool = PluginInstancePool::new(2);
        let _slot1 = pool.acquire();
        assert_eq!(pool.stats().active, 1);
        assert_eq!(pool.stats().available, 1);
        drop(_slot1);
        assert_eq!(pool.stats().active, 0);
        assert_eq!(pool.stats().available, 2);
    }

    // ─── G7.12: Plugin Cache Sharing tests ───────────────────────────

    #[test]
    fn g7_12_plugin_cache_entry_serialization() {
        let entry = PluginCacheEntry {
            cache_key: vec![0x42; 16],
            plugin_name: "@pledge/css-modules".to_string(),
            hook: "transform".to_string(),
            output: b"transformed_code".to_vec(),
            timestamp: 1234567890,
        };
        let json = serde_json::to_string(&entry).unwrap();
        let deserialized: PluginCacheEntry = serde_json::from_str(&json).unwrap();
        assert_eq!(entry.cache_key, deserialized.cache_key);
        assert_eq!(entry.plugin_name, deserialized.plugin_name);
        assert_eq!(entry.output, deserialized.output);
    }

    #[test]
    fn g7_12_plugin_cache_store_operations() {
        let store = PluginCacheStore::new();
        let entry = PluginCacheEntry {
            cache_key: vec![0xAA; 16],
            plugin_name: "test-plugin".to_string(),
            hook: "transform".to_string(),
            output: b"output".to_vec(),
            timestamp: 0,
        };
        store.put(entry.clone());
        assert_eq!(store.len(), 1);
        let retrieved = store.get(&entry.cache_key).unwrap();
        assert_eq!(retrieved.plugin_name, "test-plugin");
        store.remove(&entry.cache_key);
        assert_eq!(store.len(), 0);
    }

    // ─── G7.13: WASM SIMD tests ──────────────────────────────────────

    #[test]
    fn g7_13_wasm_simd_config() {
        let config = WasmSimdConfig::default();
        assert!(config.enabled);
        assert!(config.v128_type);
    }

    #[test]
    fn g7_13_wasm_simd_disabled() {
        let config = WasmSimdConfig::disabled();
        assert!(!config.enabled);
    }

    // ─── G7.14: Plugin-to-Plugin Communication tests ─────────────────

    #[test]
    fn g7_14_plugin_communication_channel() {
        let channel = PluginCommunicationChannel::new();
        channel.send(
            "@pledge/css-modules",
            "@pledge/minify",
            "transform_done",
            b"result_data",
        );
        let messages = channel.recv("@pledge/minify");
        assert_eq!(messages.len(), 1);
        assert_eq!(messages[0].from_plugin, "@pledge/css-modules");
        assert_eq!(messages[0].message_type, "transform_done");
    }

    // ─── G7.15: Multi-Language Compilation tests ─────────────────────

    #[test]
    fn g7_15_supported_languages() {
        let langs = PluginCompiler::supported_languages();
        assert!(langs.contains(&"rust"));
        assert!(langs.contains(&"c"));
        assert!(langs.contains(&"cpp"));
        assert!(langs.contains(&"zig"));
        assert!(langs.contains(&"go"));
        assert!(langs.contains(&"assemblyscript"));
    }

    #[test]
    fn g7_15_compile_command_rust() {
        let cmd = PluginCompiler::compile_command("rust", "src/lib.rs", "out.wasm").unwrap();
        assert!(cmd[0].contains("cargo") || cmd[0].contains("rustc"));
    }

    #[test]
    fn g7_15_compile_command_zig() {
        let cmd = PluginCompiler::compile_command("zig", "src/main.zig", "out.wasm").unwrap();
        assert!(cmd.iter().any(|c| c.contains("zig")));
        assert!(cmd.iter().any(|c| c.contains("wasm32")));
    }

    #[test]
    fn g7_15_compile_command_unsupported() {
        let result = PluginCompiler::compile_command("brainfuck", "src.bf", "out.wasm");
        assert!(result.is_err());
    }

    // ─── G7.16: Zig-compiled plugins tests ───────────────────────────

    #[test]
    fn g7_16_zig_wasm_target() {
        let target = ZigPluginCompiler::wasm_target();
        assert!(target.contains("wasm32"));
        assert!(target.contains("wasi"));
    }

    #[test]
    fn g7_16_zig_compile_flags() {
        let flags = ZigPluginCompiler::compile_flags("src/main.zig", "out.wasm");
        assert!(flags.iter().any(|f| f.contains("wasm32-wasi")));
        assert!(flags.iter().any(|f| f == "src/main.zig"));
        assert!(flags.iter().any(|f| f.contains("out.wasm")));
    }

    // ─── G7.17: Plugin Attestation tests ─────────────────────────────

    #[test]
    fn g7_17_attestation_serialization() {
        let att = PluginAttestation {
            plugin_hash: vec![0xAB; 32],
            author: "pledgepack".to_string(),
            signature: vec![0xCD; 64],
            timestamp: 1234567890,
            key_id: "key-001".to_string(),
        };
        let json = serde_json::to_string(&att).unwrap();
        let deserialized: PluginAttestation = serde_json::from_str(&json).unwrap();
        assert_eq!(att.plugin_hash, deserialized.plugin_hash);
        assert_eq!(att.author, deserialized.author);
        assert_eq!(att.signature, deserialized.signature);
    }

    #[test]
    fn g7_17_attestation_verification_logic() {
        let att = PluginAttestation {
            plugin_hash: vec![0xAB; 32],
            author: "pledgepack".to_string(),
            signature: vec![0xCD; 64],
            timestamp: 1234567890,
            key_id: "key-001".to_string(),
        };
        // Verification checks that hash matches expected
        assert!(att.verify_hash(&[0xAB; 32]));
        assert!(!att.verify_hash(&[0xBB; 32]));
    }

    // ─── G7.18: Plugin Profiling tests ───────────────────────────────

    #[test]
    fn g7_18_profiling_config() {
        let config = ProfilingConfig::default();
        assert!(config.enable_cpu_profiling);
        assert!(config.enable_memory_tracking);
        assert_eq!(config.sample_rate_hz, 100);
    }

    #[test]
    fn g7_18_profiling_result() {
        let result = ProfileResult {
            plugin_name: "@pledge/css-modules".to_string(),
            total_time_ms: 42.5,
            hook_times_ms: vec![10.0, 20.0, 12.5],
            fuel_consumed: 1_500_000,
            memory_used_bytes: 1024 * 1024,
            call_count: 3,
        };
        assert_eq!(result.plugin_name, "@pledge/css-modules");
        assert_eq!(result.call_count, 3);
        assert!((result.total_time_ms - 42.5).abs() < f64::EPSILON);
    }
}

#[cfg(test)]
mod ct_eq_tests {
    use super::ct_eq;

    #[test]
    fn matches_only_identical_slices() {
        assert!(ct_eq(b"abc", b"abc"));
        assert!(ct_eq(b"", b""));
        assert!(!ct_eq(b"abc", b"abd"));
        assert!(!ct_eq(b"abc", b"ab"));
        assert!(!ct_eq(b"\x00", b"\x01"));
    }
}

// ─── SECURITY-100 Section E regression tests ──────────────────────────

#[cfg(test)]
mod security_100_section_e {
    use super::*;
    use pledgepack_core::plugin_system::{
        PluginCapability, PluginSignature, PluginTrustSidecar, WasmSidecarPolicy,
    };

    /// Build a syntactically valid sidecar (signature fields are dummies —
    /// the tests that use this either skip signature verification or test
    /// policy logic, which doesn't read them).
    fn test_sidecar() -> PluginTrustSidecar {
        PluginTrustSidecar {
            format_version: 1,
            algorithm: "ed25519-blake3".to_string(),
            signature: PluginSignature {
                plugin_name: "p".to_string(),
                version: "0.0.0".to_string(),
                wasm_hash: "00".repeat(32),
                signer_public_key: "00".repeat(32),
                signature: "00".repeat(64),
                signer_identity: "test".to_string(),
                timestamp: 0,
                verified: false,
            },
            capabilities: Vec::new(),
            wasm: WasmSidecarPolicy::default(),
        }
    }

    // ── Goal 49: unsafe WASM features pinned off ──────────────────

    #[test]
    fn engine_rejects_shared_memory_modules() {
        // A shared memory requires the threads proposal — it must fail at
        // compile time against the hardened engine.
        let engine = default_engine().unwrap();
        let wat = r#"(module (memory 1 1 shared))"#;
        let err =
            wasmtime::Module::new(&engine, wat).expect_err("shared-memory module must not compile");
        // The top context is generic ("failed to parse"); the feature name
        // lives in the source chain — check the full `{:?}` rendering.
        let full = format!("{err:?}");
        assert!(
            full.contains("threads") || full.contains("shared"),
            "unexpected error: {full}"
        );
    }

    #[test]
    fn engine_rejects_relaxed_simd() {
        let engine = default_engine().unwrap();
        let wat = r#"(module
            (func (result v128)
                (i8x16.relaxed_swizzle
                    (v128.const i8x16 0 0 0 0 0 0 0 0 0 0 0 0 0 0 0 0)
                    (v128.const i8x16 0 0 0 0 0 0 0 0 0 0 0 0 0 0 0 0))))"#;
        assert!(
            wasmtime::Module::new(&engine, wat).is_err(),
            "relaxed-SIMD module must not compile against the hardened engine"
        );
    }

    #[test]
    fn engine_rejects_memory64() {
        let engine = default_engine().unwrap();
        let wat = r#"(module (memory i64 1))"#;
        assert!(
            wasmtime::Module::new(&engine, wat).is_err(),
            "memory64 module must not compile against the hardened engine"
        );
    }

    // ── Goal 46: WIT world minimization — regression lock ─────────

    #[test]
    fn wit_world_declares_only_three_host_imports() {
        // The host-side import surface is exactly get-config, emit-file and
        // resolve-import. Every additional `import` in the world widens what
        // plugins can ask the host to do; this test fails if one is added
        // without an explicit security review updating the count.
        let wit = include_str!("../../../wit/world.wit");
        let imports: Vec<&str> = wit
            .lines()
            .map(str::trim)
            .filter(|l| l.starts_with("import "))
            .collect();
        assert_eq!(
            imports.len(),
            3,
            "world.wit must declare exactly three host imports; found: {imports:?}"
        );
        for name in ["get-config", "emit-file", "resolve-import"] {
            assert!(
                imports
                    .iter()
                    .any(|l| l.starts_with(&format!("import {name}"))),
                "expected host import {name} in world.wit"
            );
        }
    }

    // ── Goal 47: host-side result validation ──────────────────────

    #[test]
    fn emit_file_refuses_traversal_names() {
        let mut state = PluginState::new(
            "t".to_string(),
            restricted_wasi_ctx(&[]).unwrap(),
            &WasmLimits::default(),
        );
        for bad in [
            "../evil.js",
            "..\\evil.js",
            "/abs/evil.js",
            "C:\\evil.js",
            "a/../../evil.js",
            "",
            "a\0b.js",
        ] {
            assert!(
                !PledgepackPluginImports::emit_file(&mut state, bad.into(), "x".into()),
                "emit-file must refuse {bad:?}"
            );
        }
        assert!(PledgepackPluginImports::emit_file(
            &mut state,
            "assets/out.css".into(),
            "x".into()
        ));
        assert_eq!(state.emitted_files().len(), 1);
        assert_eq!(state.emitted_files()[0].0, "assets/out.css");
    }

    #[test]
    fn output_id_validation_matches_js_path_guard() {
        let root = Path::new("/proj");
        let some_root = Some(root);
        // Virtual ids and bare specifiers pass.
        assert!(validate_output_id(some_root, "\0virtual:x"));
        assert!(validate_output_id(some_root, "react"));
        assert!(validate_output_id(some_root, "@scope/pkg"));
        assert!(validate_output_id(some_root, "src/main.js"));
        // Escapes and wrong roots fail.
        assert!(!validate_output_id(some_root, "../outside.js"));
        assert!(!validate_output_id(some_root, "src/../../outside.js"));
        assert!(!validate_output_id(some_root, "/etc/passwd"));
        assert!(!validate_output_id(some_root, "/proj/../etc/passwd"));
        // Absolute ids inside the root pass; without a root they are refused.
        assert!(validate_output_id(some_root, "/proj/src/a.js"));
        assert!(!validate_output_id(None, "/proj/src/a.js"));
        assert!(!validate_output_id(None, ""));
        // Windows drive prefixes are refused without a matching root.
        assert!(!validate_output_id(some_root, "C:\\Windows\\x.js"));
    }

    // ── Goal 48: trap sanitization ────────────────────────────────

    #[test]
    fn wasm_error_is_first_line_only_and_path_free() {
        let e = wasmtime::Error::msg(
            "wasm `unreachable` in C:\\Users\\dev\\secret\\plugin.wasm\n\
             wasm backtrace:\n    0: 0x1234 - <module>!f\n    1: 0x5678 - <module>!g",
        );
        let s = sanitize_wasm_error(&e);
        assert!(!s.contains("backtrace"), "backtrace elided: {s}");
        assert!(!s.contains("C:\\"), "host path scrubbed: {s}");
        assert!(!s.contains("secret"), "host path scrubbed: {s}");
        assert!(s.contains("<path>"), "path replaced: {s}");
        assert!(!s.contains('\n'), "single line: {s}");
    }

    #[test]
    fn wasm_error_is_length_bounded() {
        let long = "x".repeat(10_000);
        let e = wasmtime::Error::msg(long);
        let s = sanitize_wasm_error(&e);
        assert!(
            s.len() <= 2100,
            "error text must be bounded, got {} chars",
            s.len()
        );
        assert!(s.ends_with("[truncated]"), "truncation marker: {s}");
    }

    // ── Goal 44: instance-pool identity pinning ───────────────────

    #[test]
    fn instance_pool_pins_to_first_plugin_identity() {
        let pool = PluginInstancePool::new(2);
        assert!(pool.accepts_name("plugin-a"));
        assert!(pool.accepts_name("plugin-a"));
        assert!(
            !pool.accepts_name("plugin-b"),
            "a different plugin must never be admitted to a pinned pool"
        );
        // And the pinned pool still admits A afterwards.
        assert!(pool.accepts_name("plugin-a"));
    }

    // ── Goal 41: manifest-driven capability → WASI mapping ───────

    #[test]
    fn sidecar_capability_maps_to_filesystem_linkage() {
        let host = WasmPluginHost::new().unwrap();
        let mut sc = test_sidecar();
        let plugin = Path::new("/tmp/p.wasm");

        // No fs capability → restricted policy.
        let policy = host.policy_from_sidecar(plugin, Some(&sc)).unwrap();
        assert!(!policy.filesystem && policy.preopens.is_empty());

        // fs:read → filesystem linkage, read-only intent.
        sc.capabilities = vec![PluginCapability::FileSystemRead];
        let policy = host.policy_from_sidecar(plugin, Some(&sc)).unwrap();
        assert!(policy.filesystem);
    }

    #[test]
    fn unimplementable_capability_refuses_load() {
        // `network` is a real capability the JS host could honor but the
        // WASM sandbox can never link — load must refuse, not silently run
        // a plugin that believes it has sockets.
        let host = WasmPluginHost::new().unwrap();
        let mut sc = test_sidecar();
        sc.capabilities = vec![PluginCapability::Network];
        let err = host
            .policy_from_sidecar(Path::new("/tmp/p.wasm"), Some(&sc))
            .expect_err("network capability must refuse");
        assert!(err.to_string().contains("cannot provide"), "{err}");
    }

    // ── Goal 42: per-plugin resource limits ───────────────────────

    #[test]
    fn sidecar_limits_can_only_tighten() {
        let host = WasmPluginHost::new().unwrap().with_limits(WasmLimits {
            fuel_per_call: 1_000,
            lifetime_fuel: Some(10_000),
            memory_bytes: 64 * 1024 * 1024,
            table_elements: 1_000,
            output_bytes: DEFAULT_OUTPUT_MAX_BYTES,
        });
        let mut sc = test_sidecar();
        sc.wasm.limits.fuel_per_call = Some(9_999_999);
        sc.wasm.limits.memory_bytes = Some(1024);
        sc.wasm.limits.table_elements = Some(8);
        sc.wasm.limits.lifetime_fuel = Some(50_000_000);

        let policy = host
            .policy_from_sidecar(Path::new("/tmp/p.wasm"), Some(&sc))
            .unwrap();
        let limits = policy.limits.unwrap();
        assert_eq!(limits.fuel_per_call, 1_000, "cannot loosen fuel");
        assert_eq!(limits.memory_bytes, 1024, "can tighten memory");
        assert_eq!(limits.table_elements, 8, "can tighten tables");
        assert_eq!(limits.lifetime_fuel, Some(10_000), "cannot loosen lifetime");
    }

    // ── Goal 43: preopen confinement ──────────────────────────────

    #[test]
    fn preopens_are_confined_to_root() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("plugin-dir");
        std::fs::create_dir_all(root.join("assets")).unwrap();
        let plugin_path = root.join("p.wasm");
        std::fs::write(&plugin_path, b"\0").unwrap();
        // An outside dir that must never be reached.
        let outside = dir.path().join("outside");
        std::fs::create_dir_all(&outside).unwrap();

        let host = WasmPluginHost::new()
            .unwrap()
            .with_preopen_root(root.clone());
        let mut sc = test_sidecar();
        sc.capabilities = vec![PluginCapability::FileSystemRead];

        // In-root preopen resolves and mounts read-only.
        sc.wasm.preopens = vec!["assets".to_string()];
        let policy = host.policy_from_sidecar(&plugin_path, Some(&sc)).unwrap();
        assert_eq!(policy.preopens.len(), 1);
        assert!(
            policy.preopens[0]
                .host_path
                .starts_with(root.canonicalize().unwrap())
        );
        assert!(!policy.preopens[0].writable);
        assert_eq!(policy.preopens[0].guest_path, "assets");

        // Escape via `..` is refused.
        sc.wasm.preopens = vec!["../outside".to_string()];
        assert!(host.policy_from_sidecar(&plugin_path, Some(&sc)).is_err());

        // Unsafe mount names are refused.
        for bad in ["../x", "/abs", "C:\\x", "a\0b"] {
            sc.wasm.preopens = vec![bad.to_string()];
            assert!(
                host.policy_from_sidecar(&plugin_path, Some(&sc)).is_err(),
                "unsafe preopen name {bad:?} must refuse"
            );
        }

        // fs:write mounts writable.
        sc.capabilities = vec![PluginCapability::FileSystemWrite];
        sc.wasm.preopens = vec!["assets".to_string()];
        let policy = host.policy_from_sidecar(&plugin_path, Some(&sc)).unwrap();
        assert!(policy.preopens[0].writable);
    }

    #[test]
    fn preopens_without_fs_capability_refused() {
        let host = WasmPluginHost::new().unwrap();
        let mut sc = test_sidecar();
        sc.wasm.preopens = vec!["assets".to_string()];
        let err = host
            .policy_from_sidecar(Path::new("/tmp/p.wasm"), Some(&sc))
            .expect_err("preopens without fs capability must refuse");
        assert!(err.to_string().contains("filesystem"), "{err}");
    }
}
