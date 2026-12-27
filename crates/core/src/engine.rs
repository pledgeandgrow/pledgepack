// Build engine: orchestrates the entire build pipeline
//
// This is the "Turbo engine" equivalent — a function-level
// incremental computation system that caches aggressively
// and only recomputes what changed.

use crate::asset_emit::Assets;
use crate::config::PledgeConfig;
use crate::module::{ModuleId, ModuleKind, ResolvedModule};
use crate::module_graph::SerializableModuleGraph;
use crate::plugin_hooks::{HookRunner, PluginHooks};
use anyhow::{Context, Result, bail};
use dashmap::DashMap;
use pledgepack_native_sys::Graph;
use rayon::prelude::*;
use regex::Regex;
use serde::{Deserialize, Serialize};
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use tracing::{debug, info, warn};

/// Remove `<script ... src="{entry}">...</script>` tags from an HTML
/// template for each of `entries` (matched with or without a leading `/`,
/// since `entries` come from `config.entry` — typically written without one,
/// e.g. `"src/index.tsx"` — while the template's own markup conventionally
/// uses an absolute path, e.g. `src="/src/index.tsx"`).
///
/// Production HTML generation (see `emit()`) inserts a new `<script>` tag
/// pointing at the built, hashed chunk for each entry; without this, the
/// template's original dev-mode entry tag (loading the raw, untransformed
/// source file) is left in place alongside it, producing a page that 404s
/// trying to load a source path the production output never serves.
fn remove_entry_script_tags(html: &str, entries: &[String]) -> String {
    let mut html = html.to_string();
    for entry in entries {
        let normalized = entry.replace('\\', "/");
        let trimmed = normalized.trim_start_matches("./").trim_start_matches('/');
        // Matches a self-closed-content `<script ...src="{entry}"...></script>`
        // tag regardless of attribute order, with `/`, `./` or no prefix in
        // the markup, quoted or unquoted.
        let e = regex::escape(trimmed);
        let pattern = format!(
            r#"(?s)<script\b[^>]*\bsrc\s*=\s*(?:["'](?:\./|/)?{e}["'][^>]*|(?:\./|/)?{e}(?:[\s/][^>]*)?)>\s*</script>\s*\n?"#
        );
        if let Ok(re) = Regex::new(&pattern) {
            html = re.replace_all(&html, "").into_owned();
        }
    }
    html
}

/// Replace the full runtime at the start of each chunk with one that keeps
/// only the helpers these chunks call ([`crate::bundle::runtime_prelude_for`]).
fn trim_runtime<'a>(chunks: impl Iterator<Item = &'a mut String>) {
    let full = crate::bundle::compact_runtime(crate::bundle::RUNTIME_PRELUDE);
    let chunks: Vec<&mut String> = chunks.collect();
    let mut code = String::new();
    for c in &chunks {
        code.push_str(c.strip_prefix(full.as_str()).unwrap_or(c));
    }
    let trimmed = crate::bundle::runtime_prelude_for(&code);
    for c in chunks {
        if c.starts_with(full.as_str()) {
            c.replace_range(..full.len(), &trimmed);
        }
    }
}

/// Bump when a change to the transform pipeline changes its output for the
/// same input (minifier options, env inlining, …). Part of every transform
/// cache key, so stale outputs are never reused across such changes.
/// 1: production mangles top-level names of wrapped script/CJS modules.
/// 2: mangled names reach codegen (scoping from `Minifier::minify`).
/// 3: deps include the JSX runtime import the transform adds.
/// 4: binary assets are transformed from their file bytes, not lossy text.
/// 5: client builds replace private `process.env.X` / `import.meta.env.X`
///    reads with `undefined` (SECURITY-100 #70).
/// 6: `with { type: 'css' }` imports become constructed stylesheets.
/// 7: server builds lower syntax to `engines.node` (ROADMAP-2 goal 120);
///    the syntax target is part of the transform cache key.
/// 8: JSON/TOML modules export no reserved word (`default`) as a named
///    `const`; browser builds apply package.json `browser` maps (ROADMAP-2
///    goal 155), which changes cached module graphs.
/// 9: imports are found by the parser; dev modules carry no Fast Refresh
///    stub; assets, CSS Modules and `import.meta.glob` compile differently
///    (ROADMAP-3).
/// 13: `define` and environment values go into the syntax tree.
/// 16: a directory's own package.json decides its file (cached module graphs).
pub(crate) const TRANSFORM_REVISION: u32 = 16;

/// Maximum number of modules the engine will hold before bailing.
/// Protects against unbounded memory growth on pathological builds.
const MAX_MODULES: usize = 50_000;

/// Module count at which we start warning about memory usage.
const WARN_MODULES: usize = 10_000;

// PR-100 goal 91: `read_file_bytes_mmap` was removed
// from here — zero call sites; `module_graph.rs` and `asset_pipeline.rs`
// each have their own mmap-based readers already wired into real call paths.

/// How often, and how far apart, a busy output lock is retried.
const LOCK_RETRIES: u32 = 10;
const LOCK_RETRY_DELAY: std::time::Duration = std::time::Duration::from_millis(50);

/// File-based lock guarding the output directory against concurrent builds.
///
/// Two `pledge build` processes writing to the same `out_dir` can corrupt
/// each other's output (both wipe and recreate the directory). The lock
/// file lives in the build cache (`<cache.dir>/locks/<hash of out_dir>.lock`),
/// not inside `out_dir` (emit() deletes and recreates it) and not next to it:
/// PledgeStack's output dirs are `.pledge/client` and `.pledge/server`, so a
/// lock beside them landed inside `.pledge/`, the tree `pledge verify`
/// compares, and every build differed from the last.
///
/// The lock is an OS file lock (`File::try_lock`) on that file
/// (BUGS-2026-12-17 pledgepack #31): the kernel releases it when the holder
/// exits or crashes, so there is no age-based stale reclaim for two builds
/// to race on, and a build of any length keeps its lock. The file itself is
/// left in place after the build: deleting it would let a waiter lock the
/// unlinked file while a third build locks a new one at the same path.
struct OutputLock {
    /// Held for the guard's lifetime; dropping it releases the lock.
    _file: Option<std::fs::File>,
}

impl OutputLock {
    /// Acquire the output lock for `out_dir`, or bail if another build
    /// holds it.
    fn acquire(out_dir: &Path, cache_dir: &Path) -> Result<Self> {
        use sha2::Digest;
        use std::io::Write;
        // Key the lock on the output dir's real path, so two builds that
        // spell it differently (relative, via a symlink) share one lock.
        let parent = out_dir.parent().unwrap_or_else(|| Path::new("."));
        std::fs::create_dir_all(parent)?;
        let parent = parent
            .canonicalize()
            .unwrap_or_else(|_| parent.to_path_buf());
        let real = match out_dir.file_name() {
            Some(name) => parent.join(name),
            None => parent,
        };
        let key = hex::encode(&sha2::Sha256::digest(real.to_string_lossy().as_bytes())[..16]);
        let lock_path = cache_dir.join("locks").join(format!("{key}.lock"));

        if let Some(parent) = lock_path.parent() {
            std::fs::create_dir_all(parent)?;
        }

        let mut file = std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(&lock_path)?;
        // A lock that is busy for a moment is not always another build: a
        // child process this one (or a thread of it) is spawning holds a
        // copy of every descriptor between fork and exec, and an flock is
        // held while any copy is open. Retry for half a second before
        // reporting a concurrent build, which holds it far longer.
        let mut attempt = 0;
        let locked = loop {
            match file.try_lock() {
                Err(std::fs::TryLockError::WouldBlock) if attempt < LOCK_RETRIES => {
                    attempt += 1;
                    std::thread::sleep(LOCK_RETRY_DELAY);
                }
                other => break other,
            }
        };
        match locked {
            Ok(()) => {}
            Err(std::fs::TryLockError::WouldBlock) => bail!(
                "Another build process is writing {} (it holds the lock on {}).",
                crate::display_path(out_dir),
                crate::display_path(&lock_path)
            ),
            Err(std::fs::TryLockError::Error(e)) if e.kind() == std::io::ErrorKind::Unsupported => {
                // A filesystem without locks: build unlocked rather than
                // refuse every build.
                tracing::warn!(
                    "{}: file locks are not supported here; concurrent builds are not detected",
                    crate::display_path(&lock_path)
                );
                return Ok(Self { _file: None });
            }
            Err(std::fs::TryLockError::Error(e)) => return Err(e.into()),
        }
        // Diagnostics only: which process holds it.
        let _ = file.set_len(0);
        let _ = writeln!(file, "pid {}", std::process::id());
        Ok(Self { _file: Some(file) })
    }
}

/// Manifest entry for build manifest.json with entry-to-chunk mapping
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ManifestEntry {
    /// Hashed output filename (e.g., "index.a1b2c3d4.js")
    pub file: String,
    /// Whether this is an entry point
    pub is_entry: bool,
    /// Whether this is a CSS file
    pub is_css: bool,
    /// Whether this is an async chunk (dynamic import)
    pub is_async: bool,
    /// Dynamic imports this module depends on
    pub imports: Vec<String>,
    /// CSS file associated with this module (if any)
    pub css: Option<String>,
}

/// A chunk of modules produced by the optimizer that should be emitted as a
/// single output file. This mirrors `pledgepack_optimizer::Chunk` but lives in
/// core to avoid a cyclic dependency (optimizer depends on core, not vice
/// versa). The CLI converts optimizer chunks into this representation before
/// passing them to `BuildEngine::emit_with_chunks`.
#[derive(Debug, Clone)]
pub struct EmitChunk {
    /// Chunk identifier (e.g., "entry-0", "vendor", "shared")
    pub id: String,
    /// Module IDs that belong to this chunk
    pub modules: Vec<ModuleId>,
    /// Whether this is an entry chunk (vs. vendor/shared/async)
    pub is_entry: bool,
    /// Whether this chunk is only loaded on demand via `import()` — its
    /// modules are registered through `__pp_manifest.js` + `__pp.dyn` rather
    /// than a static `<script>` tag.
    pub is_async: bool,
    /// Modules eliminated by tree shaking — emitted as empty `__pp.def`
    /// stubs so `__pp.req` still resolves at their (unused) import sites.
    pub stubbed: Vec<ModuleId>,
    /// Export-demand analysis from the optimizer, driving statement-level
    /// export pruning during lowering. `None` disables pruning entirely —
    /// the safe default for every path that didn't run the optimizer.
    pub export_demand: Option<ExportDemand>,
}

/// Which export names each module must still provide, and which modules
/// are *opaque* — reached through an edge whose name-level demand could
/// not be tracked (namespace imports, `export *`, dynamic `import()`,
/// aliases, unmatched specifiers, entries). Produced by the optimizer and
/// mirrored here to avoid a cyclic dependency.
#[derive(Debug, Clone, Default)]
pub struct ExportDemand {
    /// Export names provably demanded of each module. Absent ⇒ no names
    /// demanded (every export prunable). Ignored for `opaque` modules.
    pub used: HashMap<ModuleId, HashSet<String>>,
    /// Modules whose full export surface must be preserved.
    pub opaque: HashSet<ModuleId>,
    /// Stubbed modules that still run what they import, in order.
    pub effects: HashMap<ModuleId, Vec<ModuleId>>,
}

impl ExportDemand {
    /// Whether the stub `module` runs other modules.
    fn has_effects(&self, module: ModuleId) -> bool {
        self.effects.get(&module).is_some_and(|l| !l.is_empty())
    }

    /// The export names `module` must keep, or `None` when pruning is
    /// unsafe for it (opaque / no demand data).
    pub fn keep_set(&self, module: ModuleId) -> Option<HashSet<String>> {
        if self.opaque.contains(&module) {
            None
        } else {
            Some(self.used.get(&module).cloned().unwrap_or_default())
        }
    }
}

/// Top of every CONTRACT-V3 server chunk (after its static imports): a
/// module-scope `require` for externals and Node builtins.
const SERVER_CHUNK_HEADER: &str = "import { createRequire as __ppCreateRequire } from \"node:module\";\nvar require = __ppCreateRequire(import.meta.url);\n";

/// Tail of a server entry chunk: run the entry module and re-export its
/// exports as real ES exports.
fn server_entry_exports(key: &str, names: &[String]) -> String {
    let mut s = format!(
        "var __pp_e = __pp.req({});\n",
        crate::bundle::js_str_pub(key)
    );
    let mut specs = Vec::new();
    for (i, n) in names.iter().filter(|n| n.as_str() != "default").enumerate() {
        s.push_str(&format!(
            "var __pp_x{i} = __pp_e[{}];\n",
            crate::bundle::js_str_pub(n)
        ));
        let simple = n
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '$')
            && !n.starts_with(|c: char| c.is_ascii_digit());
        if simple {
            specs.push(format!("__pp_x{i} as {n}"));
        } else {
            specs.push(format!("__pp_x{i} as {}", crate::bundle::js_str_pub(n)));
        }
    }
    if names.iter().any(|n| n == "default") {
        s.push_str("export default __pp_e.default;\n");
    } else {
        s.push_str("export default __pp_e;\n");
    }
    if !specs.is_empty() {
        s.push_str(&format!("export {{ {} }};\n", specs.join(", ")));
    }
    s
}

/// One emitted CONTRACT-V3 client chunk (paths relative to the out dir).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ClientChunkOut {
    /// `client/<name>.<hash>.js`
    pub file: String,
    /// Extracted CSS of this chunk's modules, if any.
    pub css: Option<String>,
    /// Chunks this chunk imports, in import order.
    pub imports: Vec<String>,
    /// Images, fonts and other files its modules and CSS reference
    /// (`client/<stem>.<hash>.<ext>`, goal 111).
    pub assets: Vec<String>,
}

/// Result of [`BuildEngine::emit_client_v3`]: `chunks` is parallel to the
/// plan's chunks.
#[derive(Debug, Clone, Default)]
pub struct ClientEmit {
    pub chunks: Vec<ClientChunkOut>,
    /// `client/__pp_lazy.<hash>.js` when the plan has lazy chunks.
    pub lazy_map: Option<String>,
    /// With bare chunk imports: specifier (`@pp-chunk/shared`) → file
    /// (`client/shared.<hash>.js`) for every chunk and the lazy map.
    pub import_map: std::collections::BTreeMap<String, String>,
}

/// Bare specifier prefix of chunks in import-map mode (goal 123).
pub const CHUNK_SPECIFIER_PREFIX: &str = "@pp-chunk/";

/// `shared.1a2b3c4d.js` → `shared`; `route-orders.js` → `route-orders`.
fn chunk_stem(file: &str) -> &str {
    let f = file.strip_suffix(".js").unwrap_or(file);
    match f.rsplit_once('.') {
        Some((stem, hash)) if hash.len() == 8 && hash.bytes().all(|b| b.is_ascii_hexdigit()) => {
            stem
        }
        _ => f,
    }
}

/// Which modules of a chunk are folded into another (ROADMAP goal 61):
/// `folded` get no record of their own; each `roots` entry is a record
/// whose code is the combined tree (member module ids in member order).
#[derive(Default)]
struct HoistPlan {
    folded: HashSet<ModuleId>,
    roots: HashMap<ModuleId, (crate::hoist::Combined, Vec<ModuleId>)>,
}

/// The rendered body of one chunk: lowered JS content, extracted CSS, and
/// `(line, module source map)` section offsets for the merged chunk map.
struct RenderedChunk {
    content: String,
    css: String,
    /// The modules `css` comes from.
    css_modules: Vec<ModuleId>,
    map_sections: Vec<(usize, String)>,
    /// Asset files written next to the chunk (v3 client emit, goal 111).
    assets: Vec<String>,
}

pub struct BuildEngine {
    config: Arc<PledgeConfig>,
    /// Zig-backed dependency graph. Wrapped in `Mutex` because `Graph` is
    /// `Send` but not `Sync` — the mutex makes `BuildEngine` `Sync`.
    graph: Mutex<Graph>,
    /// Map from file path to module ID
    path_to_id: HashMap<PathBuf, ModuleId>,
    /// Cached resolved modules
    modules: HashMap<ModuleId, ResolvedModule>,
    /// Function-level cache (content hash → cached output).
    /// `DashMap` provides interior mutability so readers don't need `&mut self`
    /// and the map is safe to share across threads (`Sync`).
    function_cache: DashMap<u64, CachedOutput>,
    /// Persistent function-level cache (disk-backed)
    persistent_cache: Option<pledgepack_cache::FunctionCache>,
    /// The cache directory holds packs below `cache.minFormatVersion`
    /// (SECURITY-100 #60): every build fails with this until it is cleared.
    cache_refusal: Option<pledgepack_cache::CacheFormatRefused>,
    /// Results of the plugin `transform` chain, keyed by
    /// `blake3(plugin-chain fingerprint, module id, input source)`. `None`
    /// records "no plugin changed this module" so it is not re-run either.
    /// Only populated for chains whose plugins all report a
    /// [`PluginHooks::transform_fingerprint`].
    plugin_transform_cache: HashMap<[u8; 32], Option<crate::plugin_hooks::CodeResult>>,
    /// Function-cache keys whose entry already went through the
    /// `enforce: 'post'` transform chain (ROADMAP goal 68), so a rebuild in
    /// the same process never applies it twice.
    post_transformed: HashSet<u64>,
    /// Module keys whose evaluation is asynchronous (goal 157), computed
    /// once per build on first emit; `None` until then.
    async_keys: Mutex<Option<Arc<HashSet<String>>>>,
    /// Which modules that an `import()` loads are CommonJS.
    common_js: Mutex<HashMap<ModuleId, bool>>,
    /// Directory → is it under a `"type": "module"` package (goal 156).
    esm_dirs: Mutex<HashMap<PathBuf, bool>>,
    /// Goal 127: package-file dedupe — resolved path → the path every
    /// identical copy uses, plus the copies seen per (name, version, file).
    pkg_dedupe: Mutex<PackageDedupe>,
    /// Source map of the plugin transform chain per module
    /// (`post-plugin source -> original`). Composed with the built-in
    /// transform's map at emit time so the final map points at the file on
    /// disk instead of the intermediate plugin output.
    plugin_source_maps: HashMap<ModuleId, String>,
    /// Remote cache for sharing across machines
    remote_cache: Option<pledgepack_cache::remote::RemoteCache>,
    /// Serializable module graph for incremental rebuilds
    module_graph: SerializableModuleGraph,
    /// Previous module graph loaded from disk (for incremental comparison)
    previous_graph: Option<SerializableModuleGraph>,
    /// Git-based cache invalidator
    git_invalidator: Option<pledgepack_cache::git_cache::GitCacheInvalidator>,
    /// Whether this is an incremental rebuild (not first build)
    is_incremental: bool,
    /// Auto-discovered entry points from appDir (populated by build())
    auto_entries: Vec<String>,
    /// Module IDs of the actual entry points (not all modules)
    entry_module_ids: Vec<ModuleId>,
    /// Write `.pledge/gen/__pledge_router.tsx` when the project has an app
    /// dir (off for CONTRACT-V3 builds: pledgejs generates its entries).
    generate_router: bool,
    /// Server builds: packages left in `node_modules` (CONTRACT-V3 §2).
    externals: Option<crate::client_v3::ExternalsSpec>,
    /// CONTRACT-V3 client chunks import each other by stable bare
    /// specifiers resolved through an import map (ROADMAP-2 goal 123).
    bare_chunk_imports: bool,
    /// Packages actually left external by [`Self::externals`].
    externals_used: Mutex<std::collections::BTreeSet<String>>,
    /// Accumulated i18n translation catalog from all modules (#13)
    i18n_catalog: crate::i18n::TranslationCatalog,
    /// Task-graph engine driving the read/parse/transform pipeline.
    /// `None` when `PLEDGE_LEGACY_ENGINE` is set — the legacy
    /// function_cache/persistent/remote path is used instead.
    task_engine: Option<Arc<crate::task_transform::TaskTransformEngine>>,
    /// Fingerprint of the resolved environment variables for this build.
    /// Mixed into every transform-cache key so rotating a secret or editing
    /// `.env` invalidates stale transformed output.
    env_fingerprint: u64,
    /// Modules referenced by `new Worker(new URL("./x"))` /
    /// `new SharedWorker(new URL("./x"))` — emitted as standalone bundles at
    /// their URL path in addition to their normal chunk registration.
    worker_modules: HashSet<ModuleId>,
    /// The single module-resolution implementation (`pledgepack-resolver`):
    /// aliases, `#imports`, relative/absolute paths, node_modules incl. pnpm,
    /// `exports` conditions, and workspace packages.
    resolver: pledgepack_resolver::Resolver,
    /// What [`Self::fetch_ahead`] has done already, by module path.
    fetched: DashMap<PathBuf, Fetched>,
    transformed: DashMap<PathBuf, Transformed>,
    /// Output files the secret scan found nothing in, with their hash: the
    /// second scan of a build reads only what changed since the first.
    clean_output: DashMap<PathBuf, blake3::Hash>,
    /// Content of the files read ahead, for [`crate::unchanged`].
    read_files: DashMap<PathBuf, blake3::Hash>,
}

#[derive(Debug, Clone)]
pub struct CachedOutput {
    pub code: String,
    pub source_map: Option<String>,
    pub deps: Vec<String>,
    pub is_css: bool,
    pub css_modules: Option<Vec<(String, String)>>,
    pub extracted_css: Option<String>,
    pub is_worker: bool,
    pub dynamic_imports: Vec<String>,
}

/// State of [`BuildEngine::dedupe_package_file`].
#[derive(Default)]
struct PackageDedupe {
    memo: HashMap<PathBuf, PathBuf>,
    /// package dir → (name, version) from its package.json.
    packages: HashMap<PathBuf, Option<(String, String)>>,
    /// (name, version, file in package) → (content hash, first path) per
    /// distinct content.
    copies: HashMap<(String, String, String), Vec<(blake3::Hash, PathBuf)>>,
    /// name → version → first package dir.
    versions: std::collections::BTreeMap<String, std::collections::BTreeMap<String, PathBuf>>,
}

/// A module read, scanned and transformed ahead of the walk of the graph
/// (see [`BuildEngine::fetch_ahead`]).
struct Fetched {
    source: Vec<u8>,
    content_hash: u64,
    /// Of the file's own bytes, for [`BuildEngine::dedupe_package_file`].
    file_hash: blake3::Hash,
    deps: Option<ScannedDeps>,
}

/// One finished transform: the output, its translation keys, and whether it
/// came from the task cache.
type Transformed = Result<(CachedOutput, Option<crate::i18n::TranslationCatalog>, bool)>;

#[derive(Debug)]
pub struct BuildResult {
    pub modules_built: usize,
    pub modules_cached: usize,
    pub duration_ms: u128,
}

/// Build the rayon pool used for parallel module transforms, degrading to
/// fewer threads if the requested size can't be created (e.g. under thread
/// limits) and returning an error — rather than panicking — if even a
/// single-threaded pool cannot be built.
/// What the graph walk's scans found in one module (ROADMAP-2 goal 152).
struct ScannedDeps {
    /// Import, template `import()`, `require` and `?worker` specifiers, in
    /// the order the serial walk pushed them.
    specifiers: Vec<String>,
    /// The JSX runtime import the transform will add, which is not in the
    /// source (a failed resolution of it is skipped, not an error).
    jsx_runtime: Option<String>,
}

/// The dependency specifiers of a module no cache knows. Reads only the
/// module and the config, so the graph walk runs it in parallel.
fn scan_module_deps(
    source: &[u8],
    path: &Path,
    kind: ModuleKind,
    config: &PledgeConfig,
    is_production: bool,
) -> ScannedDeps {
    let mut specifiers = Vec::new();
    let source_str = String::from_utf8_lossy(source);
    specifiers.extend(crate::import_scan::dependencies(&source_str, path, kind));
    // Goal 161: files a template `import()` expands to.
    let file_path = path.to_string_lossy();
    specifiers.extend(crate::transform::template_import_specifiers(
        &source_str,
        &file_path,
        config,
    ));
    // The JSX transform will add a runtime import (`react/jsx-runtime`)
    // that is not in the source.
    let jsx_runtime = crate::transform::jsx_runtime_import(
        kind,
        &file_path,
        &source_str,
        None,
        config,
        is_production,
    );
    ScannedDeps {
        specifiers,
        jsx_runtime,
    }
}

/// Transforms one module, or takes the result from the task cache.
fn transform_via_task(
    engine: &crate::task_transform::TaskTransformEngine,
    config: &Arc<PledgeConfig>,
    config_hash: u64,
    is_production: bool,
    source: &[u8],
    path: &Path,
    kind: ModuleKind,
) -> Transformed {
    let source = Arc::new(String::from_utf8_lossy(source).into_owned());
    let file_path = Arc::new(path.to_str().unwrap_or("").to_string());
    let parse_id =
        crate::task_transform::TaskTransformEngine::parse_task_id(&source, kind, &file_path);
    engine.register_parse_task(source.clone(), kind, file_path.clone());
    let task = engine.register_transform_task_keyed(
        source.clone(),
        kind,
        file_path.clone(),
        is_production,
        config.clone(),
        config_hash,
        parse_id,
    );
    // Memory-or-disk check BEFORE the read so build metrics distinguish real
    // computes from task-cache hits.
    let was_cached = engine.engine().is_cached(&task.id());
    let task_output = engine.read_transform_blocking(task)?;
    let task_output = Arc::try_unwrap(task_output).unwrap_or_else(|shared| (*shared).clone());

    // i18n-aware bundling: transform locale imports (#106)
    let code = if config.i18n.enabled {
        crate::i18n::transform_i18n_imports(&task_output.code, &config.i18n)
    } else {
        task_output.code
    };

    // i18n key extraction (#13)
    let mut catalog = None;
    if config.i18n.enabled && config.i18n.extract {
        let extraction = crate::i18n::extract_i18n_keys(&source, &file_path);
        if !extraction.keys.is_empty() {
            let mut found = crate::i18n::TranslationCatalog::default();
            for key in extraction.keys {
                found.keys.entry(key.key.clone()).or_default().push(key);
            }
            catalog = Some(found);
        }
    }

    // Build-time string encryption (#109)
    let code = if config.encrypt.enabled {
        crate::encrypt::encrypt_strings(&code, &config.encrypt)
            .map(|(c, _)| c)
            .unwrap_or(code)
    } else {
        code
    };

    Ok((
        CachedOutput {
            code,
            source_map: task_output.source_map,
            deps: task_output.deps,
            is_css: task_output.is_css,
            css_modules: task_output.css_modules,
            extracted_css: task_output.extracted_css,
            is_worker: task_output.is_worker,
            dynamic_imports: task_output.dynamic_imports,
        },
        catalog,
        was_cached,
    ))
}

/// A module's content hash: its bytes plus, for goals 160/161, the content
/// of files that CSS-type imports and template `import()` read, which must
/// reach the cache key.
fn module_content_hash(source: &[u8], path: &Path, config: &PledgeConfig) -> u64 {
    let mut h = blake3::Hasher::new();
    h.update(source);
    if let Ok(text) = std::str::from_utf8(source) {
        let extra = crate::transform::derived_inputs(text, &path.to_string_lossy(), config);
        if !extra.is_empty() {
            h.update(&[0]);
            h.update(&extra);
        }
    }
    u64::from_be_bytes(h.finalize().as_bytes()[0..8].try_into().unwrap())
}

/// Stack of the threads that parse and print modules.
pub const DEEP_STACK_BYTES: usize = 64 << 20;

///
/// One pool per size for the whole process: a build asks for it in each
/// phase, and starting 16 threads each time took longer than some phases.
fn build_transform_pool(parallelism: usize) -> Result<Arc<rayon::ThreadPool>> {
    static POOLS: Mutex<Vec<(usize, Arc<rayon::ThreadPool>)>> = Mutex::new(Vec::new());
    let mut pools = POOLS.lock().unwrap_or_else(|e| e.into_inner());
    if let Some((_, pool)) = pools.iter().find(|(size, _)| *size == parallelism) {
        return Ok(pool.clone());
    }
    let pool = Arc::new(new_transform_pool(parallelism)?);
    pools.push((parallelism, pool.clone()));
    Ok(pool)
}

/// Runs `work` where its parallel parts get the threads of a build
/// (`parallel` as in the config).
pub(crate) fn on_deep_threads<R: Send>(
    parallel: Option<usize>,
    work: impl FnOnce() -> R + Send,
) -> R {
    match build_transform_pool(crate::advanced::determine_parallelism(parallel)) {
        Ok(pool) => pool.install(work),
        Err(_) => work(),
    }
}

fn new_transform_pool(parallelism: usize) -> Result<rayon::ThreadPool> {
    for threads in [parallelism, 4, 1] {
        // Parsing recurses: a long `a + b + …` needs more than the 2 MB a
        // thread gets by default.
        if let Ok(pool) = rayon::ThreadPoolBuilder::new()
            .num_threads(threads)
            .stack_size(DEEP_STACK_BYTES)
            .build()
        {
            return Ok(pool);
        }
    }
    bail!("failed to create a rayon thread pool for module transforms")
}

/// The folder or file an alias stands for: relative to the project root, with
/// or without a leading `/`, unless it really is an absolute path.
pub(crate) fn alias_target(to: &str, root: &Path) -> PathBuf {
    let to = to.trim_end_matches('*');
    let path = Path::new(to);
    if let Some(rel) = to.strip_prefix('/')
        && !path.starts_with(root)
        && (root.join(rel).exists() || !path.exists())
    {
        return root.join(rel);
    }
    if path.is_relative() {
        return root.join(to.trim_start_matches("./"));
    }
    path.to_path_buf()
}

/// The aliases of a config (`resolveAlias`, `resolve.alias`) as the resolver
/// takes them.
pub fn resolver_aliases(config: &PledgeConfig) -> Vec<pledgepack_resolver::Alias> {
    config
        .alias
        .iter()
        .chain(config.resolve_alias.iter())
        .map(|a| pledgepack_resolver::Alias {
            // `"@/*": "./src/*"` (the tsconfig spelling) means the same.
            from: a.from.trim_end_matches('*').to_string(),
            to: alias_target(&a.to, &config.root)
                .to_string_lossy()
                .to_string(),
        })
        .collect()
}

/// Build the [`pledgepack_resolver::Resolver`] a [`PledgeConfig`] describes:
/// tsconfig-style + `resolve.alias` aliases (relative targets joined onto the
/// project root), export conditions (`config.conditions` plus the
/// bundler-standard `module`), and workspace packages when workspace support
/// is enabled and a workspace is detected above `config.root`.
pub fn module_resolver(config: &PledgeConfig) -> pledgepack_resolver::Resolver {
    let aliases = resolver_aliases(config);

    let mut conditions = config.conditions.clone();
    if !conditions.iter().any(|c| c == "module") {
        conditions.push("module".to_string());
    }

    let mut resolver = pledgepack_resolver::Resolver::with_conditions(
        config.root.clone(),
        config.extensions.clone(),
        aliases,
        conditions,
    );

    resolver.use_tsconfig_paths();

    // Drive export-condition and `browser`-field handling from the build
    // target (primary target when several are configured).
    let primary_target = match &config.target {
        crate::config::TargetConfig::Single(t) => *t,
        crate::config::TargetConfig::Multiple(ts) => ts
            .first()
            .copied()
            .unwrap_or(crate::config::Target::Browser),
    };
    resolver.set_context(pledgepack_resolver::ResolveContext {
        runtime: match primary_target {
            crate::config::Target::Browser => pledgepack_resolver::ResolveRuntime::Browser,
            crate::config::Target::Node => pledgepack_resolver::ResolveRuntime::Node,
            crate::config::Target::Worker | crate::config::Target::Edge => {
                pledgepack_resolver::ResolveRuntime::Worker
            }
        },
        module_type: pledgepack_resolver::ResolveModuleType::default(),
    });

    let workspaces_enabled = config.workspaces.as_ref().is_none_or(|w| w.enabled);
    if workspaces_enabled {
        let ws_root = config
            .workspaces
            .as_ref()
            .and_then(|w| w.root.as_deref())
            .map(|r| {
                if r.is_absolute() {
                    r.to_path_buf()
                } else {
                    config.root.join(r)
                }
            })
            .unwrap_or_else(|| config.root.clone());
        if let Some(ws) = crate::ecosystem::detect_workspace(&ws_root) {
            resolver.set_workspace(crate::ecosystem::resolver_packages(&ws));
        }
    }

    resolver
}

/// What a cached `module_graph.bin` is bound to (SECURITY-100 #57): the
/// pledgepack version, the transform revision and the whole resolved config.
/// A graph saved under a different binding is never loaded.
pub(crate) fn graph_freshness_binding(config: &PledgeConfig) -> String {
    let mut h = blake3::Hasher::new();
    h.update(env!("CARGO_PKG_VERSION").as_bytes());
    h.update(&TRANSFORM_REVISION.to_le_bytes());
    // Through `Value` (sorted maps): HashMap fields serialize in a random
    // order, which would give every run a new binding.
    let canonical = serde_json::to_value(config)
        .map(|v| v.to_string())
        .unwrap_or_default();
    h.update(canonical.as_bytes());
    format!(
        "pledgepack {} r{} config {}",
        env!("CARGO_PKG_VERSION"),
        TRANSFORM_REVISION,
        &h.finalize().to_hex()[..32]
    )
}

impl BuildEngine {
    pub fn new(config: Arc<PledgeConfig>) -> Self {
        let mut cache_refusal = None;
        let persistent_cache = if config.cache.enabled {
            match pledgepack_cache::FunctionCache::open(
                config.cache.dir.clone(),
                true,
                config.cache.min_format_version,
            ) {
                Ok(c) => Some(c),
                Err(refused) => {
                    cache_refusal = Some(refused);
                    None
                }
            }
        } else {
            None
        };

        // Initialize remote cache if configured
        // ROADMAP goal 40: an offline build never contacts the remote cache.
        let remote_cache =
            if config.cache.enabled && config.cache.remote.enabled && !config.build.offline {
                let remote_config = pledgepack_cache::remote::RemoteCacheConfig {
                    backend: config.cache.remote.backend.clone(),
                    endpoint: config.cache.remote.endpoint.clone(),
                    bucket: config.cache.remote.bucket.clone(),
                    region: config.cache.remote.region.clone(),
                    access_key: None,
                    secret_key: None,
                    namespace: config.cache.remote.namespace.clone(),
                    timeout_secs: 30,
                    enabled: true,
                    // Secrets come from the environment (PLEDGE_CACHE_AUTH_TOKEN /
                    // PLEDGE_CACHE_SIGN_KEY) inside RemoteCache::new — keeping them
                    // out of the committed config file.
                    auth_token: None,
                    signing_seed: None,
                    trusted_keys: config.cache.remote.trusted_keys.clone(),
                    allow_insecure_http: config.cache.remote.allow_insecure_http,
                    allow_unsigned: config.cache.remote.allow_unsigned,
                    trusted_certs: config
                        .cache
                        .remote
                        .trusted_certs
                        .iter()
                        .map(|p| {
                            let p = std::path::Path::new(p);
                            if p.is_absolute() {
                                p.to_string_lossy().into_owned()
                            } else {
                                config.root.join(p).to_string_lossy().into_owned()
                            }
                        })
                        .collect(),
                    spki_pins: config.cache.remote.spki_pins.clone(),
                    max_entry_bytes: config
                        .cache
                        .remote
                        .max_entry_bytes
                        .unwrap_or(pledgepack_cache::remote::DEFAULT_MAX_ENTRY_BYTES),
                    entry_ttl_secs: config
                        .cache
                        .remote
                        .entry_ttl_secs
                        .unwrap_or(pledgepack_cache::remote::DEFAULT_ENTRY_TTL_SECS),
                };
                let rc = pledgepack_cache::remote::RemoteCache::new(remote_config);
                if rc.is_enabled() { Some(rc) } else { None }
            } else {
                None
            };

        // Task-graph engine: the default pipeline. `PLEDGE_LEGACY_ENGINE`
        // opts back into the manual function_cache/persistent/remote path.
        let legacy_engine = std::env::var_os("PLEDGE_LEGACY_ENGINE").is_some();

        // Legacy engine only, like the graph below: git looks at the whole
        // repository, which kept `pledge dev` from opening its port for 12 s
        // in a monorepo.
        let git_invalidator = legacy_engine
            .then(|| pledgepack_cache::git_cache::GitCacheInvalidator::new(&config.root));

        // Try to load previous module graph from disk for incremental rebuilds.
        // Legacy engine only: task ids are content-addressed, so the task
        // engine finds unchanged modules without it. (It used to be read and
        // rewritten by every build all the same, and warned whenever a client
        // and a server build took turns with one file.)
        // The graph is bound to this pledgepack and this config (SECURITY-100
        // #57): a graph written by another version or for another config is
        // never loaded.
        let graph_path = config.cache.dir.join("module_graph.bin");
        let graph_binding = graph_freshness_binding(&config);
        let previous_graph = if legacy_engine
            && config.cache.enabled
            && SerializableModuleGraph::exists_on_disk(&graph_path)
        {
            match SerializableModuleGraph::load_from_disk_bound(&graph_path, &graph_binding) {
                Ok(g) => {
                    info!("Loaded previous module graph: {} modules", g.modules.len());
                    Some(g)
                }
                Err(e) => {
                    warn!("Failed to load previous module graph: {}", e);
                    None
                }
            }
        } else {
            None
        };

        let is_incremental = previous_graph.is_some();

        let task_engine = if legacy_engine {
            None
        } else {
            let mut builder = pledgepack_task_system::TaskEngineBuilder::new(
                pledgepack_task_system::TaskRegistry::new(),
            );
            if config.cache.enabled
                && let Ok(cas) = pledgepack_task_system::CasBackend::new(config.cache.dir.clone())
            {
                builder = builder.with_cas(cas);
            }
            if let Some(ref rc) = remote_cache {
                builder = builder.with_remote(rc.clone());
            }
            Some(Arc::new(
                crate::task_transform::TaskTransformEngine::from_engine(builder.build()),
            ))
        };

        // Fingerprint the resolved env values: transformed output embeds
        // them verbatim, so a `.env` edit or secret rotation must invalidate
        // every transform-cache entry (memory, disk and remote).
        let env_fingerprint = transform_env_fingerprint(&config);

        let resolver = module_resolver(&config);

        Self {
            config,
            graph: Mutex::new(Graph::new()),
            path_to_id: HashMap::new(),
            modules: HashMap::new(),
            function_cache: DashMap::new(),
            persistent_cache,
            cache_refusal,
            plugin_transform_cache: HashMap::new(),
            post_transformed: HashSet::new(),
            async_keys: Mutex::new(None),
            common_js: Default::default(),
            esm_dirs: Mutex::new(HashMap::new()),
            pkg_dedupe: Mutex::new(PackageDedupe::default()),
            plugin_source_maps: HashMap::new(),
            remote_cache,
            module_graph: SerializableModuleGraph::new(),
            previous_graph,
            git_invalidator: git_invalidator.filter(|g| g.is_available()),
            is_incremental,
            auto_entries: Vec::new(),
            entry_module_ids: Vec::new(),
            generate_router: true,
            externals: None,
            bare_chunk_imports: false,
            externals_used: Mutex::new(Default::default()),
            worker_modules: HashSet::new(),
            i18n_catalog: crate::i18n::TranslationCatalog::default(),
            env_fingerprint,
            task_engine,
            resolver,
            fetched: DashMap::new(),
            transformed: DashMap::new(),
            clean_output: DashMap::new(),
            read_files: DashMap::new(),
        }
    }

    /// Run a full build (dev or production)
    ///
    /// Supports incremental rebuilds: if a previous module graph was loaded
    /// from disk, only changed modules and their dependents are re-transformed.
    /// Unchanged modules are loaded from cache (memory → disk → remote).
    pub async fn build(&mut self) -> Result<BuildResult> {
        self.build_with_hooks(None)
    }

    /// [`build`](Self::build) with per-module plugin hooks.
    ///
    /// * `resolveId` runs before the built-in resolver for every import and
    ///   entry (first non-null plugin result wins; `external` results are left
    ///   unbundled).
    /// * `load` runs before the file is read (first non-null wins); it is what
    ///   provides the code of virtual modules.
    /// * `transform` hooks are chained in plugin order over the loaded source,
    ///   *before* the built-in TS/JSX/CSS transform — so the module graph, the
    ///   content hash and every cache are keyed on the post-plugin source.
    ///   (`enforce: "post"` placement after the built-in transform is not
    ///   supported by the production pipeline.)
    ///
    /// Hooks are invoked sequentially from the calling thread (plugin
    /// runtimes are not `Send`), never from the rayon transform pool. The
    /// `renderChunk` / `transformIndexHtml` hooks run at emit time — see
    /// [`emit_with_chunks_hooks`](Self::emit_with_chunks_hooks). A plugin
    /// error aborts the build with the plugin name and file in the message.
    ///
    /// This is a synchronous function: the only reason [`build`](Self::build)
    /// is `async` is API compatibility; nothing in the pipeline awaits.
    pub fn build_with_hooks(&mut self, hooks: Option<&dyn PluginHooks>) -> Result<BuildResult> {
        // A plugin may write files while the graph is walked.
        if hooks.is_none() {
            self.resolver.remember_folders();
        }
        let result = self.build_graph(hooks);
        self.resolver.forget_folders();
        self.clean_output.clear();
        self.fetched.clear();
        self.transformed.clear();
        result
    }

    fn build_graph(&mut self, hooks: Option<&dyn PluginHooks>) -> Result<BuildResult> {
        *self.async_keys.lock().unwrap_or_else(|e| e.into_inner()) = None;
        self.common_js
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clear();
        self.esm_dirs
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clear();
        *self.pkg_dedupe.lock().unwrap_or_else(|e| e.into_inner()) = PackageDedupe::default();
        let runner = hooks.map(HookRunner::new);
        let runner = runner.as_ref();
        let start = std::time::Instant::now();

        // SECURITY-100 goal 98: strict preset refuses the remote cache's
        // insecure escape hatches (unsigned entries, http endpoints).
        self.config.validate_strict_remote_policy()?;
        // SECURITY-100 #60: a cache holding packs below the format floor is
        // refused, never silently skipped.
        if let Some(refused) = &self.cache_refusal {
            anyhow::bail!("{refused}");
        }

        // envPrefix floor: `""` and `"*"` match EVERY environment variable —
        // `.env` secrets, CI tokens, OS vars — and `starts_with("")` is always
        // true, so they'd inject the entire environment into the client
        // bundle. Refuse the build; a very short prefix or an empty list is
        // suspicious but not catastrophic, so those warn.
        for p in &self.config.env_prefix {
            if p.is_empty() || p == "*" {
                bail!(
                    "envPrefix contains \"{p}\" — it would expose ALL environment variables \
                     (including secrets) to the client bundle. Use a real prefix like \"PLEDGE_\" \
                     or \"PUBLIC_\"."
                );
            }
            if p.len() < 3 {
                tracing::warn!(
                    "envPrefix \"{p}\" is very short — it may match unintended variables \
                     (e.g. every var starting with '{p}'). Prefer a longer, namespaced prefix."
                );
            }
        }
        if self.config.env_prefix.is_empty() {
            tracing::warn!(
                "envPrefix is empty — no import.meta.env.* variables will be injected. \
                 If that's intentional, ignore this; otherwise set envPrefix e.g. [\"PLEDGE_\"]."
            );
        }

        // Phase 0: Auto-discover entry points from appDir if no explicit entry configured
        let mut auto_entries: Vec<String> = Vec::new();
        if self.config.entry.is_empty() {
            if let Some(app_dir) = self.config.resolve_app_dir() {
                let app_path = self.config.root.join(&app_dir);
                if app_path.is_dir() {
                    // Generate virtual entry + router modules for production build
                    let gen_dir = self.config.root.join(".pledge").join("gen");
                    std::fs::create_dir_all(&gen_dir)?;

                    // Scan app directory for routes
                    let route_table = crate::router::scan_app_dir(&self.config.root, &app_dir)?;

                    if route_table.routes.is_empty() {
                        anyhow::bail!(
                            "No pages found in {}/. Create {} to get started.",
                            app_dir,
                            app_dir.trim_end_matches('/').to_string() + "/page.tsx"
                        );
                    }
                    // Use relative paths for build (gen dir is .pledge/gen/, so ../../ to reach root)
                    let router_code = route_table.generate_router_module_build("../../");
                    let router_path = gen_dir.join("__pledge_router.tsx");
                    std::fs::write(&router_path, &router_code)?;

                    // Generate entry module (same as dev server's generate_entry_module)
                    let entry_code = spa_entry_module(&self.config.base_path());
                    let entry_path = gen_dir.join("__pledge_entry.tsx");
                    std::fs::write(&entry_path, entry_code)?;

                    // Use the virtual entry as the build entry point
                    let entry_str = crate::normalize_path(&entry_path);
                    auto_entries.push(entry_str);

                    tracing::info!(
                        "Auto-discovered entry from app/ directory: {} routes",
                        route_table.routes.len()
                    );
                }
            }
        } else if self.generate_router {
            // Entry points exist (e.g. from HTML), but still generate __pledge_router
            // so that entry.tsx's `import { render } from "/__pledge_router"` can resolve
            if let Some(app_dir) = self.config.resolve_app_dir() {
                let app_path = self.config.root.join(&app_dir);
                if app_path.is_dir() {
                    let gen_dir = self.config.root.join(".pledge").join("gen");
                    std::fs::create_dir_all(&gen_dir)?;

                    let route_table = crate::router::scan_app_dir(&self.config.root, &app_dir)?;
                    if !route_table.routes.is_empty() {
                        let router_code = route_table.generate_router_module_build("../../");
                        let router_path = gen_dir.join("__pledge_router.tsx");
                        std::fs::write(&router_path, &router_code)?;
                        tracing::info!(
                            "Generated __pledge_router for build: {} routes",
                            route_table.routes.len()
                        );
                    }
                }
            }
        }

        // Store auto-discovered entries for emit() to use
        if !auto_entries.is_empty() {
            self.auto_entries = auto_entries.clone();
        }

        let _phase = crate::profile::phase("resolve_entries");
        // Phase 1: Resolve entry points (lazy — only resolve entries first)
        let entries: Vec<String> = if !self.auto_entries.is_empty() {
            self.auto_entries.clone()
        } else {
            self.config.entry.clone()
        };

        if entries.is_empty() {
            anyhow::bail!(
                "No pages found. Create app/page.tsx to get started, \n\
                 or set `entry` in pledge.config.ts if you're using a custom setup."
            );
        }

        for entry in &entries {
            if let Err(e) = self.resolve_and_add(entry, None, runner) {
                let err_str = e.to_string();
                if err_str.contains("Cannot resolve module") {
                    let entry_path = self.config.root.join(entry);
                    if !entry_path.exists() {
                        anyhow::bail!("{}", Self::missing_entry_message(entry, &self.config.root));
                    }
                }
                return Err(e);
            }
        }

        // Record entry module IDs in the serializable graph
        let entry_ids: Vec<ModuleId> = self.path_to_id.values().copied().collect();
        self.module_graph.set_entries(entry_ids.clone());
        // Store actual entry module IDs for optimizer use
        self.entry_module_ids = entry_ids.clone();

        // The task-graph path subsumes the incremental machinery: TaskIds
        // are content-addressed, so unchanged modules hit the task cache
        // (memory → disk → remote) without the previous-graph comparison.
        let task_driven = self.task_engine.is_some();

        // Phase 2: legacy incremental preload (`PLEDGE_LEGACY_ENGINE` only).
        // Previously-built outputs are put back into the function cache under
        // their path-based key, so the normal cache lookup in Phase 3a hits
        // for unchanged modules and misses (→ re-transform) for changed ones.
        // Everything here is keyed by *path*: module ids are assigned in
        // discovery order and shift between builds, so comparing ids across
        // builds mixed up unrelated modules.
        if !task_driven
            && self.is_incremental
            && let Some(prev) = self.previous_graph.take()
        {
            let mut preloaded = 0usize;
            // Use git tree hash for fast repo-level change detection
            if let Some(ref git) = self.git_invalidator
                && !git.has_repo_changed(prev.git_tree_hash.as_deref())
            {
                info!("Git tree hash unchanged — full cache hit");
                for node in prev.modules.values() {
                    if self.preload_cached(node.content_hash, &node.path) {
                        preloaded += 1;
                    }
                }
            }
            // If git invalidation isn't available or tree changed,
            // use content-hash-based incremental detection
            if preloaded == 0 {
                let current: Vec<(PathBuf, u64)> = self
                    .modules
                    .values()
                    .map(|m| (m.path.clone(), m.content_hash))
                    .collect();
                for (path, hash) in unchanged_prev_modules(&prev, &current) {
                    if self.preload_cached(hash, &path) {
                        preloaded += 1;
                    }
                }
                info!("Incremental: {} modules preloaded from cache", preloaded);
            }
            self.previous_graph = Some(prev);
        }

        drop(_phase);
        let _phase = crate::profile::phase("module_graph");
        // Phase 3a: BFS Resolution — discover all modules using fast SIMD scanning.
        // Deps come from find_imports + extract_module_specifier, NOT from Oxc transform.
        // Uncached modules are collected for parallel transformation in Phase 3b.
        let mut modules_built = 0usize;
        let mut modules_cached = 0usize;
        let mut pending_transforms: Vec<(ModuleId, ResolvedModule)> = Vec::new();

        // Frontier-based BFS: each level resolves all outstanding dep
        // specifiers, then batch-reads every newly discovered file in ONE
        // FFI call (IOCP on Windows, io_uring on Linux) instead of a serial
        // read per file. Deterministic ordering is preserved by sorting each
        // level's ids — critical for reproducible output hashes.
        let mut frontier: Vec<ModuleId> = self.path_to_id.values().copied().collect();
        frontier.sort_unstable();
        frontier.dedup();
        let mut processed = HashSet::new();
        // (specifier, importer) → resolution, so plugin `resolveId` hooks
        // run once per distinct import rather than once per pass.
        let mut resolve_memo: HashMap<(String, PathBuf), Resolution> = HashMap::new();
        // Resolved file paths referenced by `new Worker(new URL(...))` —
        // tracked separately so emit can give them standalone bundles.
        let mut worker_paths: HashSet<PathBuf> = HashSet::new();
        // ROADMAP-2 goal 152: the per-module dependency scans, the resolver's
        // filesystem probing and the content hashing of each level run on
        // the `build.parallel` pool. Their results are merged back in the
        // order the serial walk used, so the output is byte-identical.
        let walk_pool = build_transform_pool(crate::advanced::determine_parallelism(
            self.config.build.parallel,
        ))?;
        // Goal 315: on a first build, everything one module needs is done in
        // one go, on every core. The walk below then finds it ready, and
        // still decides alone about order, ids and errors.
        let ahead = runner.is_none()
            && self.function_cache.is_empty()
            && self.modules.len() == frontier.len();
        if ahead && let Some(engine) = self.task_engine.clone() {
            let _p_ahead = crate::profile::phase("graph_ahead");
            self.fetch_ahead(&walk_pool, &engine);
        }

        while !frontier.is_empty() {
            // Phase A: process this level's modules (sources already in
            // memory — no file I/O), collecting dep specifiers.
            let mut dep_specs: Vec<(String, PathBuf)> = Vec::new();
            // Specifiers added for the JSX runtime rather than read from
            // the source: one that doesn't resolve is skipped, not an error.
            let mut implicit_specs: HashSet<(String, PathBuf)> = HashSet::new();
            let is_production = self.config.mode == crate::config::BuildMode::Production;
            // Modules of this level that no cache knows, scanned in parallel
            // after the loop; `scan_at[i]` is where module i's specifiers go
            // in `dep_specs`, so the merged order is the serial one.
            let mut to_scan: Vec<(ModuleId, ResolvedModule)> = Vec::new();
            let mut scan_at: Vec<usize> = Vec::new();
            let _p_a = crate::profile::phase("graph_cache_lookup");
            for module_id in frontier.drain(..) {
                if !processed.insert(module_id) {
                    continue;
                }

                let module = match self.modules.get(&module_id) {
                    Some(m) => m.clone(),
                    None => continue,
                };

                self.module_graph.add_module(
                    module_id,
                    module.path.clone(),
                    module.kind,
                    module.content_hash,
                );

                let cache_key =
                    module_cache_key(module.content_hash, &module.path, self.env_fingerprint);

                // Check function-level cache (memory first, then disk, then remote)
                if let Some(cached) = self
                    .function_cache
                    .get(&cache_key)
                    .map(|r| r.value().clone())
                {
                    modules_cached += 1;
                    for dep_path in &cached.deps {
                        dep_specs.push((dep_path.clone(), module.path.clone()));
                    }
                    continue;
                }

                if !task_driven && let Some(ref pc) = self.persistent_cache {
                    let pkey = pledgepack_cache::make_key(
                        module.content_hash,
                        "transform",
                        &(
                            module.path.to_string_lossy().to_string(),
                            self.env_fingerprint,
                        ),
                    );
                    if let Some(entry) = pc.get(&pkey) {
                        modules_cached += 1;
                        let cached = CachedOutput {
                            code: entry.code,
                            source_map: entry.source_map,
                            deps: entry.deps,
                            is_css: false,
                            css_modules: None,
                            extracted_css: None,
                            is_worker: false,
                            dynamic_imports: Vec::new(),
                        };
                        self.function_cache.insert(cache_key, cached.clone());
                        for dep_path in &cached.deps {
                            dep_specs.push((dep_path.clone(), module.path.clone()));
                        }
                        continue;
                    }

                    if let Some(ref rc) = self.remote_cache {
                        // Try remote cache before transforming
                        let rkey = pledgepack_cache::remote::remote_cache_key(
                            module_cache_key(
                                module.content_hash,
                                &module.path,
                                self.env_fingerprint,
                            ),
                            "transform",
                            module.path.to_string_lossy().as_ref(),
                        );
                        if let Ok(Some(remote_entry)) = rc.get(&rkey) {
                            modules_cached += 1;
                            debug!("Remote cache hit: {:?}", module.path);
                            let cached = CachedOutput {
                                code: remote_entry.code,
                                source_map: remote_entry.source_map,
                                deps: remote_entry.deps,
                                is_css: false,
                                css_modules: None,
                                extracted_css: None,
                                is_worker: false,
                                dynamic_imports: Vec::new(),
                            };
                            // Populate local caches
                            self.function_cache.insert(cache_key, cached.clone());
                            pc.set(
                                pkey,
                                pledgepack_cache::CacheEntry {
                                    code: cached.code.clone(),
                                    source_map: cached.source_map.clone(),
                                    deps: cached.deps.clone(),
                                    created_at: std::time::SystemTime::now()
                                        .duration_since(std::time::UNIX_EPOCH)
                                        .unwrap_or_default()
                                        .as_secs(),
                                    version: pledgepack_cache::CACHE_FORMAT_VERSION,
                                },
                            );
                            for dep_path in &cached.deps {
                                dep_specs.push((dep_path.clone(), module.path.clone()));
                            }
                            continue;
                        }
                    }
                }

                // Not in any cache: its deps come from the scans below
                // (run in parallel after this loop), its transform is deferred.
                scan_at.push(dep_specs.len());
                to_scan.push((module_id, module));
            }
            drop(_p_a);
            let _p_scan = crate::profile::phase("graph_scan");
            let scanned: Vec<ScannedDeps> = walk_pool.install(|| {
                to_scan
                    .par_iter()
                    .map(|(_, m)| {
                        let ready = self
                            .fetched
                            .get_mut(&m.path)
                            .and_then(|mut f| f.deps.take());
                        ready.unwrap_or_else(|| {
                            scan_module_deps(
                                &m.source,
                                &m.path,
                                m.kind,
                                &self.config,
                                is_production,
                            )
                        })
                    })
                    .collect()
            });
            if !to_scan.is_empty() {
                let mut cached_specs = std::mem::take(&mut dep_specs).into_iter();
                let mut taken = 0usize;
                for (((module_id, module), deps), at) in
                    to_scan.into_iter().zip(scanned).zip(scan_at)
                {
                    dep_specs.extend(cached_specs.by_ref().take(at - taken));
                    taken = at;
                    for dep in deps.specifiers {
                        dep_specs.push((dep, module.path.clone()));
                    }
                    if let Some(dep) = deps.jsx_runtime {
                        implicit_specs.insert((dep.clone(), module.path.clone()));
                        dep_specs.push((dep, module.path.clone()));
                    }
                    pending_transforms.push((module_id, module));
                }
                dep_specs.extend(cached_specs);
            }

            drop(_p_scan);
            let _p_res = crate::profile::phase("graph_resolve");
            // Phase B: resolve every collected specifier to a path, dedupe
            // against already-registered modules, then batch-read all new
            // files in one FFI call (IOCP / io_uring / thread pool).
            let mut new_paths: Vec<PathBuf> = Vec::new();
            let mut seen_this_level: HashSet<PathBuf> = HashSet::new();
            let mut next_ids: Vec<ModuleId> = Vec::new();
            // The serial pass below runs plugin `resolveId` hooks and the
            // first-copy-wins package de-duplication, which depend on order.
            // The costly part, the resolver's filesystem probing, does not:
            // its results are cached by (importer, specifier), so probe every
            // distinct new pair in parallel first. Failures are not cached
            // and are reported by the serial pass exactly as before.
            if !ahead {
                let mut seen: HashSet<(&str, &Path)> = HashSet::new();
                let to_warm: Vec<(&str, &Path)> = dep_specs
                    .iter()
                    .filter(|(spec, importer)| {
                        !resolve_memo.contains_key(&(spec.clone(), importer.clone()))
                            && !crate::polyfills::is_node_builtin(spec)
                    })
                    .map(|(spec, importer)| (spec.as_str(), importer.as_path()))
                    .filter(|pair| seen.insert(*pair))
                    .collect();
                if to_warm.len() > 1 {
                    let resolver = &self.resolver;
                    walk_pool.install(|| {
                        to_warm.par_iter().for_each(|(spec, importer)| {
                            let _ = resolver.resolve(spec, importer);
                        });
                    });
                }
            }
            // Every missing import of this level is reported, not the first.
            let mut unresolved: Vec<anyhow::Error> = Vec::new();
            for (spec, importer) in dep_specs {
                let is_worker_spec = spec.ends_with("?worker") || spec.ends_with("?sharedworker");
                let path = match self.resolve_memo(&mut resolve_memo, &spec, &importer, runner) {
                    Ok(Resolution::External) => continue,
                    Ok(Resolution::File(p)) => p,
                    Err(e) => {
                        // An implicit JSX runtime import of a file that
                        // turns out to hold no JSX (e.g. `<T>` generics in a
                        // .tsx file) is not a missing dependency.
                        if implicit_specs.contains(&(spec.clone(), importer.clone())) {
                            continue;
                        }
                        let module = self
                            .path_to_id
                            .get(&importer)
                            .and_then(|id| self.modules.get(id));
                        let Some(module) = module else {
                            return Err(e);
                        };
                        match self.missing_import(module, &spec, e) {
                            Some(d) => unresolved.push(d),
                            None => debug!(
                                "skipping unresolved optional specifier '{}' in {}",
                                spec,
                                crate::display_path(&importer)
                            ),
                        }
                        continue;
                    }
                };
                if is_worker_spec {
                    worker_paths.insert(path.clone());
                }
                if let Some(&id) = self.path_to_id.get(&path) {
                    if !processed.contains(&id) {
                        next_ids.push(id);
                    }
                    continue;
                }
                if seen_this_level.insert(path.clone()) {
                    new_paths.push(path);
                }
            }
            drop(_p_res);
            if let Some(e) = join_import_errors(unresolved) {
                return Err(e);
            }
            if !new_paths.is_empty() {
                // Plugin `load` hook first (first non-null wins); everything
                // it declines is batch-read in one FFI call (IOCP / io_uring
                // / thread pool).
                let mut loaded: HashMap<PathBuf, Vec<u8>> = HashMap::new();
                let mut to_read: Vec<PathBuf> = Vec::new();
                for path in &new_paths {
                    if let Some(f) = &mut self.fetched.get_mut(path) {
                        loaded.insert(path.clone(), std::mem::take(&mut f.source));
                        continue;
                    }
                    match self.plugin_load(path, runner)? {
                        Some(src) => {
                            loaded.insert(path.clone(), src);
                        }
                        None => to_read.push(path.clone()),
                    }
                }
                let files: Vec<_> = to_read.iter().map(|p| crate::module::file_of(p)).collect();
                let path_strs: Vec<&str> = files.iter().map(|p| p.to_str().unwrap_or("")).collect();
                let _p_read = crate::profile::phase("graph_read");
                // Not `read_files_batch`: on Windows that opens the files one
                // after another, and opening is what takes the time there.
                let read: Vec<Result<Vec<u8>>> = walk_pool.install(|| {
                    path_strs
                        .par_iter()
                        .map(|p| pledgepack_native_sys::read_file(p))
                        .collect()
                });
                drop(_p_read);
                for (path, src) in to_read.iter().zip(read) {
                    let source =
                        src.map_err(|e| anyhow::anyhow!("{}: {}", crate::display_path(path), e))?;
                    let source = self.precompiled_css(path).unwrap_or(source);
                    loaded.insert(path.clone(), source);
                }
                let batch: Vec<(PathBuf, Vec<u8>)> = new_paths
                    .into_iter()
                    .map(|path| {
                        let source = loaded.remove(&path).unwrap_or_default();
                        (path, source)
                    })
                    .collect();
                // With plugins loaded, `transform` hooks may rewrite the
                // source before it is hashed, so the hash is taken there.
                let _p_hash = crate::profile::phase("graph_hash");
                let hashes: Vec<Option<u64>> =
                    if runner.is_none() {
                        let config = &self.config;
                        walk_pool.install(|| {
                            batch
                                .par_iter()
                                .map(|(path, source)| {
                                    let ready = self.fetched.get(path).map(|f| f.content_hash);
                                    Some(ready.unwrap_or_else(|| {
                                        module_content_hash(source, path, config)
                                    }))
                                })
                                .collect()
                        })
                    } else {
                        vec![None; batch.len()]
                    };
                drop(_p_hash);
                let _p_add = crate::profile::phase("graph_add");
                for ((path, source), hash) in batch.into_iter().zip(hashes) {
                    let id = self.add_module_hashed(path, source, runner, hash)?;
                    next_ids.push(id);
                }
            }
            next_ids.sort_unstable();
            next_ids.dedup();
            frontier = next_ids;
        }

        // Worker files discovered via `new Worker(new URL(...))` — remember
        // their module ids so emit can write standalone worker bundles.
        for path in &worker_paths {
            if let Some(&id) = self.path_to_id.get(path) {
                self.worker_modules.insert(id);
            }
        }

        drop(_phase);
        let _phase = crate::profile::phase("transform");
        // Phase 3b: Transform all uncached modules in parallel
        if !pending_transforms.is_empty() {
            modules_built += pending_transforms.len();
            let parallel_results = if task_driven {
                let (results, hits) = self.transform_modules_via_tasks(pending_transforms)?;
                // Task-cache hits were counted as "built" above — correct
                // the metrics so cached vs computed is reported honestly.
                modules_built -= hits;
                modules_cached += hits;
                results
            } else {
                self.transform_modules_parallel(pending_transforms)?
            };

            // Phase 3c: Populate caches from parallel results
            for (module_id, output) in parallel_results {
                let Some(module) = self.modules.get(&module_id) else {
                    warn!(
                        "Module {:?} vanished between transform and cache write",
                        module_id
                    );
                    continue;
                };
                let cache_key =
                    module_cache_key(module.content_hash, &module.path, self.env_fingerprint);

                if !task_driven && let Some(ref pc) = self.persistent_cache {
                    let pkey = pledgepack_cache::make_key(
                        module.content_hash,
                        "transform",
                        &(
                            module.path.to_string_lossy().to_string(),
                            self.env_fingerprint,
                        ),
                    );
                    pc.set(
                        pkey,
                        pledgepack_cache::CacheEntry {
                            code: output.code.clone(),
                            source_map: output.source_map.clone(),
                            deps: output.deps.clone(),
                            created_at: std::time::SystemTime::now()
                                .duration_since(std::time::UNIX_EPOCH)
                                .unwrap_or_default()
                                .as_secs(),
                            version: pledgepack_cache::CACHE_FORMAT_VERSION,
                        },
                    );
                }

                if !task_driven && let Some(ref rc) = self.remote_cache {
                    let rkey = pledgepack_cache::remote::remote_cache_key(
                        module_cache_key(module.content_hash, &module.path, self.env_fingerprint),
                        "transform",
                        module.path.to_string_lossy().as_ref(),
                    );
                    if let Err(e) = rc.set(
                        &rkey,
                        &pledgepack_cache::remote::RemoteCacheEntry {
                            code: output.code.clone(),
                            source_map: output.source_map.clone(),
                            deps: output.deps.clone(),
                            created_at: std::time::SystemTime::now()
                                .duration_since(std::time::UNIX_EPOCH)
                                .unwrap_or_default()
                                .as_secs(),
                        },
                    ) {
                        tracing::debug!("Remote cache store failed: {}", e);
                    }
                }

                self.function_cache.insert(cache_key, output);
            }
        }

        // Phase 3c': `enforce: 'post'` plugin transforms run on the compiled
        // JavaScript of every JS module (ROADMAP goal 68). They run on this
        // thread (plugin runtimes are single-threaded) and are not cached:
        // the cached entry is always the built-in transform's output.
        if let Some(h) = runner
            && h.has_post_transform()
        {
            let ids: Vec<ModuleId> = self.modules.keys().copied().collect();
            for id in ids {
                let module = &self.modules[&id];
                if !matches!(
                    module.kind,
                    ModuleKind::JavaScript
                        | ModuleKind::TypeScript
                        | ModuleKind::Tsx
                        | ModuleKind::Jsx
                        | ModuleKind::Worker
                ) {
                    continue;
                }
                let key = module_cache_key(module.content_hash, &module.path, self.env_fingerprint);
                if self.post_transformed.contains(&key) {
                    continue;
                }
                let path = crate::normalize_path(&module.path);
                let Some(mut entry) = self.function_cache.get(&key).map(|e| e.clone()) else {
                    continue;
                };
                if entry.is_css {
                    continue;
                }
                if let Some(r) = h.transform_post(&entry.code, &path)? {
                    entry.source_map = match (entry.source_map.take(), r.map) {
                        (Some(prev), Some(map)) => {
                            crate::sourcemap_compose::compose_source_maps(&map, &prev)
                        }
                        _ => None,
                    };
                    entry.code = r.code;
                    self.function_cache.insert(key, entry);
                }
                self.post_transformed.insert(key);
            }
        }

        drop(_phase);
        let _phase = crate::profile::phase("link");
        // Phase 3d: Wire up dependency graph for all modules (cached + transformed)
        let is_production = self.config.mode == crate::config::BuildMode::Production;
        for (&module_id, module) in &self.modules {
            if let Some(cached) = self.function_cache.get(&module_cache_key(
                module.content_hash,
                &module.path,
                self.env_fingerprint,
            )) {
                // Dynamic-import specifiers resolve to ids first so the graph
                // can record them as dynamic edges instead of static ones.
                let mut dynamic_dep_ids = HashSet::new();
                // Specifiers the module also imports statically: those need
                // the target loaded with it, `import()` or not.
                // `import.meta.glob` writes imports the source does not show.
                let expands = std::str::from_utf8(&module.source)
                    .is_ok_and(|s| s.contains("import.meta.glob") || s.contains("import.meta.url"));
                let also_static: Vec<String> = if cached.dynamic_imports.is_empty() && !expands {
                    Vec::new()
                } else {
                    crate::import_scan::scan(
                        &cached.code,
                        Path::new("m.js"),
                        ModuleKind::JavaScript,
                    )
                    .unwrap_or_default()
                    .into_iter()
                    .filter(|i| i.kind != crate::import_scan::ImportKind::Dynamic)
                    .map(|i| i.specifier)
                    .collect()
                };
                for spec in &cached.dynamic_imports {
                    // `if (__DEV__) import('./debug')`: gone with its branch,
                    // like the dead `require`s below.
                    if is_production && !spec.contains('?') && !cached.code.contains(spec.as_str())
                    {
                        continue;
                    }
                    if let Ok(Resolution::File(dep_path_resolved)) =
                        self.resolve_memo(&mut resolve_memo, spec, &module.path, runner)
                        && let Some(&dep_id) = self.path_to_id.get(&dep_path_resolved)
                    {
                        dynamic_dep_ids.insert(dep_id);
                        self.module_graph.add_dynamic_dependency(module_id, dep_id);
                        // A dynamic import the source scan did not see (a
                        // template `import()` expanded by the transform, goal
                        // 161) still needs its edge for chunking and export
                        // demand, like the ones listed in `deps`.
                        if !cached.deps.contains(spec) {
                            self.graph
                                .lock()
                                .unwrap_or_else(|e| e.into_inner())
                                .add_dependency(module_id, dep_id);
                        }
                    }
                }
                let written = also_static.iter().filter(|s| !cached.deps.contains(*s));
                for dep_path in cached.deps.iter().chain(written) {
                    // Deps are scanned from the *source*. In production the
                    // minifier folds `process.env.NODE_ENV` and drops dead
                    // branches, e.g. React's
                    // `if (NODE_ENV === "production") require("./x.production.js")
                    //  else require("./x.development.js")`. A require whose
                    // specifier no longer appears in the output is dead: no
                    // edge, so the module never reaches a chunk.
                    if is_production
                        && !cached.is_css
                        && !dep_path.contains('?')
                        && !cached.code.contains(dep_path.as_str())
                    {
                        continue;
                    }
                    if let Ok(Resolution::File(dep_path_resolved)) =
                        self.resolve_memo(&mut resolve_memo, dep_path, &module.path, runner)
                        && let Some(&dep_id) = self.path_to_id.get(&dep_path_resolved)
                    {
                        self.graph
                            .lock()
                            .unwrap_or_else(|e| e.into_inner())
                            .add_dependency(module_id, dep_id);
                        if !dynamic_dep_ids.contains(&dep_id) || also_static.contains(dep_path) {
                            self.module_graph.add_dependency(module_id, dep_id);
                        }
                    }
                }
            }
        }

        // Circular imports work, except when a module uses at load time what
        // the other has not set yet: worth a line, by name.
        let cycles = self.module_graph.static_cycles();
        for cycle in cycles.iter().take(5) {
            let names: Vec<String> = cycle
                .iter()
                .map(|p| crate::diagnostics::display_file(&p.to_string_lossy(), &self.config.root))
                .collect();
            tracing::warn!("Circular import: {} → {}", names.join(" → "), names[0]);
        }
        if cycles.len() > 5 {
            tracing::warn!("{} more circular imports", cycles.len() - 5);
        }

        // Phase 3e: statically verify named / default imports against the
        // exports of the project modules they resolve to (error in production,
        // warning in dev).
        self.validate_imports(&mut resolve_memo, runner)?;

        drop(_phase);
        let _phase = crate::profile::phase("cache_save");
        // Task outputs are buffered while the graph builds: one pack file
        // here instead of one file per module.
        if let Some(ref task_engine) = self.task_engine {
            task_engine.flush_cache();
        }
        // Phase 4: Save module graph to disk for the legacy engine's next build
        if self.config.cache.enabled && self.task_engine.is_none() {
            let graph_path = self.config.cache.dir.join("module_graph.bin");
            self.module_graph.built_at = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap_or_default()
                .as_secs();
            // Store git tree hash for fast invalidation on next build
            if let Some(ref git) = self.git_invalidator {
                self.module_graph.git_tree_hash = git.root_tree_hash().map(|s| s.to_string());
            }
            if let Err(e) = self
                .module_graph
                .save_to_disk_bound(&graph_path, &graph_freshness_binding(&self.config))
            {
                warn!("Failed to save module graph: {}", e);
            }
        }

        let duration = start.elapsed();

        info!(
            "Build complete: {} built, {} cached, {}ms{}",
            modules_built,
            modules_cached,
            duration.as_millis(),
            if self.is_incremental {
                " (incremental)"
            } else {
                ""
            }
        );

        Ok(BuildResult {
            modules_built,
            modules_cached,
            duration_ms: duration.as_millis(),
        })
    }

    /// The error for a specifier of `module` that did not resolve, with the
    /// line that names it; `None` when the build can go on without it: a
    /// `require` in a `try` block (the program handles the failure), or a
    /// match in a string of a file only the text search could read.
    fn missing_import(
        &self,
        module: &ResolvedModule,
        spec: &str,
        error: anyhow::Error,
    ) -> Option<anyhow::Error> {
        let text = String::from_utf8_lossy(&module.source);
        let plain = spec
            .trim_end_matches("?worker")
            .trim_end_matches("?sharedworker");
        let Some(found) = crate::import_scan::scan(&text, &module.path, module.kind) else {
            return (!crate::bundle::specifier_only_in_strings(&text, spec)).then_some(error);
        };
        let named: Vec<_> = found
            .iter()
            .filter(|i| i.specifier == spec || i.specifier == plain)
            .collect();
        if !named.is_empty() && named.iter().all(|i| i.optional) {
            return None;
        }
        // Only the resolver's "not found" is rephrased; a plugin's own error
        // or a refused path keeps its message.
        let Some(first) = named.iter().find(|i| !i.optional) else {
            return Some(error);
        };
        if error
            .downcast_ref::<pledgepack_resolver::NotFound>()
            .is_none()
        {
            return Some(error);
        }
        let file =
            crate::diagnostics::display_file(&module.path.to_string_lossy(), &self.config.root);
        Some(
            crate::diagnostics::diagnostic_at(
                &file,
                &text,
                first.start,
                first.end - first.start,
                format!("Cannot resolve module: {plain}"),
                crate::import_scan::missing_help(plain, &module.path, &self.config.root),
            )
            .into(),
        )
    }

    /// `import { x } from './m'` where `./m` has no export `x` (or no default
    /// export for `import x from`). Rollup fails the build on this; here it is
    /// an error for production builds and a warning in development.
    fn validate_imports(
        &self,
        memo: &mut HashMap<(String, PathBuf), Resolution>,
        hooks: Option<&HookRunner<'_>>,
    ) -> Result<()> {
        let modules: Vec<(PathBuf, String)> = self
            .modules
            .values()
            .filter(|m| crate::export_check::is_checkable(&m.path))
            .map(|m| {
                (
                    m.path.clone(),
                    String::from_utf8_lossy(&m.source).into_owned(),
                )
            })
            .collect();
        let mut resolve = |spec: &str, importer: &Path| -> Option<PathBuf> {
            match self.resolve_memo(memo, spec, &importer.to_path_buf(), hooks) {
                Ok(Resolution::File(p)) => Some(p),
                _ => None,
            }
        };
        let diags = crate::export_check::check_imports(
            &modules,
            &self.config.root,
            self.config.build.parallel,
            &mut resolve,
        );
        if diags.is_empty() {
            return Ok(());
        }
        if self.config.mode == crate::config::BuildMode::Production {
            return Err(crate::diagnostics::SourceDiagnostics(diags).into());
        }
        for d in diags {
            warn!("{}", d);
        }
        Ok(())
    }

    /// Try to load a cached module output (memory, then persistent cache).
    fn load_cached_module(&self, content_hash: u64, path: &Path) -> Option<CachedOutput> {
        if let Some(cached) =
            self.function_cache
                .get(&module_cache_key(content_hash, path, self.env_fingerprint))
        {
            return Some(cached.clone());
        }
        if let Some(ref pc) = self.persistent_cache {
            let pkey = pledgepack_cache::make_key(
                content_hash,
                "transform",
                &(path.to_string_lossy().to_string(), self.env_fingerprint),
            );
            if let Some(entry) = pc.get(&pkey) {
                return Some(CachedOutput {
                    code: entry.code,
                    source_map: entry.source_map,
                    deps: entry.deps,
                    is_css: false,
                    css_modules: None,
                    extracted_css: None,
                    is_worker: false,
                    dynamic_imports: Vec::new(),
                });
            }
        }
        None
    }

    /// Put a previously built module output into the function cache under
    /// its path-based key. Returns whether anything was found.
    fn preload_cached(&self, content_hash: u64, path: &Path) -> bool {
        match self.load_cached_module(content_hash, path) {
            Some(cached) => {
                self.function_cache.insert(
                    module_cache_key(content_hash, path, self.env_fingerprint),
                    cached,
                );
                true
            }
            None => false,
        }
    }

    /// Run the plugin `transform` chain over `text`, through the plugin
    /// transform cache when the whole chain is fingerprintable.
    ///
    /// The key covers the chain fingerprint (plugin identity, version, source
    /// and configuration - so upgrading or reconfiguring a plugin can never
    /// serve a stale result), the module id and the exact input source. Both
    /// hits and "nothing changed" results are cached, in memory and - when a
    /// persistent cache is configured - on disk.
    fn cached_plugin_transform(
        &mut self,
        hooks: &HookRunner<'_>,
        text: &str,
        id: &str,
    ) -> Result<Option<crate::plugin_hooks::CodeResult>> {
        /// Marker stored in `CacheEntry::deps` for "the chain left the code unchanged".
        const UNCHANGED: &str = "\u{0}plugin-transform-unchanged";

        let Some(fingerprint) = hooks.transform_fingerprint() else {
            return hooks.transform(text, id);
        };
        let mut hasher = blake3::Hasher::new();
        hasher.update(fingerprint.as_bytes());
        hasher.update(&[0]);
        hasher.update(id.as_bytes());
        hasher.update(&[0]);
        hasher.update(text.as_bytes());
        let key: [u8; 32] = *hasher.finalize().as_bytes();

        if let Some(hit) = self.plugin_transform_cache.get(&key) {
            return Ok(hit.clone());
        }
        let pkey = self.persistent_cache.as_ref().map(|_| {
            pledgepack_cache::make_key(
                u64::from_be_bytes(key[0..8].try_into().unwrap()),
                "plugin-transform",
                &blake3::Hash::from_bytes(key).to_hex().to_string(),
            )
        });
        if let (Some(pc), Some(pkey)) = (self.persistent_cache.as_ref(), pkey.as_ref())
            && let Some(entry) = pc.get(pkey)
        {
            let out = if entry.deps.iter().any(|d| d == UNCHANGED) {
                None
            } else {
                Some(crate::plugin_hooks::CodeResult {
                    code: entry.code,
                    map: entry.source_map,
                })
            };
            self.plugin_transform_cache.insert(key, out.clone());
            return Ok(out);
        }

        let out = hooks.transform(text, id)?;
        if let (Some(pc), Some(pkey)) = (self.persistent_cache.as_ref(), pkey) {
            let (code, source_map, deps) = match &out {
                Some(r) => (r.code.clone(), r.map.clone(), Vec::new()),
                None => (String::new(), None, vec![UNCHANGED.to_string()]),
            };
            pc.set(
                pkey,
                pledgepack_cache::CacheEntry {
                    code,
                    source_map,
                    deps,
                    created_at: std::time::SystemTime::now()
                        .duration_since(std::time::UNIX_EPOCH)
                        .unwrap_or_default()
                        .as_secs(),
                    version: pledgepack_cache::CACHE_FORMAT_VERSION,
                },
            );
        }
        self.plugin_transform_cache.insert(key, out.clone());
        Ok(out)
    }

    /// The source map to emit for `module`: the built-in transform's map,
    /// composed with the plugin transform chain's map when plugins rewrote
    /// the source (so it points at the file on disk, not the plugin output).
    /// Falls back to the built-in map when composition is impossible.
    fn effective_source_map(
        &self,
        module: &ResolvedModule,
        cached: &CachedOutput,
    ) -> Option<String> {
        let outer = cached.source_map.as_ref()?;
        match self.plugin_source_maps.get(&module.id) {
            Some(inner) => Some(
                crate::sourcemap_compose::compose_source_maps(outer, inner)
                    .unwrap_or_else(|| outer.clone()),
            ),
            None => Some(outer.clone()),
        }
    }

    /// The cached, transformed output of `module`.
    fn cached_for(
        &self,
        module: &ResolvedModule,
    ) -> Option<dashmap::mapref::one::Ref<'_, u64, CachedOutput>> {
        self.function_cache.get(&module_cache_key(
            module.content_hash,
            &module.path,
            self.env_fingerprint,
        ))
    }

    /// Reads, scans and transforms every module the entries reach, each as
    /// soon as an import of it is seen. Reports nothing: a file it could not
    /// read or resolve is simply not there for the walk, which then tries
    /// itself and has the error message.
    fn fetch_ahead(
        &self,
        pool: &rayon::ThreadPool,
        engine: &crate::task_transform::TaskTransformEngine,
    ) {
        let config_hash = crate::task_transform::config_hash(&self.config);
        let seen: DashMap<PathBuf, ()> = DashMap::new();
        for module in self.modules.values() {
            seen.insert(module.path.clone(), ());
        }
        let seen = &seen;
        pool.scope(|scope| {
            for module in self.modules.values() {
                scope.spawn(move |scope| {
                    let (path, source) = (&module.path, module.source.as_slice());
                    let deps = self.look_ahead(scope, seen, engine, config_hash, path, source);
                    self.fetched.insert(
                        path.clone(),
                        Fetched {
                            source: Vec::new(),
                            content_hash: module.content_hash,
                            file_hash: blake3::hash(source),
                            deps: Some(deps),
                        },
                    );
                });
            }
        });
    }

    fn fetch<'s>(
        &'s self,
        scope: &rayon::Scope<'s>,
        seen: &'s DashMap<PathBuf, ()>,
        engine: &'s crate::task_transform::TaskTransformEngine,
        config_hash: u64,
        path: PathBuf,
    ) {
        let file = crate::module::file_of(&path);
        let Some(Ok(source)) = file.to_str().map(pledgepack_native_sys::read_file) else {
            return;
        };
        let file_hash = blake3::hash(&source);
        self.read_files.insert(file.to_path_buf(), file_hash);
        let source = self.precompiled_css(&path).unwrap_or(source);
        let content_hash = module_content_hash(&source, &path, &self.config);
        let deps = self.look_ahead(scope, seen, engine, config_hash, &path, &source);
        self.fetched.insert(
            path,
            Fetched {
                source,
                content_hash,
                file_hash,
                deps: Some(deps),
            },
        );
    }

    /// Runs `work` where its parallel parts get the build's threads, whose
    /// stacks are deep enough to parse anything.
    fn on_every_core<R: Send>(&self, work: impl FnOnce() -> R + Send) -> R {
        on_deep_threads(self.config.build.parallel, work)
    }

    /// Files this build read, with a hash of what was in them. Not all of
    /// them: what is missing has to be read again.
    pub fn read_files(&self) -> crate::unchanged::ReadFiles {
        let files = self.read_files.iter();
        files
            .map(|f| {
                (
                    crate::normalize_path(f.key()),
                    f.value().to_hex().to_string(),
                )
            })
            .collect()
    }

    /// Starts on the modules `source` imports, then transforms it.
    fn look_ahead<'s>(
        &'s self,
        scope: &rayon::Scope<'s>,
        seen: &'s DashMap<PathBuf, ()>,
        engine: &'s crate::task_transform::TaskTransformEngine,
        config_hash: u64,
        path: &PathBuf,
        source: &[u8],
    ) -> ScannedDeps {
        let is_production = self.config.mode == crate::config::BuildMode::Production;
        let kind = ModuleKind::from_path(path);
        let deps = scan_module_deps(source, path, kind, &self.config, is_production);
        for spec in deps.specifiers.iter().chain(&deps.jsx_runtime) {
            let Some(target) = self.import_ahead(spec, path) else {
                continue;
            };
            if seen.len() <= MAX_MODULES && seen.insert(target.clone(), ()).is_none() {
                scope.spawn(move |scope| self.fetch(scope, seen, engine, config_hash, target));
            }
        }
        let done = transform_via_task(
            engine,
            &self.config,
            config_hash,
            is_production,
            source,
            path,
            kind,
        );
        self.transformed.insert(path.clone(), done);
        deps
    }

    /// The file an import most likely ends at: as
    /// [`resolve_hooked`](Self::resolve_hooked), without what depends on the
    /// order of the modules.
    fn import_ahead(&self, specifier: &str, importer: &PathBuf) -> Option<PathBuf> {
        if crate::polyfills::is_node_builtin(specifier) {
            return self
                .resolver
                .resolve_browser_builtin(specifier, importer)
                .ok()?;
        }
        let file = self.resolve_file(specifier, Some(importer), false).ok()?;
        if let Some(spec) = &self.externals
            && let Some(name) = crate::client_v3::bare_package_name(specifier)
        {
            let dir = crate::client_v3::package_dir_of(&file);
            if spec.is_external(&name, dir.as_deref()) {
                return None;
            }
        }
        Some(file)
    }

    /// Resolve a module path and add it to the graph.
    /// `importer` is the path of the importing module (for relative resolution).
    fn resolve_and_add(
        &mut self,
        specifier: &str,
        importer: Option<&PathBuf>,
        hooks: Option<&HookRunner<'_>>,
    ) -> Result<ModuleId> {
        let path = match self.resolve_hooked(specifier, importer, hooks)? {
            Resolution::File(p) => p,
            Resolution::External => {
                bail!("entry '{specifier}' was marked external by a plugin `resolveId` hook")
            }
        };

        if self.path_to_id.contains_key(&path) {
            return Ok(self.path_to_id[&path]);
        }

        let source = match self.plugin_load(&path, hooks)? {
            Some(src) => src,
            // Read source via Zig I/O layer
            None => match self.precompiled_css(&path) {
                Some(css) => css,
                None => pledgepack_native_sys::read_file(
                    crate::module::file_of(&path).to_str().unwrap_or(""),
                )?,
            },
        };
        self.add_module_with_source(path, source, hooks)
    }

    /// Plugin `resolveId` first, then the built-in resolver.
    fn resolve_hooked(
        &self,
        specifier: &str,
        importer: Option<&PathBuf>,
        hooks: Option<&HookRunner<'_>>,
    ) -> Result<Resolution> {
        if let Some(h) = hooks {
            let imp = importer.map(|p| crate::normalize_path(p));
            if let Some(r) = h.resolve_id(specifier, imp.as_deref())? {
                if r.external {
                    return Ok(Resolution::External);
                }
                return Ok(Resolution::File(self.plugin_id_to_path(&r.id)?));
            }
        }
        // Node builtins (`node:path`, `fs`, …) can't be bundled — keep the
        // specifier external so server-side output (SSR/API routes) keeps
        // the `import "node:…"` statement instead of failing resolution.
        // In a browser build (esbuild semantics) a builtin name is first
        // looked up in the importer's package.json `browser` map (`"path":
        // false` → empty module) and as an installed npm package of that
        // name (`events`, `util/`); only when neither applies is it external.
        if crate::polyfills::is_node_builtin(specifier) {
            let importer_path = importer
                .map(|p| p.as_path())
                .unwrap_or(self.config.root.as_path());
            if let Some(p) = self
                .resolver
                .resolve_browser_builtin(specifier, importer_path)?
            {
                return Ok(Resolution::File(self.dedupe_package_file(p)));
            }
            return Ok(Resolution::External);
        }
        if let Some(spec) = &self.externals
            && let Some(name) = crate::client_v3::bare_package_name(specifier)
        {
            let resolved = self.resolve(specifier, importer).ok();
            let dir = resolved
                .as_deref()
                .and_then(crate::client_v3::package_dir_of);
            if spec.is_external(&name, dir.as_deref()) {
                if let Ok(mut used) = self.externals_used.lock() {
                    used.insert(name);
                }
                return Ok(Resolution::External);
            }
            if let Some(p) = resolved {
                return Ok(Resolution::File(p));
            }
        }
        self.resolve(specifier, importer).map(Resolution::File)
    }

    /// [`resolve_hooked`](Self::resolve_hooked) memoised per (specifier, importer).
    fn resolve_memo(
        &self,
        memo: &mut HashMap<(String, PathBuf), Resolution>,
        specifier: &str,
        importer: &PathBuf,
        hooks: Option<&HookRunner<'_>>,
    ) -> Result<Resolution> {
        let key = (specifier.to_string(), importer.clone());
        if let Some(r) = memo.get(&key) {
            return Ok(r.clone());
        }
        let r = self.resolve_hooked(specifier, Some(importer), hooks)?;
        memo.insert(key, r.clone());
        Ok(r)
    }

    /// Map an id returned by a plugin to a module path: an absolute path is
    /// accepted only when it canonicalizes inside the project root, a
    /// project-relative path is joined onto the root when the file exists,
    /// anything else is a virtual id kept verbatim.
    ///
    /// A plugin-returned id is plugin-controlled input — without the root
    /// check, `resolveId` is a file-read primitive that could smuggle
    /// `~/.aws/credentials` or `../secret.txt` into the bundle.
    fn plugin_id_to_path(&self, id: &str) -> Result<PathBuf> {
        let p = PathBuf::from(id);
        let candidate = if p.is_absolute() {
            p.clone()
        } else {
            let joined = self.config.root.join(id);
            if joined.is_file() {
                joined
            } else {
                // Virtual id (e.g. `\0plugin:x`) — never a filesystem read.
                return Ok(p);
            }
        };
        let Ok(root) = std::fs::canonicalize(&self.config.root) else {
            return Ok(candidate);
        };
        if let Ok(c) = std::fs::canonicalize(&candidate) {
            if c.starts_with(&root) {
                return Ok(c);
            }
            bail!(
                "plugin resolveId returned '{}' which resolves outside the project root — \
                 refusing to read it",
                id
            );
        }
        Ok(candidate)
    }

    /// The finished stylesheet that replaces `path` (`css.precompiledDir`).
    fn precompiled_css(&self, path: &Path) -> Option<Vec<u8>> {
        self.config.css.precompiled(&self.config.root, path)
    }

    /// Run the plugin `load` hook for `path`. `Ok(None)` means "read the
    /// file". A path that is not a file and that no plugin loads is an error
    /// with a clear message rather than a bare "No such file".
    fn plugin_load(&self, path: &Path, hooks: Option<&HookRunner<'_>>) -> Result<Option<Vec<u8>>> {
        // A package.json `browser` map entry set to `false` resolves to this
        // virtual empty module (esbuild semantics); it is never on disk.
        if pledgepack_resolver::is_browser_disabled_module(path) {
            return Ok(Some(Vec::new()));
        }
        let Some(h) = hooks else {
            return Ok(None);
        };
        let id = crate::normalize_path(path);
        if let Some(r) = h.load(&id)? {
            return Ok(Some(r.code.into_bytes()));
        }
        if !crate::module::file_of(path).is_file() {
            bail!(
                "module '{id}' was resolved by a plugin but is not a file, and no plugin `load` hook returned code for it"
            );
        }
        Ok(None)
    }

    /// Register a module whose source is already in memory (e.g. batch-read
    /// by the frontier loader). Runs the plugin `transform` chain over the
    /// source, assigns a graph id, records the resolved module, and enforces
    /// module-count limits.
    fn add_module_with_source(
        &mut self,
        path: PathBuf,
        source: Vec<u8>,
        hooks: Option<&HookRunner<'_>>,
    ) -> Result<ModuleId> {
        self.add_module_hashed(path, source, hooks, None)
    }

    /// [`add_module_with_source`](Self::add_module_with_source) with the
    /// content hash already taken (goal 152: hashed in parallel by the graph
    /// walk). `hash` must be [`module_content_hash`] of `source`, and is only
    /// passed when no plugin `transform` hook can rewrite the source.
    fn add_module_hashed(
        &mut self,
        path: PathBuf,
        source: Vec<u8>,
        hooks: Option<&HookRunner<'_>>,
        hash: Option<u64>,
    ) -> Result<ModuleId> {
        if let Some(&id) = self.path_to_id.get(&path) {
            return Ok(id);
        }

        let mut kind = ModuleKind::from_path(&path);
        // A virtual module (no file behind it) without a recognisable
        // extension is JavaScript.
        if kind == ModuleKind::Unknown && hooks.is_some() && !path.is_file() {
            kind = ModuleKind::JavaScript;
        }

        // Plugin `transform` chain — text modules only (binary assets are not
        // valid UTF-8 and must not be round-tripped through a JS string).
        let mut source = source;
        let mut plugin_map: Option<String> = None;
        if let Some(h) = hooks
            && !matches!(kind, ModuleKind::Asset | ModuleKind::Wasm)
            && let Ok(text) = std::str::from_utf8(&source)
            && let Some(r) = self.cached_plugin_transform(h, text, &crate::normalize_path(&path))?
        {
            plugin_map = r.map;
            source = r.code.into_bytes();
        }

        let id = self
            .graph
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .add_module(path.to_str().unwrap_or(""));
        self.path_to_id.insert(path.clone(), id);
        match plugin_map {
            Some(m) => {
                self.plugin_source_maps.insert(id, m);
            }
            None => {
                self.plugin_source_maps.remove(&id);
            }
        }

        let content_hash = match hash {
            Some(h) => h,
            None => module_content_hash(&source, &path, &self.config),
        };

        let module = ResolvedModule {
            id,
            path: path.clone(),
            kind,
            source,
            content_hash,
        };

        self.modules.insert(id, module);

        // Guard against unbounded memory growth: every resolved module's
        // full source is kept in `self.modules` for the rest of the build.
        let module_count = self.modules.len();
        if module_count > MAX_MODULES {
            bail!(
                "Module count exceeded maximum ({}). This likely indicates a bug in module resolution.",
                MAX_MODULES
            );
        }
        // Warn on threshold crossings rather than every insertion past the
        // limit, to avoid flooding the log on large builds.
        if module_count == WARN_MODULES + 1
            || (module_count > WARN_MODULES && module_count.is_multiple_of(WARN_MODULES))
        {
            warn!(
                "Large module count ({}). Consider increasing memory limits or splitting the build.",
                module_count
            );
        }

        Ok(id)
    }

    /// Resolve `specifier` as imported from `importer` exactly the way a build
    /// would (aliases, relative paths, extensions, `node_modules`, package
    /// `exports`). Used by the test runner to bundle test files with their
    /// imports.
    pub fn resolve_specifier(&self, specifier: &str, importer: &Path) -> Result<PathBuf> {
        self.resolve(specifier, Some(&importer.to_path_buf()))
    }

    /// Resolve a module specifier to a file path.
    /// `importer` is the path of the importing module (for relative resolution).
    ///
    /// All real resolution lives in `pledgepack-resolver` (aliases,
    /// `imports`/`exports` fields, workspaces, pnpm, extension/index probing).
    /// What remains here is engine-specific: the `/__pledge_router` virtual
    /// module and a root-relative last resort for specifiers that are not
    /// module specifiers at all.
    fn resolve(&self, specifier: &str, importer: Option<&PathBuf>) -> Result<PathBuf> {
        self.resolve_file(specifier, importer, true)
    }

    /// `one_copy` turns further copies of a package's file into the first
    /// one, which depends on the order of the calls.
    fn resolve_file(
        &self,
        specifier: &str,
        importer: Option<&PathBuf>,
        one_copy: bool,
    ) -> Result<PathBuf> {
        // `./logo.svg?raw`: the module is about the file.
        if let Some((file, query)) = specifier.rsplit_once('?')
            && matches!(query, "raw" | "url" | "inline" | "no-inline" | "sprite")
        {
            let mut path = self
                .resolve_file(file, importer, one_copy)?
                .into_os_string();
            path.push("?");
            path.push(query);
            return Ok(PathBuf::from(path));
        }
        // Virtual modules: /__pledge_router → .pledge/gen/__pledge_router.tsx
        if specifier == "/__pledge_router" {
            let gen_router = self
                .config
                .root
                .join(".pledge")
                .join("gen")
                .join("__pledge_router.tsx");
            if gen_router.exists() {
                return Ok(gen_router);
            }
            // Fallback: check out_dir for CLI-generated router
            let out_router = self
                .config
                .root
                .join(&self.config.out_dir)
                .join("__pledge_router.js");
            if out_router.exists() {
                return Ok(out_router);
            }
        }

        let importer_path = importer
            .map(|p| p.as_path())
            .unwrap_or(self.config.root.as_path());
        match self.resolver.resolve(specifier, importer_path) {
            Ok(path) if one_copy => Ok(self.dedupe_package_file(path)),
            Ok(path) => Ok(path),
            Err(err) => {
                // Last resort: a root-relative specifier that is not a module
                // specifier (e.g. `import "src/util"` without an alias).
                let path = self.config.root.join(specifier);
                if path.exists() {
                    return Ok(path);
                }
                Err(err).with_context(|| format!("Cannot resolve module: {specifier}"))
            }
        }
    }

    /// ROADMAP-2 goal 127: a file of an installed package that is
    /// identical (same package name and version, same path inside the
    /// package, same bytes) to one already resolved — pnpm peer variants,
    /// npm nested copies — resolves to that first copy, so it is bundled and
    /// evaluated once. Different versions of one package are recorded for
    /// [`duplicate_package_versions`](Self::duplicate_package_versions).
    fn dedupe_package_file(&self, path: PathBuf) -> PathBuf {
        let Some(pkg_dir) = crate::client_v3::package_dir_of(&path) else {
            return path;
        };
        let mut d = self.pkg_dedupe.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(p) = d.memo.get(&path) {
            return p.clone();
        }
        let id = d
            .packages
            .entry(pkg_dir.clone())
            .or_insert_with(|| {
                std::fs::read_to_string(pkg_dir.join("package.json"))
                    .ok()
                    .and_then(|t| serde_json::from_str::<serde_json::Value>(&t).ok())
                    .and_then(|v| {
                        Some((
                            v.get("name")?.as_str()?.to_string(),
                            v.get("version")?.as_str()?.to_string(),
                        ))
                    })
            })
            .clone();
        let Some((name, version)) = id else {
            d.memo.insert(path.clone(), path.clone());
            return path;
        };
        d.versions
            .entry(name.clone())
            .or_default()
            .entry(version.clone())
            .or_insert_with(|| pkg_dir.clone());
        let rel = path
            .strip_prefix(&pkg_dir)
            .map(crate::normalize_path)
            .unwrap_or_default();
        let ready = self.fetched.get(&path).map(|f| f.file_hash);
        let hash = ready.or_else(|| std::fs::read(&path).map(|b| blake3::hash(&b)).ok());
        let canonical = match hash {
            Some(h) => {
                let copies = d.copies.entry((name, version, rel)).or_default();
                match copies.iter().find(|(x, _)| *x == h) {
                    Some((_, first)) => first.clone(),
                    None => {
                        copies.push((h, path.clone()));
                        path.clone()
                    }
                }
            }
            None => path.clone(),
        };
        d.memo.insert(path, canonical.clone());
        canonical
    }

    /// Packages bundled in more than one version: name → (version, package
    /// directory), sorted (goal 127).
    pub fn duplicate_package_versions(&self) -> Vec<(String, Vec<(String, PathBuf)>)> {
        let d = self.pkg_dedupe.lock().unwrap_or_else(|e| e.into_inner());
        d.versions
            .iter()
            .filter(|(_, v)| v.len() > 1)
            .map(|(n, v)| {
                (
                    n.clone(),
                    v.iter().map(|(a, b)| (a.clone(), b.clone())).collect(),
                )
            })
            .collect()
    }

    // PR-100 goal 91: the single-module `transform_module`
    // async method was removed from here — zero call sites, fully superseded
    // by `transform_modules_parallel` below (same transform/i18n/encrypt
    // pipeline, run across all modules via rayon instead of one at a time).

    /// Transform multiple modules in parallel using rayon.
    /// Returns transformed outputs keyed by module ID.
    /// Respects build.parallel config (#120) to limit concurrency.
    pub fn transform_modules_parallel(
        &mut self,
        modules: Vec<(ModuleId, ResolvedModule)>,
    ) -> Result<Vec<(ModuleId, CachedOutput)>> {
        let is_production = self.config.mode == crate::config::BuildMode::Production;
        let config = self.config.clone();

        // Feature 120: Build concurrency control
        let parallelism = crate::advanced::determine_parallelism(config.build.parallel);
        let pool = build_transform_pool(parallelism)?;

        let results: Vec<
            Result<(
                ModuleId,
                CachedOutput,
                Option<crate::i18n::TranslationCatalog>,
            )>,
        > = pool.install(|| {
            modules
                .par_iter()
                .map(|(id, module)| {
                    let source_str = String::from_utf8_lossy(&module.source).to_string();
                    let mut deps =
                        crate::import_scan::dependencies(&source_str, &module.path, module.kind);

                    let file_path = module.path.to_str().unwrap_or("");
                    let transform_output = crate::transform::transform(
                        &source_str,
                        module.kind,
                        file_path,
                        is_production,
                        &config,
                    )?;

                    // Goal 161: a template `import()` is expanded by the
                    // transform into static `import()`s the source scan above
                    // can't see; they are linked as dynamic edges.
                    for d in &transform_output.dynamic_imports {
                        if !deps.contains(d) {
                            deps.push(d.clone());
                        }
                    }
                    // i18n-aware bundling: transform locale imports (#106)
                    // The JSX transform adds a runtime import the source
                    // scan above can't see.
                    deps.extend(crate::transform::jsx_runtime_import(
                        module.kind,
                        file_path,
                        &source_str,
                        Some(&transform_output.code),
                        &config,
                        is_production,
                    ));

                    let code = if config.i18n.enabled {
                        crate::i18n::transform_i18n_imports(&transform_output.code, &config.i18n)
                    } else {
                        transform_output.code
                    };

                    // i18n key extraction (#13): extract t('key') calls from TSX/TS/JSX
                    let i18n_keys = if config.i18n.enabled && config.i18n.extract {
                        let extraction = crate::i18n::extract_i18n_keys(&source_str, file_path);
                        if !extraction.keys.is_empty() {
                            let mut catalog = crate::i18n::TranslationCatalog::default();
                            for key in extraction.keys {
                                let key_str = key.key.clone();
                                catalog.keys.entry(key_str).or_default().push(key);
                            }
                            Some(catalog)
                        } else {
                            None
                        }
                    } else {
                        None
                    };

                    // Build-time string encryption (#109)
                    let code = if config.encrypt.enabled {
                        crate::encrypt::encrypt_strings(&code, &config.encrypt)
                            .map(|(c, _)| c)
                            .unwrap_or(code)
                    } else {
                        code
                    };

                    Ok((
                        *id,
                        CachedOutput {
                            code,
                            source_map: transform_output.source_map,
                            deps,
                            is_css: transform_output.is_css,
                            css_modules: transform_output.css_modules,
                            extracted_css: transform_output.extracted_css,
                            is_worker: transform_output.is_worker,
                            dynamic_imports: transform_output.dynamic_imports,
                        },
                        i18n_keys,
                    ))
                })
                .collect()
        });

        // Collect results. Every module's error is reported, not only the
        // first (ROADMAP-2 goal 165).
        let mut outputs = Vec::with_capacity(results.len());
        let mut errors = Vec::new();
        for result in results {
            match result {
                Ok((id, output, i18n_keys)) => {
                    if let Some(catalog) = i18n_keys {
                        self.i18n_catalog.merge(catalog);
                    }
                    outputs.push((id, output));
                }
                Err(e) => errors.push(e),
            }
        }
        if let Some(e) = join_module_errors(errors) {
            return Err(e);
        }
        Ok(outputs)
    }

    /// Transform modules through the task graph (the default pipeline).
    ///
    /// Each module becomes a content-addressed transform task — identical
    /// (source, kind, path, mode, config) inputs yield the same `TaskId`,
    /// so unchanged modules hit the task cache (memory → disk → remote)
    /// without re-running Oxc. Task reads run inside the same rayon pool
    /// the legacy path uses, honoring `build.parallel`.
    ///
    /// i18n and string encryption intentionally run OUTSIDE the memoized
    /// task boundary: `encrypt_strings` draws a fresh random key per call
    /// (goal 15) and must not be frozen into a cached output.
    pub fn transform_modules_via_tasks(
        &mut self,
        modules: Vec<(ModuleId, ResolvedModule)>,
    ) -> Result<(Vec<(ModuleId, CachedOutput)>, usize)> {
        let is_production = self.config.mode == crate::config::BuildMode::Production;
        let config = self.config.clone();
        let engine = self.task_engine.clone().ok_or_else(|| {
            anyhow::anyhow!("transform_modules_via_tasks requires the task engine to be enabled")
        })?;

        let config_hash = crate::task_transform::config_hash(&config);
        let pool = build_transform_pool(crate::advanced::determine_parallelism(
            config.build.parallel,
        ))?;
        let results: Vec<(ModuleId, Transformed)> = pool.install(|| {
            modules
                .par_iter()
                .map(|(id, module)| {
                    let ready = self.transformed.remove(&module.path);
                    let done = ready.map(|(_, r)| r).unwrap_or_else(|| {
                        transform_via_task(
                            &engine,
                            &config,
                            config_hash,
                            is_production,
                            &module.source,
                            &module.path,
                            module.kind,
                        )
                    });
                    (*id, done)
                })
                .collect()
        });

        let mut outputs = Vec::with_capacity(results.len());
        let mut cache_hits = 0usize;
        let mut errors = Vec::new();
        for (id, result) in results {
            let (output, i18n_keys, was_cached) = match result {
                Ok(r) => r,
                Err(e) => {
                    errors.push(e);
                    continue;
                }
            };
            if let Some(catalog) = i18n_keys {
                self.i18n_catalog.merge(catalog);
            }
            if was_cached {
                cache_hits += 1;
            }
            outputs.push((id, output));
        }
        // Every module's error, not only the first (ROADMAP-2 goal 165).
        if let Some(e) = join_module_errors(errors) {
            return Err(e);
        }
        Ok((outputs, cache_hits))
    }

    /// Get a locked reference to the module graph (for dev server / HMR).
    /// Returns a `MutexGuard` — the lock is held for the guard's lifetime.
    pub fn graph(&self) -> std::sync::MutexGuard<'_, Graph> {
        self.graph.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// The serializable module graph — records static vs dynamic dependency
    /// edges per module (see `module_graph::ModuleNode`).
    pub fn module_graph(&self) -> &SerializableModuleGraph {
        &self.module_graph
    }

    /// Modules reachable only through `import()` edges: the transitive
    /// closure of dynamic roots minus everything reachable statically from
    /// the entry points. These are the modules async chunks are built from.
    pub fn async_module_set(&self) -> std::collections::HashSet<ModuleId> {
        // BFS from entries over STATIC edges only.
        let mut static_reach: std::collections::HashSet<ModuleId> =
            self.entry_ids().into_iter().collect();
        let mut stack: Vec<ModuleId> = static_reach.iter().copied().collect();
        while let Some(id) = stack.pop() {
            if let Some(node) = self.module_graph.modules.get(&id) {
                for &dep in &node.dependencies {
                    if static_reach.insert(dep) {
                        stack.push(dep);
                    }
                }
            }
        }
        // BFS from dynamic roots over ALL edges, minus the static set.
        let mut async_reach = std::collections::HashSet::new();
        let mut frontier: Vec<ModuleId> = self
            .module_graph
            .modules
            .values()
            .flat_map(|n| n.dynamic_dependencies.iter().copied())
            .collect();
        frontier.sort_unstable();
        frontier.dedup();
        while let Some(id) = frontier.pop() {
            if static_reach.contains(&id) || !async_reach.insert(id) {
                continue;
            }
            if let Some(node) = self.module_graph.modules.get(&id) {
                frontier.extend(
                    node.dependencies
                        .iter()
                        .chain(node.dynamic_dependencies.iter())
                        .copied(),
                );
            }
        }
        async_reach
    }

    /// Chunks for the modules only `import()` reaches. A module one lazy part
    /// needs is in that part's chunk; one that several need is in a chunk
    /// they share, so opening one part never loads another.
    pub fn async_chunks(&self, export_demand: Option<ExportDemand>) -> Vec<EmitChunk> {
        let lazy = self.async_module_set();
        if lazy.is_empty() {
            return Vec::new();
        }
        let nodes = &self.module_graph.modules;
        let mut roots: Vec<ModuleId> = nodes
            .values()
            .flat_map(|n| n.dynamic_dependencies.iter().copied())
            .filter(|id| lazy.contains(id))
            .collect();
        roots.sort_unstable();
        roots.dedup();
        let mut needed_by: std::collections::BTreeMap<ModuleId, Vec<ModuleId>> = Default::default();
        for &root in &roots {
            let mut seen = HashSet::from([root]);
            let mut stack = vec![root];
            while let Some(id) = stack.pop() {
                needed_by.entry(id).or_default().push(root);
                for &dep in nodes.get(&id).map_or(&[][..], |n| &n.dependencies) {
                    if lazy.contains(&dep) && seen.insert(dep) {
                        stack.push(dep);
                    }
                }
            }
        }
        // Small shared parts travel together: a request each costs more than
        // the few bytes a page may not need.
        const SMALL: usize = 4096;
        let mut groups: std::collections::BTreeMap<Vec<ModuleId>, Vec<ModuleId>> =
            Default::default();
        for (id, users) in needed_by {
            groups.entry(users).or_default().push(id);
        }
        let mut names: HashMap<String, usize> = HashMap::new();
        let mut chunk = |name: String, modules: Vec<ModuleId>| {
            let n = names.entry(name.clone()).or_default();
            *n += 1;
            EmitChunk {
                id: if *n == 1 {
                    format!("{name}-async")
                } else {
                    format!("{name}-{n}-async")
                },
                modules,
                is_entry: false,
                is_async: true,
                stubbed: Vec::new(),
                export_demand: export_demand.clone(),
            }
        };
        let mut out = Vec::new();
        let (mut common, mut shared) = (Vec::new(), Vec::new());
        for (users, members) in groups {
            if let [root] = users[..] {
                out.push(chunk(self.chunk_name(root), members));
                continue;
            }
            let size: usize = members
                .iter()
                .filter_map(|id| self.modules.get(id))
                .map(|m| m.source.len())
                .sum();
            if size < SMALL {
                common.extend(members);
            } else {
                shared.push(members);
            }
        }
        common.sort_unstable();
        shared.push(common);
        for members in shared.into_iter().filter(|m| !m.is_empty()) {
            out.push(chunk("shared".to_string(), members));
        }
        out
    }

    /// A chunk name for a module: its file name, or its folder's for
    /// `pages/about/index.tsx`.
    fn chunk_name(&self, id: ModuleId) -> String {
        let stem = |p: &Path| p.file_stem().map(|s| s.to_string_lossy().into_owned());
        let Some(path) = self.modules.get(&id).map(|m| m.path.as_path()) else {
            return format!("chunk-{id}");
        };
        match stem(path) {
            Some(name) if name == "index" => path.parent().and_then(stem).unwrap_or(name),
            Some(name) => name,
            None => format!("chunk-{id}"),
        }
    }

    /// The lazy chunks a module of one needs besides its own.
    fn lazy_chunks_needed(
        &self,
        id: ModuleId,
        chunk_of: &HashMap<ModuleId, usize>,
        chunks: &[EmitChunk],
    ) -> Vec<usize> {
        let own = chunk_of.get(&id).copied();
        let mut found = std::collections::BTreeSet::new();
        let mut seen = HashSet::from([id]);
        let mut stack = vec![id];
        while let Some(id) = stack.pop() {
            for &dep in self
                .module_graph
                .modules
                .get(&id)
                .map_or(&[][..], |n| &n.dependencies)
            {
                if seen.insert(dep) {
                    if let Some(&at) = chunk_of.get(&dep)
                        && chunks[at].is_async
                        && Some(at) != own
                    {
                        found.insert(at);
                    }
                    stack.push(dep);
                }
            }
        }
        found.into_iter().collect()
    }

    /// Modules ordered by id. `self.modules` is a `HashMap`, so iterating it
    /// directly makes the order of emitted files, CSS `<link>` tags and entry
    /// `<script>` tags differ from run to run (CSS cascade order included).
    fn modules_sorted(&self) -> Vec<&ResolvedModule> {
        let mut v: Vec<&ResolvedModule> = self.modules.values().collect();
        v.sort_unstable_by_key(|m| m.id);
        v
    }

    /// Path of `module_path` relative to the project root, guaranteed to stay
    /// inside the output directory when joined. Modules outside the root (e.g.
    /// hoisted monorepo `node_modules`) used to keep their absolute path, and
    /// `out_dir.join(absolute)` *replaces* `out_dir` — emitting next to the
    /// sources instead of into the output directory.
    fn output_rel_path(&self, module_path: &Path) -> PathBuf {
        if let Ok(rel) = module_path.strip_prefix(&self.config.root) {
            return rel.to_path_buf();
        }
        let mut out = PathBuf::from("_external");
        for comp in module_path.components() {
            match comp {
                // Virtual plugin ids (`virtual:foo`) may contain characters
                // that are invalid in file names.
                std::path::Component::Normal(c) => {
                    out.push(sanitize_path_component(&c.to_string_lossy()))
                }
                std::path::Component::Prefix(p) => {
                    let s: String = p
                        .as_os_str()
                        .to_string_lossy()
                        .chars()
                        .filter(|c| c.is_ascii_alphanumeric())
                        .collect();
                    if !s.is_empty() {
                        out.push(s);
                    }
                }
                _ => {}
            }
        }
        out
    }

    /// Get all resolved modules
    pub fn modules(&self) -> &HashMap<ModuleId, ResolvedModule> {
        &self.modules
    }

    /// Get the entry module IDs (modules resolved from config entry points).
    /// Returns only the actual entry points, not all resolved modules.
    pub fn entry_ids(&self) -> Vec<ModuleId> {
        if !self.entry_module_ids.is_empty() {
            let mut ids = self.entry_module_ids.clone();
            ids.sort_unstable();
            ids.dedup();
            ids
        } else {
            // Fallback: if entry_module_ids wasn't populated (e.g., dev server),
            // derive from config entry + auto_entries
            let entries: Vec<String> = if !self.auto_entries.is_empty() {
                self.auto_entries.clone()
            } else {
                self.config.entry.clone()
            };
            entries
                .iter()
                .filter_map(|e| {
                    let path = self.config.root.join(e);
                    self.path_to_id.get(&path).copied()
                })
                .collect()
        }
    }

    /// The runtime module key for a path — a project-relative path when the
    /// module lives under the root, otherwise its normalized absolute path.
    /// Keys are the identity used by `__pp.def`/`__pp.req` in emitted output.
    /// Do not write `.pledge/gen/__pledge_router.tsx` (CONTRACT-V3 builds:
    /// pledgejs owns `.pledge/gen/` and generates every entry itself).
    pub fn without_router_generation(mut self) -> Self {
        self.generate_router = false;
        self
    }

    /// Server build: leave packages matched by `spec` (and Node builtins)
    /// in `node_modules`; they are loaded with `require` at run time.
    pub fn with_externals(mut self, spec: crate::client_v3::ExternalsSpec) -> Self {
        self.externals = Some(spec);
        self
    }

    /// Client v3 emit: chunks import each other as `@pp-chunk/<name>`
    /// instead of `./<name>.<hash>.js`; the page maps the specifiers with
    /// an import map ([`ClientEmit::import_map`]). A chunk's hash then
    /// changes only when its own content does (ROADMAP-2 goal 123).
    pub fn with_bare_chunk_imports(mut self, on: bool) -> Self {
        self.bare_chunk_imports = on;
        self
    }

    /// Package names the build left external, sorted.
    pub fn externals_used(&self) -> Vec<String> {
        self.externals_used
            .lock()
            .map(|s| s.iter().cloned().collect())
            .unwrap_or_default()
    }

    /// Export names of a module's source (`default` included), sorted.
    /// ESM syntax only: a CommonJS module reports none. `export * from`
    /// is followed through modules of this build.
    pub fn export_names(&self, id: ModuleId) -> Vec<String> {
        let mut out = std::collections::BTreeSet::new();
        let mut seen = HashSet::new();
        self.collect_export_names(id, &mut out, &mut seen, true);
        out.into_iter().collect()
    }

    fn collect_export_names(
        &self,
        id: ModuleId,
        out: &mut std::collections::BTreeSet<String>,
        seen: &mut HashSet<ModuleId>,
        include_default: bool,
    ) {
        use oxc::ast::ast::{Declaration, ModuleDeclaration};
        if !seen.insert(id) {
            return;
        }
        let Some(module) = self.modules.get(&id) else {
            return;
        };
        let source = String::from_utf8_lossy(&module.source).into_owned();
        let allocator = oxc::allocator::Allocator::default();
        let st = oxc::span::SourceType::from_path(&module.path)
            .unwrap_or_else(|_| oxc::span::SourceType::tsx());
        let ret = oxc::parser::Parser::new(&allocator, &source, st).parse();
        let mut stars: Vec<String> = Vec::new();
        for stmt in &ret.program.body {
            let Some(decl) = stmt.as_module_declaration() else {
                continue;
            };
            match decl {
                ModuleDeclaration::ExportDefaultDeclaration(_) => {
                    if include_default {
                        out.insert("default".into());
                    }
                }
                ModuleDeclaration::ExportNamedDeclaration(n) => {
                    if n.export_kind.is_type() {
                        continue;
                    }
                    for sp in &n.specifiers {
                        if sp.export_kind.is_type() {
                            continue;
                        }
                        let name = sp.exported.name().to_string();
                        if name != "default" || include_default {
                            out.insert(name);
                        }
                    }
                    if let Some(d) = &n.declaration {
                        match d {
                            Declaration::VariableDeclaration(v) => {
                                for dcl in &v.declarations {
                                    for b in dcl.id.get_binding_identifiers() {
                                        out.insert(b.name.to_string());
                                    }
                                }
                            }
                            Declaration::FunctionDeclaration(f) => {
                                if let Some(i) = &f.id {
                                    out.insert(i.name.to_string());
                                }
                            }
                            Declaration::ClassDeclaration(c) => {
                                if let Some(i) = &c.id {
                                    out.insert(i.name.to_string());
                                }
                            }
                            _ => {}
                        }
                    }
                }
                ModuleDeclaration::ExportAllDeclaration(a) => match &a.exported {
                    Some(e) => {
                        out.insert(e.name().to_string());
                    }
                    None => stars.push(a.source.value.to_string()),
                },
                _ => {}
            }
        }
        for spec in stars {
            if let Ok(p) = self.resolve(&spec, Some(&module.path))
                && let Some(&dep) = self.path_to_id.get(&p)
            {
                self.collect_export_names(dep, out, seen, false);
            }
        }
    }

    /// The config this engine builds with.
    pub fn config(&self) -> &PledgeConfig {
        &self.config
    }

    /// Module id → runtime key (project-relative path) for every module.
    pub fn module_keys(&self) -> HashMap<ModuleId, String> {
        self.modules
            .iter()
            .map(|(id, m)| (*id, self.module_key(&m.path)))
            .collect()
    }

    fn module_key(&self, path: &Path) -> String {
        match path.strip_prefix(&self.config.root) {
            Ok(rel) => crate::normalize_path(rel),
            Err(_) => crate::normalize_path(path),
        }
    }

    /// Collect all module code into a single bundle string for edge bundle
    /// generation. Renders through the same `__pp.def`/`__pp.req` lowering as
    /// file emit so edge bundles are actually runnable (no raw specifiers).
    pub fn collect_bundle_code(&self) -> Result<String> {
        let modules: Vec<ModuleId> = self.modules_sorted().iter().map(|m| m.id).collect();
        let chunk = EmitChunk {
            id: "edge".to_string(),
            modules: modules.clone(),
            is_entry: true,
            is_async: false,
            stubbed: Vec::new(),
            export_demand: None,
        };
        let module_keys: HashMap<ModuleId, String> = self
            .modules
            .iter()
            .map(|(id, m)| (*id, self.module_key(&m.path)))
            .collect();
        let id_by_key: HashMap<String, ModuleId> =
            module_keys.iter().map(|(id, k)| (k.clone(), *id)).collect();
        let chunk_of: HashMap<ModuleId, usize> = modules.iter().map(|id| (*id, 0usize)).collect();
        let mut res_memo = HashMap::new();
        let rendered = self.render_chunk(
            &chunk,
            &module_keys,
            &id_by_key,
            &chunk_of,
            std::slice::from_ref(&chunk),
            &mut res_memo,
            None,
            &Assets::Inline,
        )?;
        let mut bundle = rendered.content;
        trim_runtime(std::iter::once(&mut bundle));
        if !rendered.css.is_empty() {
            bundle.push_str("\n/* === CSS === */\n");
            bundle.push_str(&rendered.css);
        }
        Ok(bundle)
    }

    /// Get the function-level cache (transformed outputs)
    pub fn function_cache(&self) -> &DashMap<u64, CachedOutput> {
        &self.function_cache
    }

    /// The env-value fingerprint mixed into every transform-cache key.
    pub fn env_fingerprint(&self) -> u64 {
        self.env_fingerprint
    }

    /// Get the extracted i18n translation catalog (#13)
    pub fn i18n_catalog(&self) -> &crate::i18n::TranslationCatalog {
        &self.i18n_catalog
    }

    /// Emit production build artifacts using optimizer-produced chunk groupings.
    ///
    /// Instead of writing each module as a separate file (the default `emit`
    /// behavior), this method concatenates all modules in each chunk into a
    /// single output file. This ensures the optimizer's code-splitting decisions
    /// (vendor chunks, shared chunks, entry chunks) are reflected in the output.
    ///
    /// Falls back to per-module `emit()` when `chunks` is empty, preserving
    /// backward compatibility for callers that don't use the optimizer.
    pub fn emit_with_chunks(&self, chunks: &[EmitChunk]) -> Result<()> {
        self.emit_with_chunks_hooks(chunks, None)
    }

    /// Whether any output of the build is for a browser.
    fn targets_browser(&self) -> bool {
        use crate::config::{Target, TargetConfig};
        match &self.config.target {
            TargetConfig::Single(t) => *t == Target::Browser,
            TargetConfig::Multiple(ts) => ts.contains(&Target::Browser),
        }
    }

    /// Render one chunk's content: runtime prelude + every module lowered to
    /// a `__pp.def` registration (specifiers rewritten to module keys), plus
    /// the entry bootstrap for entry chunks. Returns the JS content, the
    /// chunk's extracted CSS, and per-module source-map sections.
    #[allow(clippy::too_many_arguments)]
    fn render_chunk(
        &self,
        chunk: &EmitChunk,
        module_keys: &HashMap<ModuleId, String>,
        id_by_key: &HashMap<String, ModuleId>,
        chunk_of: &HashMap<ModuleId, usize>,
        chunks: &[EmitChunk],
        res_memo: &mut HashMap<(String, PathBuf), Resolution>,
        runner: Option<&HookRunner<'_>>,
        assets_to: &Assets,
    ) -> Result<RenderedChunk> {
        self.render_chunk_with(
            chunk,
            module_keys,
            id_by_key,
            chunk_of,
            chunks,
            res_memo,
            runner,
            &crate::bundle::compact_runtime(crate::bundle::RUNTIME_PRELUDE),
            false,
            assets_to,
            &HashSet::new(),
        )
    }

    /// [`Assets::rewrite_css`] with this build's resolver, for package files
    /// (`~pkg/font.woff2`) and aliases.
    fn place_css_urls(
        &self,
        css: &str,
        css_path: &Path,
        assets_to: &Assets,
        out: &mut Vec<String>,
    ) -> Result<String> {
        let resolve = |spec: &str, importer: &Path| self.resolver.resolve(spec, importer).ok();
        assets_to.rewrite_css(css, css_path, &self.config, &resolve, out)
    }

    /// The body of a module that names its own file by its place on disk,
    /// with the address of the copy in the output instead. `None` when there
    /// is no file (a virtual module).
    fn file_module(
        &self,
        module: &ResolvedModule,
        code: &str,
        assets_to: &Assets,
        out: &mut Vec<String>,
    ) -> Result<Option<String>> {
        let file = crate::module::file_of(&module.path);
        if matches!(
            ModuleKind::from_path(&file),
            ModuleKind::Css | ModuleKind::Sass
        ) {
            // `x.css?url`: the compiled stylesheet, not its source.
            let Some(name) = self.place_stylesheet(&file, assets_to, out)? else {
                return Ok(None);
            };
            return Ok(Some(default_export(&name)));
        }
        let Some(url) = assets_to.js_url(&file, out)? else {
            return Ok(None);
        };
        if module.kind == ModuleKind::Asset && matches!(assets_to, Assets::BesideChunk(_)) {
            return Ok(Some(default_export(&url)));
        }
        // Media, WebAssembly: code around the address, and maybe a second
        // file next to the first.
        let mut code = code.to_string();
        for (literal, sibling) in own_file_literals(&file) {
            if !code.contains(&literal) {
                continue;
            }
            let new = match sibling {
                None => url.clone(),
                Some(f) => assets_to
                    .js_url(&f, out)?
                    .unwrap_or_else(|| "undefined".to_string()),
            };
            code = code.replace(&literal, &new);
        }
        let lowered = crate::bundle::lower_module_with(
            &code,
            &mut |s: &str| crate::bundle::SpecResolution::External(s.to_string()),
            &mut |_: &str, _: &crate::bundle::SpecResolution| true,
            None,
            &crate::bundle::LowerOptions::default(),
        );
        Ok(Some(lowered.body))
    }

    /// Compile the stylesheet `file` and place it; JavaScript for its
    /// address.
    fn place_stylesheet(
        &self,
        file: &Path,
        assets_to: &Assets,
        out: &mut Vec<String>,
    ) -> Result<Option<String>> {
        let Ok(source) = std::fs::read(file) else {
            return Ok(None);
        };
        let source = self.precompiled_css(file).unwrap_or(source);
        let compiled = crate::transform::transform(
            &String::from_utf8_lossy(&source),
            ModuleKind::from_path(file),
            &file.to_string_lossy(),
            self.config.mode == crate::config::BuildMode::Production,
            &self.config,
        )?;
        let css = match compiled.css_modules.as_deref() {
            Some(map) => crate::transform::scope_css_module_classes(&compiled.code, map),
            None => compiled.code,
        };
        let css = self.place_css_urls(&css, file, &assets_to.beside_assets(), out)?;
        assets_to
            .js_bytes(&file.with_extension("css"), css.as_bytes(), out)
            .map(Some)
    }

    /// Goal 61: decide which modules of `chunk` fold into their importer
    /// and build each tree's combined code. A module folds when it is a
    /// JS module of this chunk that [`crate::hoist::analyze`] does not rule
    /// out, is no entry point (`extra_roots` adds the caller's), no
    /// `import()` target and no tree-shaken stub, and exactly one module
    /// of the build imports it: one of this chunk, only through static
    /// declarations, under the same Node interop. A fold that would run a
    /// module's body before an import of its tree that ESM runs earlier is
    /// undone, as is every tree [`crate::hoist::combine`] refuses.
    #[allow(clippy::too_many_arguments)]
    fn plan_hoisting(
        &self,
        chunk: &EmitChunk,
        module_keys: &HashMap<ModuleId, String>,
        res_memo: &mut HashMap<(String, PathBuf), Resolution>,
        runner: Option<&HookRunner<'_>>,
        assets_to: &Assets,
        extra_roots: &HashSet<ModuleId>,
        async_keys: &HashSet<String>,
    ) -> HoistPlan {
        struct Cand {
            facts: crate::hoist::Facts,
            /// Static specifier → target (None: external/unresolved).
            deps: Vec<(String, Option<ModuleId>)>,
            /// Targets of pinned specifiers.
            pinned: HashSet<ModuleId>,
        }
        let demand = chunk.export_demand.as_ref();
        let empty_stubs: HashSet<ModuleId> = chunk
            .stubbed
            .iter()
            .copied()
            .filter(|id| !demand.is_some_and(|d| d.has_effects(*id)))
            .collect();
        let mut inert: HashSet<ModuleId> = HashSet::new();
        let mut cands: HashMap<ModuleId, Cand> = HashMap::new();
        // Each module is parsed once more for its facts; that depends on
        // nothing else, so it uses every core.
        let p_facts = crate::profile::phase("hoist_facts");
        let mut all_facts: HashMap<ModuleId, crate::hoist::Facts> = self.on_every_core(|| {
            use rayon::prelude::*;
            chunk
                .modules
                .par_iter()
                .filter_map(|id| {
                    let module = self.modules.get(id)?;
                    let cached = self.cached_for(module)?;
                    if cached.is_css || names_its_file(module, &cached.code, assets_to) {
                        return None;
                    }
                    let code = if cached.source_map.is_some() {
                        strip_source_mapping_url(&cached.code)
                    } else {
                        cached.code.as_str()
                    };
                    Some((*id, crate::hoist::analyze(code)))
                })
                .collect()
        });
        drop(p_facts);
        let p_plan = crate::profile::phase("hoist_plan");
        for &id in &chunk.modules {
            let Some(module) = self.modules.get(&id) else {
                continue;
            };
            let Some(cached) = self.cached_for(module) else {
                continue;
            };
            if cached.is_css || names_its_file(module, &cached.code, assets_to) {
                inert.insert(id);
                continue;
            }
            let Some(facts) = all_facts.remove(&id) else {
                continue;
            };
            let mut target =
                |spec: &str| match self.resolve_memo(res_memo, spec, &module.path, runner) {
                    Ok(Resolution::File(p)) => self.path_to_id.get(&p).copied(),
                    _ => None,
                };
            let deps = facts
                .static_specs
                .iter()
                .map(|s| (s.clone(), target(s)))
                .collect();
            let pinned = facts.pinned.iter().filter_map(|s| target(s)).collect();
            cands.insert(
                id,
                Cand {
                    facts,
                    deps,
                    pinned,
                },
            );
        }
        let mut importers: HashMap<ModuleId, HashSet<ModuleId>> = HashMap::new();
        let mut dynamic: HashSet<ModuleId> = HashSet::new();
        for node in self.module_graph.modules.values() {
            for d in &node.dependencies {
                importers.entry(*d).or_default().insert(node.id);
            }
            dynamic.extend(node.dynamic_dependencies.iter().copied());
        }
        let entries: HashSet<ModuleId> = self
            .entry_ids()
            .into_iter()
            .chain(self.entry_module_ids.iter().copied())
            .chain(extra_roots.iter().copied())
            .collect();

        // Which modules may fold at all, whatever tree their importers end
        // up in: every importer is a JS module of this chunk that imports
        // it only through static declarations, under the same Node interop.
        let mut ids: Vec<ModuleId> = cands.keys().copied().collect();
        ids.sort_unstable();
        let mut foldable: HashMap<ModuleId, Vec<ModuleId>> = HashMap::new();
        for &id in &ids {
            let c = &cands[&id];
            if c.facts.blocker.is_some()
                || c.facts.attributes
                || entries.contains(&id)
                || dynamic.contains(&id)
                || chunk.stubbed.contains(&id)
            {
                continue;
            }
            let Some(imps) = importers.get(&id) else {
                continue;
            };
            let mut imps: Vec<ModuleId> = imps.iter().copied().collect();
            imps.sort_unstable();
            let ok = imps.iter().all(|x| {
                cands.get(x).is_some_and(|xc| {
                    !xc.facts.attributes
                        && !xc.pinned.contains(&id)
                        && xc.deps.iter().any(|(_, t)| *t == Some(id))
                        && !c.deps.iter().any(|(_, t)| *t == Some(*x))
                        && self.node_esm(&self.modules[&id].path)
                            == self.node_esm(&self.modules[x].path)
                })
            });
            if ok && !imps.is_empty() {
                foldable.insert(id, imps);
            }
        }

        // A foldable module joins the tree of its importers when they all
        // belong to one tree (a module imported from one place is the
        // common case; a module several members of a tree share is folded
        // too and runs at its first import, as ESM runs it). Folds that
        // break ESM order, or would close an import cycle inside a tree,
        // are banned and the assignment is recomputed.
        // `banned` holds (module, root) pairs: that module may not join that
        // tree, but may still root a tree of its own or join another.
        let assign = |banned: &HashSet<(ModuleId, ModuleId)>| -> HashMap<ModuleId, ModuleId> {
            let mut root_of: HashMap<ModuleId, ModuleId> = HashMap::new();
            let mut unfolded: HashSet<ModuleId> = HashSet::new();
            let pending = |id: &ModuleId| foldable.contains_key(id);
            loop {
                let mut changed = false;
                for &id in &ids {
                    if !pending(&id) || root_of.contains_key(&id) || unfolded.contains(&id) {
                        continue;
                    }
                    let mut common: Option<ModuleId> = None;
                    let mut unknown = false;
                    let mut split = false;
                    for x in &foldable[&id] {
                        let r = if let Some(r) = root_of.get(x) {
                            *r
                        } else if !pending(x) || unfolded.contains(x) {
                            *x
                        } else {
                            unknown = true;
                            continue;
                        };
                        if common.is_some_and(|c| c != r) {
                            split = true;
                        }
                        common.get_or_insert(r);
                    }
                    if split
                        || common == Some(id)
                        || common.is_some_and(|r| banned.contains(&(id, r)))
                    {
                        unfolded.insert(id);
                        changed = true;
                    } else if !unknown && let Some(r) = common {
                        root_of.insert(id, r);
                        changed = true;
                    }
                }
                if changed {
                    continue;
                }
                // Only modules waiting on each other are left (a cycle):
                // the first one stays a record.
                match ids
                    .iter()
                    .find(|id| pending(id) && !root_of.contains_key(id) && !unfolded.contains(id))
                {
                    Some(&id) => {
                        unfolded.insert(id);
                    }
                    None => break,
                }
            }
            root_of
        };

        // ESM evaluation order: in a tree, every import that is not folded
        // runs (in the combined record's prologue) before any folded body.
        // Ban the earliest folded body that is not inert while a fresh
        // import follows it, or while the tree imports an async module
        // (top-level await): ESM runs independent siblings while it is
        // suspended, a combined record would wait for it first. An import
        // cycle inside a tree bans the module that closes it.
        #[derive(Clone, PartialEq)]
        enum Ev {
            Req(Result<ModuleId, String>),
            Body(ModuleId),
            Cycle(ModuleId),
        }
        fn events(
            x: ModuleId,
            root: ModuleId,
            cands: &HashMap<ModuleId, Cand>,
            root_of: &HashMap<ModuleId, ModuleId>,
            seen: &mut HashSet<ModuleId>,
            active: &mut Vec<ModuleId>,
            out: &mut Vec<Ev>,
        ) {
            active.push(x);
            if let Some(c) = cands.get(&x) {
                for (spec, t) in &c.deps {
                    match t {
                        Some(t) if root_of.get(t) == Some(&root) => {
                            if active.contains(t) {
                                out.push(Ev::Cycle(*t));
                            } else if seen.insert(*t) {
                                events(*t, root, cands, root_of, seen, active, out);
                            }
                        }
                        Some(t) if *t == root => out.push(Ev::Cycle(*t)),
                        Some(t) => out.push(Ev::Req(Ok(*t))),
                        None => out.push(Ev::Req(Err(spec.clone()))),
                    }
                }
            }
            active.pop();
            if x != root {
                out.push(Ev::Body(x));
            }
        }
        let mut banned: HashSet<(ModuleId, ModuleId)> = HashSet::new();
        let root_of = loop {
            let root_of = assign(&banned);
            let mut roots: Vec<ModuleId> = root_of.values().copied().collect();
            roots.sort_unstable();
            roots.dedup();
            let mut ban = None;
            for &r in &roots {
                let mut evs = Vec::new();
                events(
                    r,
                    r,
                    &cands,
                    &root_of,
                    &mut HashSet::new(),
                    &mut Vec::new(),
                    &mut evs,
                );
                if let Some(Ev::Cycle(t)) = evs.iter().find(|e| matches!(e, Ev::Cycle(_))) {
                    // The root itself cannot be banned; ban a folded module
                    // on the cycle instead.
                    let on_cycle = if *t == r {
                        evs.iter().rev().find_map(|e| match e {
                            Ev::Body(b) => Some(*b),
                            _ => None,
                        })
                    } else {
                        Some(*t)
                    };
                    if let Some(b) = on_cycle {
                        ban = Some((b, r));
                        break;
                    }
                }
                let mut first_body = None;
                let mut reqs: Vec<&Result<ModuleId, String>> = Vec::new();
                let mut bad = evs.iter().any(|e| {
                    matches!(e, Ev::Req(Ok(i)) if module_keys.get(i).is_some_and(|k| async_keys.contains(k)))
                });
                for e in &evs {
                    match e {
                        // Running an inert body early cannot be observed.
                        Ev::Body(b) if !cands[b].facts.inert => {
                            first_body.get_or_insert(*b);
                        }
                        Ev::Body(_) | Ev::Cycle(_) => {}
                        Ev::Req(t) => {
                            // A tree-shaken stub is an empty record: running
                            // it later than ESM would cannot be observed.
                            let fresh = !reqs.contains(&t)
                                && !matches!(t, Ok(i) if inert.contains(i) || empty_stubs.contains(i));
                            if first_body.is_some() && fresh {
                                bad = true;
                                break;
                            }
                            reqs.push(t);
                        }
                    }
                }
                if bad && let Some(b) = first_body {
                    ban = Some((b, r));
                    break;
                }
            }
            match ban {
                Some(b) if banned.insert(b) => {}
                _ => break root_of,
            }
        };

        drop(p_plan);
        let _p_combine = crate::profile::phase("hoist_combine");
        // Minified builds give folded bindings short names; `keepNames`
        // keeps `fn.name` readable, so it keeps the `name$N` form.
        let opt = self.config.optimize.as_ref();
        let short_names = self.config.mode == crate::config::BuildMode::Production
            && opt.and_then(|o| o.minify).unwrap_or(true)
            && opt.and_then(|o| o.keep_names) != Some(true);
        let mut plan = HoistPlan::default();
        let mut trees: std::collections::BTreeMap<ModuleId, Vec<ModuleId>> =
            std::collections::BTreeMap::new();
        for (&m, &r) in &root_of {
            trees.entry(r).or_default().push(m);
        }
        // Tree-shaken stubs of this chunk, by key: side-effect free with no
        // export anyone reads, so unread imports of them can go.
        let pure: Arc<HashSet<String>> = Arc::new(
            empty_stubs
                .iter()
                .filter_map(|id| module_keys.get(id).cloned())
                .collect(),
        );
        for (r, mut folded) in trees {
            folded.sort_unstable();
            let mut members: Vec<ModuleId> = vec![r];
            members.extend(folded);
            let index: HashMap<ModuleId, usize> =
                members.iter().enumerate().map(|(i, m)| (*m, i)).collect();
            let codes: Vec<_> = members
                .iter()
                .map(|id| self.modules.get(id).and_then(|m| self.cached_for(m)))
                .collect();
            if codes.iter().any(Option::is_none) {
                continue;
            }
            // A module is a member of one tree, so its names can move there.
            let mut names: HashMap<ModuleId, HashSet<String>> = members
                .iter()
                .filter_map(|id| Some((*id, std::mem::take(&mut cands.get_mut(id)?.facts.names))))
                .collect();
            let hm: Vec<crate::hoist::Member> = members
                .iter()
                .zip(&codes)
                .map(|(id, c)| {
                    let c = c.as_ref().expect("checked");
                    let code = if c.source_map.is_some() {
                        strip_source_mapping_url(&c.code)
                    } else {
                        c.code.as_str()
                    };
                    let inline = cands[id]
                        .deps
                        .iter()
                        .filter_map(|(s, t)| {
                            let t = (*t)?;
                            (root_of.get(&t) == Some(&r)).then(|| (s.clone(), index[&t]))
                        })
                        .collect();
                    crate::hoist::Member {
                        code,
                        inline,
                        keep: chunk.export_demand.as_ref().and_then(|d| d.keep_set(*id)),
                        pure: pure.clone(),
                        names: names.remove(id).unwrap_or_default(),
                    }
                })
                .collect();
            let paths: Vec<PathBuf> = members
                .iter()
                .map(|id| self.modules[id].path.clone())
                .collect();
            // Resolved up front (`combine` asks only about the static
            // import/export sources `analyze` lists), so the resolver is a
            // plain table a big-stack thread can use.
            let table: Vec<HashMap<String, crate::bundle::SpecResolution>> = members
                .iter()
                .enumerate()
                .map(|(m, id)| {
                    cands[id]
                        .facts
                        .static_specs
                        .iter()
                        .map(|spec| {
                            let res = match self.resolve_memo(res_memo, spec, &paths[m], runner) {
                                Ok(Resolution::File(p)) => self
                                    .path_to_id
                                    .get(&p)
                                    .and_then(|id| module_keys.get(id))
                                    .map(|k| crate::bundle::SpecResolution::Module(k.clone()))
                                    .unwrap_or_else(|| {
                                        crate::bundle::SpecResolution::External(spec.clone())
                                    }),
                                _ => crate::bundle::SpecResolution::External(spec.clone()),
                            };
                            (spec.clone(), res)
                        })
                        .collect()
                })
                .collect();
            let mut resolve = |m: usize, spec: &str| {
                table[m]
                    .get(spec)
                    .cloned()
                    .unwrap_or_else(|| crate::bundle::SpecResolution::External(spec.to_string()))
            };
            // `combine` recurses once per folded import with a large frame:
            // a long import chain needs more stack than a thread has by
            // default (Windows' main thread: 1 MB), so a tree with many
            // members runs on a thread with room for the deepest one.
            let combined = if hm.len() <= 8 {
                crate::hoist::combine(&hm, 0, short_names, &mut resolve)
            } else {
                std::thread::scope(|s| {
                    std::thread::Builder::new()
                        .name("pledge-hoist".into())
                        .stack_size(64 << 20)
                        .spawn_scoped(s, || {
                            crate::hoist::combine(&hm, 0, short_names, &mut resolve)
                        })
                        .map_err(|e| format!("hoisting thread: {e}"))
                        .and_then(|h| {
                            h.join()
                                .map_err(|_| "hoisting thread panicked".to_string())?
                        })
                })
            };
            match combined {
                Ok(c) => {
                    plan.folded.extend(members[1..].iter().copied());
                    plan.roots.insert(r, (c, members));
                }
                Err(e) => tracing::debug!(
                    "scope hoisting skipped for {}: {e}",
                    crate::display_path(&self.modules[&r].path)
                ),
            }
        }
        plan
    }

    /// [`render_chunk`](Self::render_chunk) with an explicit runtime
    /// prelude; `always_dyn` lowers every internal `import()` to `__pp.dyn`
    /// (CONTRACT-V3 client chunks: a page never has every static chunk).
    #[allow(clippy::too_many_arguments)]
    /// Goal 157: the module keys whose evaluation is asynchronous — a
    /// top-level `await`, or a static import of such a module (to a fixed
    /// point). Computed once per build.
    fn async_module_keys(
        &self,
        module_keys: &HashMap<ModuleId, String>,
        res_memo: &mut HashMap<(String, PathBuf), Resolution>,
        runner: Option<&HookRunner<'_>>,
    ) -> Arc<HashSet<String>> {
        if let Some(k) = self
            .async_keys
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .as_ref()
        {
            return k.clone();
        }
        let mut asynchronous: HashSet<String> = HashSet::new();
        let mut imports: Vec<(String, Vec<String>)> = Vec::new();
        let any_await = self.modules.values().any(|m| {
            self.cached_for(m)
                .is_some_and(|c| !c.is_css && c.code.contains("await"))
        });
        if any_await {
            // Parsing needs nothing but the module, so it uses every core.
            let scanned: Vec<_> = self.on_every_core(|| {
                use rayon::prelude::*;
                let scan = |(id, m)| {
                    let c = self.cached_for(m).filter(|c| !c.is_css)?;
                    Some((id, m, crate::bundle::async_scan(&c.code)))
                };
                self.modules.par_iter().filter_map(scan).collect()
            });
            for (id, m, (tla, specs)) in scanned {
                let Some(key) = module_keys.get(id) else {
                    continue;
                };
                if tla {
                    asynchronous.insert(key.clone());
                }
                let deps = specs
                    .iter()
                    .filter_map(|s| match self.resolve_memo(res_memo, s, &m.path, runner) {
                        Ok(Resolution::File(p)) => self
                            .path_to_id
                            .get(&p)
                            .and_then(|d| module_keys.get(d))
                            .cloned(),
                        _ => None,
                    })
                    .collect();
                imports.push((key.clone(), deps));
            }
            loop {
                let before = asynchronous.len();
                for (k, deps) in &imports {
                    if !asynchronous.contains(k) && deps.iter().any(|d| asynchronous.contains(d)) {
                        asynchronous.insert(k.clone());
                    }
                }
                if asynchronous.len() == before {
                    break;
                }
            }
        }
        let k = Arc::new(asynchronous);
        *self.async_keys.lock().unwrap_or_else(|e| e.into_inner()) = Some(k.clone());
        k
    }

    /// Whether a module that an `import()` loads is CommonJS.
    fn is_common_js(&self, id: ModuleId) -> bool {
        let mut known = self.common_js.lock().unwrap_or_else(|e| e.into_inner());
        *known.entry(id).or_insert_with(|| {
            self.modules
                .get(&id)
                .and_then(|m| self.cached_for(m))
                .is_some_and(|c| !c.is_css && !crate::bundle::has_module_syntax(&c.code))
        })
    }

    /// Goal 156: is `path` ESM in Node's sense (`.mjs`/`.mts`, or under the
    /// nearest `package.json` with `"type": "module"`)? `.cjs`/`.cts` never.
    fn node_esm(&self, path: &Path) -> bool {
        match path.extension().and_then(|e| e.to_str()) {
            Some("mjs" | "mts") => return true,
            Some("cjs" | "cts") => return false,
            _ => {}
        }
        let Some(dir) = path.parent() else {
            return false;
        };
        let mut cache = self.esm_dirs.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(v) = cache.get(dir) {
            return *v;
        }
        let mut found = false;
        let mut d = Some(dir);
        while let Some(cur) = d {
            if let Ok(text) = std::fs::read_to_string(cur.join("package.json")) {
                found = serde_json::from_str::<serde_json::Value>(&text)
                    .ok()
                    .and_then(|v| {
                        v.get("type")
                            .and_then(|t| t.as_str())
                            .map(|t| t == "module")
                    })
                    .unwrap_or(false);
                break;
            }
            d = cur.parent();
        }
        cache.insert(dir.to_path_buf(), found);
        found
    }

    #[allow(clippy::too_many_arguments)]
    fn render_chunk_with(
        &self,
        chunk: &EmitChunk,
        module_keys: &HashMap<ModuleId, String>,
        id_by_key: &HashMap<String, ModuleId>,
        chunk_of: &HashMap<ModuleId, usize>,
        chunks: &[EmitChunk],
        res_memo: &mut HashMap<(String, PathBuf), Resolution>,
        runner: Option<&HookRunner<'_>>,
        prelude: &str,
        always_dyn: bool,
        assets_to: &Assets,
        extra_roots: &HashSet<ModuleId>,
    ) -> Result<RenderedChunk> {
        let async_keys = self.async_module_keys(module_keys, res_memo, runner);
        let common_js = |key: &str| id_by_key.get(key).is_some_and(|id| self.is_common_js(*id));
        let hoist = if self.config.build.scope_hoist {
            self.plan_hoisting(
                chunk,
                module_keys,
                res_memo,
                runner,
                assets_to,
                extra_roots,
                &async_keys,
            )
        } else {
            HoistPlan::default()
        };
        let mut chunk_content = String::from(prelude);
        // The CSS of each module of the chunk; put in order below.
        let mut styles: Vec<(ModuleId, String)> = Vec::new();
        let mut assets: Vec<String> = Vec::new();
        // (0-based line in the chunk where the module starts, module map)
        let mut map_sections: Vec<(usize, String)> = Vec::new();
        let mut line = prelude.matches('\n').count();
        // Goal 128: lowering helpers the chunk's modules import from
        // `@oxc-project/runtime/helpers/*` that no installed package
        // provides; the embedded copies are registered after the modules.
        let mut helpers: std::collections::BTreeSet<String> = std::collections::BTreeSet::new();

        for &module_id in &chunk.modules {
            let module = self.modules.get(&module_id).ok_or_else(|| {
                anyhow::anyhow!(
                    "chunk '{}' references module id {} that is not part of the build",
                    chunk.id,
                    module_id
                )
            })?;
            let cached = self.cached_for(module).ok_or_else(|| {
                anyhow::anyhow!(
                    "chunk '{}': transformed output for {} is missing from the cache — \
                     refusing to silently drop it from the bundle",
                    chunk.id,
                    crate::display_path(&module.path)
                )
            })?;
            let module_key = module_keys
                .get(&module_id)
                .cloned()
                .unwrap_or_else(|| crate::normalize_path(&module.path));
            // A module that stands for a file (an image, a font, `?url`):
            // the file goes to the output and the module's value is its
            // address (goal 111).
            if names_its_file(module, &cached.code, assets_to) {
                let body = self.file_module(module, &cached.code, assets_to, &mut assets)?;
                if let Some(body) = body {
                    let wrapped = crate::bundle::wrap_module(&module_key, &body, false);
                    line += wrapped.matches('\n').count();
                    chunk_content.push_str(&wrapped);
                    continue;
                }
            }
            if cached.is_css {
                // CSS Modules (BUGS-2026-12-17 pledgepack #23): emit the
                // scoped CSS and a module exporting the class map, like the
                // dev server does; plain CSS stays a no-op module.
                let (css, body) = match cached.css_modules.as_deref() {
                    Some(map) => (
                        std::borrow::Cow::Owned(crate::transform::scope_css_module_classes(
                            &cached.code,
                            map,
                        )),
                        crate::transform::css_module_js_body(map),
                    ),
                    None => (
                        std::borrow::Cow::Borrowed(cached.code.as_str()),
                        String::new(),
                    ),
                };
                styles.push((
                    module_id,
                    self.place_css_urls(&css, &module.path, assets_to, &mut assets)?,
                ));
                // Register a module so a lowered `import "./x.css"`
                // (now `__pp.req("key")`) resolves instead of throwing.
                let wrapped = crate::bundle::wrap_module(&module_key, &body, false);
                line += wrapped.matches('\n').count();
                chunk_content.push_str(&wrapped);
            } else {
                // An external per-module map is replaced by one merged
                // chunk map, so the module's own trailing
                // `sourceMappingURL` comment must go.
                let code = if cached.source_map.is_some() {
                    strip_source_mapping_url(&cached.code)
                } else {
                    cached.code.as_str()
                };
                // Goal 61: a folded module's code is part of its root's
                // record; only its extracted CSS is still collected here.
                let folded = hoist.folded.contains(&module_id);
                let combined = hoist.roots.get(&module_id);
                let code = match combined {
                    Some((c, _)) => c.code.as_str(),
                    None => code,
                };

                // Resolve each specifier this module references to its
                // runtime module key (or leave external specifiers raw).
                let importer = module.path.clone();
                let mut resolve = |spec: &str| -> crate::bundle::SpecResolution {
                    let decoded = crate::hoist::decode_spec(spec);
                    let res = match decoded {
                        Some(r) => r,
                        None => match self.resolve_memo(res_memo, spec, &importer, runner) {
                            Ok(Resolution::File(p)) => self
                                .path_to_id
                                .get(&p)
                                .and_then(|id| module_keys.get(id))
                                .map(|k| crate::bundle::SpecResolution::Module(k.clone()))
                                .unwrap_or_else(|| {
                                    crate::bundle::SpecResolution::External(spec.to_string())
                                }),
                            _ => crate::bundle::SpecResolution::External(spec.to_string()),
                        },
                    };
                    if let crate::bundle::SpecResolution::External(s) = &res
                        && let Some(name) = crate::runtime_helpers::helper_name(s)
                    {
                        helpers.insert(name.to_string());
                    }
                    res
                };
                // Dynamic `import()` targets in any static (already-loaded)
                // chunk resolve locally; targets in async chunks go through
                // `__pp.dyn` + the manifest.
                let mut is_static_target = |_: &str, res: &crate::bundle::SpecResolution| match res
                {
                    crate::bundle::SpecResolution::Module(_) if always_dyn => false,
                    crate::bundle::SpecResolution::Module(k) => id_by_key
                        .get(k)
                        .and_then(|id| chunk_of.get(id))
                        .is_none_or(|i| !chunks[*i].is_async),
                    _ => true,
                };
                // Statement-level export DCE: when the optimizer supplied
                // demand data, drop provably-unused exports. Opaque modules
                // (star imports, dynamic targets, unmatched edges) and every
                // non-optimizer path get `None` — keep all exports.
                let keep = chunk
                    .export_demand
                    .as_ref()
                    .and_then(|d| d.keep_set(module_id));
                let meta_env = crate::bundle::meta_env_object(
                    self.config.mode == crate::config::BuildMode::Production,
                    &self.config.base_path(),
                );
                let lower_opts = crate::bundle::LowerOptions {
                    node_interop: self.node_esm(&module.path),
                    async_keys: Some(&async_keys),
                    common_js: Some(&common_js),
                    meta_env: Some(&meta_env),
                };
                if !folded {
                    let p_lower = crate::profile::phase("chunk_lower");
                    let lowered = crate::bundle::lower_module_with(
                        code,
                        &mut resolve,
                        &mut is_static_target,
                        keep.as_ref(),
                        &lower_opts,
                    );
                    let wrapped = crate::bundle::wrap_module(
                        &module_key,
                        &lowered.body,
                        lowered.has_top_level_await,
                    );
                    drop(p_lower);
                    let _p_maps = crate::profile::phase("chunk_maps");

                    // The section offset is the line of the module's first
                    // *body* line — the `__pp.def(` wrapper occupies `line`.
                    // Goal 132: the map describes `code`; lowering moved it.
                    if let Some((c, ids)) = combined {
                        let caches: Vec<_> = ids
                            .iter()
                            .map(|id| {
                                self.modules
                                    .get(id)
                                    .and_then(|m| Some((m, self.cached_for(m)?)))
                            })
                            .collect();
                        let maps: Vec<Option<(String, &str)>> = caches
                            .iter()
                            .map(|e| {
                                let (m, c) = e.as_ref()?;
                                let map = self.effective_source_map(m, c)?;
                                Some((map, strip_source_mapping_url(&c.code)))
                            })
                            .collect();
                        for (l, m) in crate::hoist::segment_maps(c, &lowered, &maps) {
                            map_sections.push((line + 1 + l, m));
                        }
                    } else if let Some(m) = self.effective_source_map(module, &cached) {
                        let m = crate::bundle::remap_source_map(&m, code, &lowered).unwrap_or(m);
                        map_sections.push((line + 1, m));
                    }
                    line += wrapped.matches('\n').count();
                    chunk_content.push_str(&wrapped);
                }
                // Extract CSS from JS modules
                if let Some(ref extracted_css) = cached.extracted_css {
                    styles.push((
                        module_id,
                        self.place_css_urls(extracted_css, &module.path, assets_to, &mut assets)?,
                    ));
                }
            }
        }

        for name in crate::runtime_helpers::closure(helpers.iter().map(String::as_str)) {
            if let Some(body) = crate::runtime_helpers::module_body(name) {
                let key = crate::runtime_helpers::module_key(name);
                chunk_content.push_str(&crate::bundle::wrap_module(&key, &body, false));
            }
        }

        // Tree-shaken modules: register empty factories so importers'
        // `__pp.req` calls resolve to `{}` instead of throwing. Stubs are
        // only emitted for modules proven side-effect-free, so skipping
        // the real body is unobservable, except for what it imports.
        let effects = chunk.export_demand.as_ref().map(|d| &d.effects);
        // In the order written: the optimizer cannot place an alias.
        let place = |stub: &ModuleId, id: &ModuleId| {
            let imports = self.module_graph.modules.get(stub)?;
            imports.dependencies.iter().position(|d| d == id)
        };
        for &stub_id in &chunk.stubbed {
            let Some(key) = module_keys.get(&stub_id) else {
                continue;
            };
            let mut run: Vec<ModuleId> = effects
                .and_then(|e| e.get(&stub_id))
                .cloned()
                .unwrap_or_default();
            run.sort_by_key(|id| place(&stub_id, id).unwrap_or(usize::MAX));
            let runs: String = run
                .iter()
                .filter_map(|id| module_keys.get(id))
                .map(|k| format!("import {};\n", crate::bundle::js_str_pub(k)))
                .collect();
            if runs.is_empty() {
                chunk_content.push_str(&crate::bundle::wrap_module(key, "", false));
                continue;
            }
            let lowered = crate::bundle::lower_module_with(
                &runs,
                &mut |k: &str| crate::bundle::SpecResolution::Module(k.to_string()),
                &mut |_: &str, _: &crate::bundle::SpecResolution| true,
                None,
                &crate::bundle::LowerOptions {
                    node_interop: false,
                    async_keys: Some(&async_keys),
                    common_js: Some(&common_js),
                    meta_env: None,
                },
            );
            chunk_content.push_str(&crate::bundle::wrap_module(
                key,
                &lowered.body,
                lowered.has_top_level_await,
            ));
        }

        // Entry chunks bootstrap their entry modules once everything is
        // registered.
        if chunk.is_entry {
            for id in &self.entry_module_ids {
                if chunk.modules.contains(id)
                    && let Some(key) = module_keys.get(id)
                {
                    chunk_content
                        .push_str(&format!("__pp.req({});\n", crate::bundle::js_str_pub(key)));
                }
            }
        }

        // Of two rules that match alike the later one wins, so stylesheets
        // follow each other as their imports run, however the chunk's modules
        // were collected.
        if styles.len() > 1 {
            let order = self.module_graph.evaluation_order(&self.entry_ids());
            styles.sort_by_key(|(id, _)| (order.get(id).copied().unwrap_or(usize::MAX), *id));
        }
        let mut chunk_css = String::new();
        for (_, css) in &styles {
            chunk_css.push_str(css);
            chunk_css.push('\n');
        }

        Ok(RenderedChunk {
            content: chunk_content,
            css: crate::css_urls::hoist_imports(&chunk_css).into_owned(),
            css_modules: styles.iter().map(|(id, _)| *id).collect(),
            map_sections,
            assets,
        })
    }

    /// [`emit_with_chunks`](Self::emit_with_chunks) with plugin hooks.
    ///
    /// `renderChunk(code, "<chunk-id>.js", "entry" | "chunk")` runs on each
    /// chunk's concatenated code and `transformIndexHtml(html, "index.html")`
    /// on the generated page — both *before* content hashing / writing, so
    /// the hashes in file names and in the HTML reflect the final content.
    /// A plugin error aborts the emit with the plugin name and file.
    ///
    /// The chunk source map is a merged (indexed, `sections`) map of the
    /// per-module maps. If `renderChunk` changes the code the merged map no
    /// longer applies: the plugin's own map is used when it returns one,
    /// otherwise no map is written for that chunk.
    pub fn emit_with_chunks_hooks(
        &self,
        chunks: &[EmitChunk],
        hooks: Option<&dyn PluginHooks>,
    ) -> Result<()> {
        if chunks.is_empty() {
            // Synthesize a single entry chunk containing every module — the
            // wrapped emit produces runnable output for any chunk layout.
            let modules: Vec<ModuleId> = self.modules_sorted().iter().map(|m| m.id).collect();
            return self.emit_with_chunks_hooks(
                &[EmitChunk {
                    id: "entry-0".to_string(),
                    modules,
                    is_entry: true,
                    is_async: false,
                    stubbed: Vec::new(),
                    export_demand: None,
                }],
                hooks,
            );
        }
        let runner = hooks.map(HookRunner::new);
        let runner = runner.as_ref();

        let out_dir = &self.config.out_dir;
        // Safety check: never delete the project root or source directories
        if out_dir == &self.config.root {
            anyhow::bail!("Output directory cannot be the same as project root");
        }
        // Acquire the output lock BEFORE wiping out_dir — two concurrent
        // builds writing to the same directory would corrupt each other.
        ensure_safe_out_dir(out_dir, &self.config)?;
        let _output_lock = OutputLock::acquire(out_dir, &self.config.cache.dir)?;
        if out_dir.exists() {
            let canonical = out_dir.canonicalize().unwrap_or(out_dir.to_path_buf());
            if canonical.parent().is_none() {
                anyhow::bail!(
                    "Refusing to delete unsafe output directory: {}",
                    crate::display_path(&canonical)
                );
            }
            std::fs::remove_dir_all(out_dir)?;
        }
        std::fs::create_dir_all(out_dir)?;
        // First, so what the build writes wins over a file of the same name.
        if self.targets_browser() {
            let copied = crate::asset_emit::copy_public_dir(&self.config, out_dir)?;
            if copied > 0 {
                info!(
                    "Copied {copied} files from {}/",
                    self.config.dev_server.public_dir
                );
            }
        }
        let assets_to = Assets::Folder {
            dir: out_dir.join("assets"),
            url: self.config.asset_url("assets/"),
        };

        let mut css_files: Vec<String> = Vec::new();
        let mut css_modules: HashMap<String, Vec<ModuleId>> = HashMap::new();
        let mut js_files: Vec<String> = Vec::new();
        let mut async_chunks: Vec<String> = Vec::new();
        let mut manifest_entries: std::collections::BTreeMap<String, ManifestEntry> =
            std::collections::BTreeMap::new();
        let mut entry_chunks: Vec<(String, String)> = Vec::new();
        // stylesheet → the entry chunk it belongs to
        let mut entry_css: HashMap<String, String> = HashMap::new();

        // Determine entry modules from config or auto-discovered entries
        let entries: Vec<String> = if !self.auto_entries.is_empty() {
            self.auto_entries.clone()
        } else {
            self.config.entry.clone()
        };

        // Module keys are the runtime identity of each module — project-
        // relative paths when possible so output stays readable/debuggable.
        let module_keys: HashMap<ModuleId, String> = self
            .modules
            .iter()
            .map(|(id, m)| (*id, self.module_key(&m.path)))
            .collect();
        let id_by_key: HashMap<String, ModuleId> =
            module_keys.iter().map(|(id, k)| (k.clone(), *id)).collect();
        // module id → index of the chunk it was emitted in (for `import()`)
        let mut chunk_of: HashMap<ModuleId, usize> = HashMap::new();
        for (i, c) in chunks.iter().enumerate() {
            for m in &c.modules {
                chunk_of.insert(*m, i);
            }
        }
        let mut res_memo: HashMap<(String, PathBuf), Resolution> = HashMap::new();
        // module key → async chunk file, written to __pp_manifest.js
        let mut manifest_map: Vec<(String, Vec<String>)> = Vec::new();
        // non-entry, non-async chunk files — emitted as <script> tags
        let mut static_chunk_files: Vec<String> = Vec::new();

        // Goal 129: the class names any page could use — every token of the
        // build's JavaScript and HTML — for opt-in unused-selector removal.
        let used_classes: Option<std::collections::HashSet<String>> =
            self.config.css.remove_unused_selectors.then(|| {
                let mut used = std::collections::HashSet::new();
                for m in self.modules.values() {
                    if let Some(c) = self.cached_for(m)
                        && !c.is_css
                    {
                        crate::css_advanced::class_tokens(&c.code, &mut used);
                    }
                }
                for e in std::fs::read_dir(&self.config.root)
                    .into_iter()
                    .flatten()
                    .flatten()
                {
                    if e.path().extension().is_some_and(|x| x == "html")
                        && let Ok(h) = std::fs::read_to_string(e.path())
                    {
                        crate::css_advanced::class_tokens(&h, &mut used);
                    }
                }
                used
            });

        // Render the chunks in parallel (ROADMAP-2 goal 152: this loop was
        // most of a many-entry build and ran on one core). Rendering is a
        // pure function of the chunk; the resolution memo is only a cache,
        // so each worker keeps its own. Plugin hooks may not be thread-safe:
        // with hooks, chunks render one at a time below, as before.
        let _p_render = crate::profile::phase("emit_render");
        let mut prerendered: Vec<Option<Result<RenderedChunk>>> =
            if runner.is_none() && chunks.len() > 1 {
                use rayon::prelude::*;
                let pool = build_transform_pool(crate::advanced::determine_parallelism(
                    self.config.build.parallel,
                ))?;
                pool.install(|| {
                    chunks
                        .par_iter()
                        .map(|c| {
                            let mut memo = HashMap::new();
                            Some(self.render_chunk(
                                c,
                                &module_keys,
                                &id_by_key,
                                &chunk_of,
                                chunks,
                                &mut memo,
                                None,
                                &assets_to,
                            ))
                        })
                        .collect()
                })
            } else {
                chunks.iter().map(|_| None).collect()
            };
        let mut rendered_all: Vec<RenderedChunk> = Vec::with_capacity(chunks.len());
        for (ci, chunk) in chunks.iter().enumerate() {
            rendered_all.push(match prerendered[ci].take() {
                Some(r) => r?,
                None => self.render_chunk(
                    chunk,
                    &module_keys,
                    &id_by_key,
                    &chunk_of,
                    chunks,
                    &mut res_memo,
                    runner,
                    &assets_to,
                )?,
            });
        }
        drop(_p_render);
        let _p_write = crate::profile::phase("emit_write");
        let p_trim = crate::profile::phase("write_trim");
        // Every chunk carries the runtime and whichever loads first installs
        // it, so it keeps the helpers any chunk of the build calls. Same line
        // count as the full runtime: source maps do not move.
        trim_runtime(rendered_all.iter_mut().map(|r| &mut r.content));
        // A stub no chunk names any more (its importers were folded and
        // dropped the import) needs no record. Stubs follow every module's
        // code, so taking one out moves no source-map line.
        for (ci, chunk) in chunks.iter().enumerate() {
            for &stub_id in &chunk.stubbed {
                let Some(key) = module_keys.get(&stub_id) else {
                    continue;
                };
                let def = crate::bundle::wrap_module(key, "", false);
                let lit = crate::bundle::js_str_pub(key);
                let named = rendered_all.iter().any(|r| {
                    r.content.matches(lit.as_str()).count() > usize::from(r.content.contains(&def))
                });
                if !named && let Some(at) = rendered_all[ci].content.find(&def) {
                    rendered_all[ci]
                        .content
                        .replace_range(at..at + def.len(), "");
                }
            }
        }

        drop(p_trim);
        // Emit each chunk as a single file of `__pp.def`-wrapped modules.
        let mut async_files: HashMap<usize, String> = HashMap::new();
        for (chunk_index, (chunk, rendered)) in chunks.iter().zip(rendered_all).enumerate() {
            let mut chunk_content = rendered.content;
            // Goal 129: repeated rules (a stylesheet `@import`ed by several
            // modules of the chunk) ship once; unused selectors only when
            // `css.removeUnusedSelectors` is on.
            let mut chunk_css = crate::css_advanced::dedupe_css_rules(&rendered.css);
            if let Some(used) = &used_classes {
                chunk_css = crate::css_advanced::remove_unused_selectors(&chunk_css, used);
            }
            let has_css = !chunk_css.is_empty();
            let map_sections = rendered.map_sections;

            // Chunk ids come from the optimizer / user config (`manual_chunks`
            // names); never let one escape the output directory or produce an
            // invalid file name.
            let safe_id = sanitize_chunk_id(&chunk.id);

            // renderChunk runs BEFORE hashing so the hash reflects final code.
            let mut plugin_map: Option<String> = None;
            let mut code_rendered = false;
            if let Some(r) = runner {
                let chunk_type = if chunk.is_entry { "entry" } else { "chunk" };
                if let Some(res) =
                    r.render_chunk(&chunk_content, &format!("{safe_id}.js"), chunk_type)?
                {
                    chunk_content = res.code;
                    plugin_map = res.map;
                    code_rendered = true;
                }
            }

            // Compute content hash for the chunk filename
            let hash = blake3::hash(chunk_content.as_bytes());
            let hash_hex = &hash.to_hex()[..8];
            let chunk_filename = format!("{}.{}.js", safe_id, hash_hex);
            let chunk_path = out_dir.join(&chunk_filename);
            let chunk_rel = crate::normalize_path_str(&chunk_filename);

            // Create parent directories
            if let Some(parent) = chunk_path.parent() {
                std::fs::create_dir_all(parent)?;
            }

            // Written before its map is put together: the file system, and
            // what checks new files on this computer, are the slower part.
            let hidden_map = self.config.build.source_map_mode == "hidden";
            let write_code = |has_map: bool| {
                if has_map && !hidden_map {
                    write_output_file(
                        &chunk_path,
                        &format!("{chunk_content}//# sourceMappingURL={chunk_filename}.map\n"),
                    )
                } else {
                    write_output_file(&chunk_path, &chunk_content)
                }
            };
            let map_expected = if code_rendered {
                plugin_map.is_some()
            } else {
                !map_sections.is_empty()
            };
            write_code(map_expected)?;
            open_ahead(&chunk_path);

            // Relative `sources`: no local paths in shipped maps, and the
            // same map in every checkout (goal 118 for the classic path).
            // `hidden` writes the map (for an error tracker) but leaves out the
            // `sourceMappingURL` comment, so browsers never fetch it.
            let map_dir = chunk_path.parent().unwrap_or(&self.config.out_dir);
            let chunk_map = if code_rendered {
                plugin_map.map(|m| relative_map_sources(&m, map_dir))
            } else {
                let _p = crate::profile::phase("write_maps");
                self.on_every_core(|| {
                    merge_chunk_source_maps(&chunk_filename, &map_sections, Some(map_dir))
                })
            };
            let write_map = chunk_map.is_some();

            // None of its modules' maps could be used.
            if write_map != map_expected {
                write_code(write_map)?;
            }
            tracing::info!(
                "Emitted chunk: {} ({} modules)",
                crate::display_path(&chunk_path),
                chunk.modules.len()
            );

            if write_map && let Some(ref map) = chunk_map {
                let map_path = out_dir.join(format!("{chunk_filename}.map"));
                std::fs::write(&map_path, map)?;
                open_ahead(&map_path);
            }

            // Write extracted CSS as a separate file if any
            if has_css && !chunk_css.is_empty() {
                let css_hash = blake3::hash(chunk_css.as_bytes());
                let css_hash_hex = &css_hash.to_hex()[..8];
                let css_filename = format!("{}.{}.css", safe_id, css_hash_hex);
                let css_path = out_dir.join(&css_filename);
                let css_rel = crate::normalize_path_str(&css_filename);
                std::fs::write(&css_path, &chunk_css)?;
                css_files.push(css_rel.clone());
                css_modules.insert(css_rel.clone(), rendered.css_modules);
                if chunk.is_entry {
                    entry_css.insert(css_rel.clone(), chunk.id.clone());
                }
                tracing::info!("Emitted chunk CSS: {}", crate::display_path(&css_path));
            }

            let is_entry = chunk.is_entry;
            let is_async = chunk.is_async;

            if is_async {
                async_chunks.push(chunk_rel.clone());
                async_files.insert(chunk_index, self.config.asset_url(&chunk_rel));
            } else {
                js_files.push(chunk_rel.clone());
                if !is_entry {
                    static_chunk_files.push(chunk_rel.clone());
                }
            }

            if is_entry {
                // Use chunk id as the entry name for HTML script tags
                entry_chunks.push((chunk.id.clone(), chunk_rel.clone()));
            }

            manifest_entries.insert(
                chunk.id.clone(),
                ManifestEntry {
                    file: chunk_rel.clone(),
                    is_entry,
                    is_css: false,
                    is_async,
                    imports: Vec::new(),
                    css: if has_css {
                        css_files.last().cloned()
                    } else {
                        None
                    },
                },
            );
        }

        // Worker bundles: `new Worker(new URL("./x"))` references were
        // rewritten to root-relative `/x.js` URLs by the transform — emit
        // each worker module (plus its full dependency closure, which a
        // separate realm must carry even when shared with the main bundle)
        // as a standalone file at that URL path.
        for &wid in &self.worker_modules {
            let Some(module) = self.modules.get(&wid) else {
                continue;
            };
            let mut members = Vec::new();
            let mut seen = HashSet::new();
            let mut stack = vec![wid];
            while let Some(id) = stack.pop() {
                if !seen.insert(id) || !self.modules.contains_key(&id) {
                    continue;
                }
                members.push(id);
                if let Some(node) = self.module_graph.modules.get(&id) {
                    stack.extend(node.dependencies.iter().copied());
                    stack.extend(node.dynamic_dependencies.iter().copied());
                }
            }
            members.sort_unstable();
            let wchunk = EmitChunk {
                id: format!(
                    "worker-{}",
                    module
                        .path
                        .file_stem()
                        .map(|s| s.to_string_lossy().to_string())
                        .unwrap_or_else(|| wid.to_string())
                ),
                modules: members,
                is_entry: false,
                is_async: false,
                stubbed: Vec::new(),
                export_demand: None,
            };
            // Worker members aren't in `chunks`, so `is_static_target`
            // resolves their imports to `__pp.req` — satisfied by the
            // registrations rendered into this file.
            let rendered = self.render_chunk(
                &wchunk,
                &module_keys,
                &id_by_key,
                &chunk_of,
                chunks,
                &mut res_memo,
                runner,
                &assets_to,
            )?;
            let mut content = rendered.content;
            if let Some(key) = module_keys.get(&wid) {
                content.push_str(&format!("__pp.req({});\n", crate::bundle::js_str_pub(key)));
            }
            trim_runtime(std::iter::once(&mut content));
            // `worker_url` maps `./x.ts` → `/dir/x.js` — mirror that here.
            let rel = self.output_rel_path(&module.path).with_extension("js");
            let wpath = out_dir.join(&rel);
            if let Some(p) = wpath.parent() {
                std::fs::create_dir_all(p)?;
            }
            write_output_file(&wpath, &content)?;
            tracing::info!("Emitted worker bundle: {}", crate::display_path(&wpath));
        }

        // What each `import()` target loads: its chunk, and the lazy chunks
        // that hold what it imports. Asset URLs, so they resolve from any page.
        let mut targets: Vec<ModuleId> = self
            .module_graph
            .modules
            .values()
            .flat_map(|n| n.dynamic_dependencies.iter().copied())
            .collect();
        targets.sort_unstable();
        targets.dedup();
        for id in targets {
            let Some((own, key)) = chunk_of
                .get(&id)
                .and_then(|at| async_files.get(at))
                .zip(module_keys.get(&id))
            else {
                continue;
            };
            let mut files = vec![own.clone()];
            files.extend(
                self.lazy_chunks_needed(id, &chunk_of, chunks)
                    .iter()
                    .filter_map(|at| async_files.get(at).cloned()),
            );
            manifest_map.push((key.clone(), files));
        }

        // The async-chunk manifest wires `__pp.dyn` module keys to hashed
        // files — written after all chunks so every hash is known.
        // Nothing lazy, nothing to look up: no file, and no request for it.
        let has_lazy = !manifest_map.is_empty();
        if has_lazy {
            std::fs::write(
                out_dir.join("__pp_manifest.js"),
                crate::bundle::manifest_code(&manifest_map),
            )?;
        }

        // Generate manifest.json with entry-to-chunk mapping
        let manifest_json = serde_json::to_string_pretty(&manifest_entries)?;
        std::fs::write(out_dir.join("manifest.json"), manifest_json)?;

        // Write i18n translation catalog if enabled
        if self.config.i18n.enabled && self.config.i18n.extract && !self.i18n_catalog.is_empty() {
            let catalog_path = out_dir.join("i18n-catalog.json");
            std::fs::write(&catalog_path, self.i18n_catalog.to_json())?;
            info!(
                "i18n: extracted {} translation keys → {}",
                self.i18n_catalog.len(),
                crate::display_path(&catalog_path)
            );
        }

        // Fonts in `fonts/`: copy them under `assets/` and link their
        // `@font-face` rules (BUGS-2026-12-17 pledgepack #39 — the only
        // font code sat in the unreachable per-module emitter and named
        // files that were never written).
        let mut font_preloads: Vec<String> = Vec::new();
        if self.config.build.font_subsetting {
            let font_config = crate::fonts::FontSubsetConfig::default();
            let fonts =
                crate::fonts::emit_fonts(&self.config.root.join("fonts"), out_dir, &font_config)?;
            if !fonts.is_empty() {
                let font_css = crate::fonts::generate_subset_css(&fonts);
                let name = format!(
                    "fonts.{}.css",
                    &blake3::hash(font_css.as_bytes()).to_hex()[..8]
                );
                std::fs::write(out_dir.join(&name), &font_css)?;
                css_files.push(name);
                for f in fonts.iter().filter(|f| f.preload_tag.is_some()) {
                    let format = crate::fonts::get_font_format(Path::new(&f.path))
                        .unwrap_or(crate::fonts::FontFormat::WOFF2);
                    font_preloads.push(format!(
                        "    {}",
                        crate::fonts::generate_preload_tag(&self.config.asset_url(&f.path), format)
                    ));
                }
            }
        }

        // Every page of the project, with the CSS links and module scripts of
        // its own entries. A project without a page gets a default one.
        let pages = crate::html::pages(&self.config);
        if self.config.html_entry.is_none() {
            for page in crate::html::unbuilt_pages(&self.config) {
                let name = page.trim_end_matches(".html").trim_end_matches("/index");
                tracing::warn!(
                    "{page} is not in the build: only the pages next to index.html and in src/ \
                     are. Move it to {}.html to include it.",
                    name.rsplit('/').next().unwrap_or(name)
                );
            }
        }
        let entries_of = |page: &crate::html::Page| -> HashSet<&str> {
            let paths: HashSet<PathBuf> = page
                .scripts
                .iter()
                .filter_map(|(_, rel)| self.config.root.join(rel).canonicalize().ok())
                .collect();
            chunks
                .iter()
                .filter(|c| c.is_entry)
                .filter(|c| {
                    c.modules
                        .first()
                        .and_then(|m| self.modules.get(m))
                        .and_then(|m| m.path.canonicalize().ok())
                        .is_some_and(|p| paths.contains(&p))
                })
                .map(|c| c.id.as_str())
                .collect()
        };
        let page_entries: Vec<HashSet<&str>> = pages.iter().map(entries_of).collect();
        let (all_entry_chunks, all_css_files) = (entry_chunks, css_files);
        for page_index in 0..pages.len().max(1) {
            let page = pages.get(page_index);
            // The main page also gets the entries no page names.
            let on_page = |chunk: &str| match page_index {
                0 => {
                    page_entries.first().is_some_and(|own| own.contains(chunk))
                        || !page_entries.iter().any(|own| own.contains(chunk))
                }
                i => page_entries[i].contains(chunk),
            };
            let entry_chunks: Vec<&(String, String)> = all_entry_chunks
                .iter()
                .filter(|(id, _)| on_page(id))
                .collect();
            let mut css_files: Vec<&String> = all_css_files
                .iter()
                .filter(|css| entry_css.get(*css).is_none_or(|id| on_page(id)))
                .collect();
            // The styles of packages and those that several parts share are
            // files of their own: each goes where the page first needs it.
            if css_files.len() > 1 {
                let roots: Vec<ModuleId> = chunks
                    .iter()
                    .filter(|c| c.is_entry && on_page(&c.id))
                    .filter_map(|c| c.modules.first().copied())
                    .collect();
                let order = self.module_graph.evaluation_order(&roots);
                css_files.sort_by_key(|css| {
                    let modules = css_modules.get(*css).into_iter().flatten();
                    modules
                        .filter_map(|m| order.get(m))
                        .min()
                        .copied()
                        .unwrap_or(usize::MAX)
                });
            }
            let css_links: String = css_files
                .iter()
                .map(|css| {
                    format!(
                        r#"    <link rel="stylesheet" href="{}" />"#,
                        self.config.asset_url(css)
                    )
                })
                .chain(font_preloads.iter().cloned())
                .collect::<Vec<_>>()
                .join("\n");

            // Module preload directives — strategy-based (#52)
            let module_preloads: String = match self.config.build.preload_strategy.as_str() {
                "manual" => String::new(),
                "eager" => {
                    let mut chunks_to_preload: Vec<&String> = Vec::new();
                    for (_, hashed) in &entry_chunks {
                        chunks_to_preload.push(hashed);
                    }
                    for chunk in &async_chunks {
                        if !chunks_to_preload.contains(&chunk) {
                            chunks_to_preload.push(chunk);
                        }
                    }
                    if self.config.build.module_preload {
                        chunks_to_preload
                            .iter()
                            .map(|chunk| {
                                format!(
                                    r#"    <link rel="modulepreload" href="{}" />"#,
                                    self.config.asset_url(chunk)
                                )
                            })
                            .collect::<Vec<_>>()
                            .join("\n")
                    } else {
                        String::new()
                    }
                }
                _ => {
                    if self.config.build.module_preload {
                        entry_chunks
                            .iter()
                            .map(|(_, hashed)| {
                                format!(
                                    r#"    <link rel="modulepreload" href="{}" />"#,
                                    self.config.asset_url(hashed)
                                )
                            })
                            .collect::<Vec<_>>()
                            .join("\n")
                    } else {
                        String::new()
                    }
                }
            };

            // Build script tags: the __pp manifest + non-entry static chunks load
            // before entry chunks so every `__pp.def` a `__pp.req` might hit is
            // already registered (async chunks load on demand via `__pp.dyn`).
            let mut script_tags = String::new();
            if has_lazy {
                script_tags.push_str(&format!(
                    "    <script src=\"{}\"></script>\n",
                    self.config.asset_url("__pp_manifest.js")
                ));
            }
            for file in &static_chunk_files {
                script_tags.push_str(&format!(
                    "    <script src=\"{}\"></script>\n",
                    self.config.asset_url(file)
                ));
            }
            if entry_chunks.is_empty() {
                if entries.is_empty() {
                    tracing::warn!(
                        "No entry points configured — skipping entry script tag generation"
                    );
                } else {
                    let entry = &entries[0];
                    let entry_js = entry
                        .replace(".tsx", ".js")
                        .replace(".ts", ".js")
                        .replace(".jsx", ".js");
                    let entry_hashed = manifest_entries
                        .values()
                        .find(|m| m.is_entry)
                        .map(|m| m.file.clone())
                        .unwrap_or(entry_js);
                    script_tags.push_str(&format!(
                        r#"    <script type="module" src="{}"></script>"#,
                        self.config.asset_url(&entry_hashed)
                    ));
                }
            } else {
                script_tags.push_str(
                    &entry_chunks
                        .iter()
                        .map(|(_, hashed)| {
                            format!(
                                r#"    <script type="module" src="{}"></script>"#,
                                self.config.asset_url(hashed)
                            )
                        })
                        .collect::<Vec<_>>()
                        .join("\n"),
                );
            }
            let script_tags = script_tags.trim_end().to_string();

            // Use the project's page as template if it exists, otherwise generate default
            let html = if let Some(page) = page {
                if let Ok(template) = std::fs::read_to_string(&page.file) {
                    let template = crate::env::EnvVars::load_shared(
                        &self.config.root,
                        self.config.mode,
                        &self.config.env_prefix,
                    )
                    .fill_html(
                        &template,
                        &self.config.env_prefix,
                        &self.config.base_path(),
                    );
                    // Strip the dev-mode entry `<script src="...">` tag(s) — the
                    // template's index.html references the raw source entry
                    // (e.g. `src="/src/index.tsx"`, transformed on the fly by
                    // the dev server) so it can't be left in a production build:
                    // the built output doesn't serve `/src/*` at all, and even
                    // if it did, unstripped TSX isn't valid browser JS. Without
                    // this, the emitted HTML below both this raw-source tag
                    // (untouched) *and* the new hashed chunk's script tag,
                    // producing a broken page that 404s trying to load the
                    // former.
                    let mut named = entries.clone();
                    let addresses = page.scripts.iter().map(|(src, _)| src.clone());
                    named.extend(addresses.filter(|src| !src.is_empty()));
                    let template = crate::html_files::without_inline_modules(&template);
                    let template = remove_entry_script_tags(&template, &named);
                    // ROADMAP goal 1: a template without <head>/<body> gets them.
                    let template = self.place_html_files(&template, &page.file, &assets_to)?;
                    let mut html = crate::html_doc::normalize_document(&template);

                    if !css_links.is_empty() {
                        html = crate::html_doc::inject_head_end(&html, &css_links);
                    }
                    if !module_preloads.is_empty() {
                        html = crate::html_doc::inject_head_end(&html, &module_preloads);
                    }
                    if !script_tags.is_empty() {
                        html = crate::html_doc::inject_body_end(&html, &script_tags);
                    }
                    html
                } else {
                    Self::generate_default_html(&css_links, &module_preloads, &script_tags)
                }
            } else {
                Self::generate_default_html(&css_links, &module_preloads, &script_tags)
            };

            let output = page.map_or("index.html", |p| p.output.as_str());
            let html = match runner {
                Some(r) => r.transform_index_html(&html, output)?,
                None => html,
            };
            let html_path = out_dir.join(output);
            std::fs::write(&html_path, html)?;
            info!("Generated: {}", crate::display_path(&html_path));
        }

        // Secret scan: emitted output is the last choke point before code
        // reaches a browser. Recognized credential shapes and `.env` values
        // outside `env_prefix` fail the build; entropy-only findings warn.
        if self
            .config
            .security
            .as_ref()
            .map(|s| s.secret_scan)
            .unwrap_or(true)
        {
            let _p = crate::profile::phase("secret_scan");
            self.scan_emitted_for_secrets(out_dir)?;
        }

        // Build output verification (#53)
        if self.config.build.verify_output {
            self.verify_build_output(out_dir, &manifest_entries)?;
        }

        Ok(())
    }

    /// Point the files a page names (icons, images, linked stylesheets) at
    /// their copies in the output. `public/` files keep their address, under
    /// the site's base.
    fn place_html_files(&self, html: &str, page: &Path, assets_to: &Assets) -> Result<String> {
        let mut out = Vec::new();
        let mut failed: Option<anyhow::Error> = None;
        let root = &self.config.root;
        let dir = page.parent().unwrap_or(root);
        let page_name = crate::display_path(page.strip_prefix(root).unwrap_or(page));
        let html = crate::html_files::rewrite(html, |what, target| {
            if let crate::html_files::Ref::Style = what {
                return match self.place_css_urls(target, page, assets_to, &mut out) {
                    Ok(css) => Some(css),
                    Err(e) => {
                        failed.get_or_insert(e);
                        None
                    }
                };
            }
            if !crate::css_urls::is_relative(target)
                && (!target.starts_with('/') || target.starts_with("//"))
            {
                return None;
            }
            let (file, suffix) = crate::css_urls::split_suffix(target);
            let file = crate::html_files::decode_percent(file);
            if target.starts_with('/')
                && crate::asset_emit::public_file(&self.config, &file).is_some()
            {
                return (self.config.base_path() != "/")
                    .then(|| self.config.asset_url(target.trim_start_matches('/')));
            }
            let rel = file.trim_start_matches('/');
            let mut found = if target.starts_with('/') { root } else { dir }.join(rel);
            if !found.is_file() {
                found = root.join(rel);
            }
            if !found.is_file() {
                // `./logo.png` for `public/logo.png` works at the site root.
                if crate::asset_emit::public_file(&self.config, file.trim_start_matches("./"))
                    .is_none()
                    && file.contains('.')
                    && !file.ends_with('/')
                {
                    tracing::warn!("{page_name} names {target}, which does not exist");
                }
                return None;
            }
            if !crate::asset_emit::is_shippable(&found, root) {
                return None;
            }
            let placed = if let crate::html_files::Ref::Stylesheet = what {
                self.place_stylesheet(&found, assets_to, &mut out)
            } else {
                assets_to.js_url(&found, &mut out)
            };
            match placed {
                // `js_url` gives a JavaScript string literal.
                Ok(url) => serde_json::from_str::<String>(&url?)
                    .ok()
                    .map(|u| format!("{u}{suffix}")),
                Err(e) => {
                    failed.get_or_insert(e);
                    None
                }
            }
        });
        match failed {
            Some(e) => Err(e),
            None => Ok(html),
        }
    }

    /// CONTRACT-V3 client emit (ROADMAP-2 goals 101–105, 109): write the
    /// planned chunks as ES modules under `<out>/client/`.
    ///
    /// Each chunk starts with `import "./<dep>.js"` lines for the chunks it
    /// imports, then the v3 runtime prelude and its `__pp.def`
    /// registrations; an entry point's own chunk ends with the bootstrap
    /// `__pp.req(<entry>)`. When the plan has lazy entry points, a lazy-chunk
    /// map (`__pp_lazy.<hash>.js`, module key → `[url, integrity]` list) is
    /// written after the lazy chunks and imported by every policy entry
    /// chunk. Only `<out>/client/` is replaced: the rest of the out dir
    /// (PledgeStack's HTML, policy and generated entries) is left alone.
    pub fn emit_client_v3(
        &self,
        plan: &crate::client_v3::ChunkPlan,
        export_demand: Option<ExportDemand>,
        hooks: Option<&dyn PluginHooks>,
    ) -> Result<ClientEmit> {
        let _phase = crate::profile::phase("emit_client");
        self.emit_v3(plan, export_demand, hooks, false)
    }

    /// CONTRACT-V3 server emit (ROADMAP-2 goal 113): the same chunking as
    /// [`emit_client_v3`](Self::emit_client_v3), written for Node under
    /// `<out>/server/`. Every chunk gets a module-scope `require` from
    /// `createRequire(import.meta.url)` (externals and builtins load through
    /// it); an entry's own chunk is `<name>.js` (no hash) and re-exports the
    /// entry module's exports, so `import("server/route-orders.js")` behaves
    /// like importing the source module.
    pub fn emit_server_v3(
        &self,
        plan: &crate::client_v3::ChunkPlan,
        export_demand: Option<ExportDemand>,
        hooks: Option<&dyn PluginHooks>,
    ) -> Result<ClientEmit> {
        let _phase = crate::profile::phase("emit_server");
        self.emit_v3(plan, export_demand, hooks, true)
    }

    fn emit_v3(
        &self,
        plan: &crate::client_v3::ChunkPlan,
        export_demand: Option<ExportDemand>,
        hooks: Option<&dyn PluginHooks>,
        server: bool,
    ) -> Result<ClientEmit> {
        let runner = hooks.map(HookRunner::new);
        let runner = runner.as_ref();
        let out_dir = &self.config.out_dir;
        if out_dir == &self.config.root {
            anyhow::bail!("Output directory cannot be the same as project root");
        }
        let sub = if server { "server" } else { "client" };
        let client_dir = out_dir.join(sub);
        ensure_safe_out_dir(&client_dir, &self.config)?;
        std::fs::create_dir_all(out_dir)?;
        let _output_lock = OutputLock::acquire(&client_dir, &self.config.cache.dir)?;
        if client_dir.exists() {
            std::fs::remove_dir_all(&client_dir)?;
        }
        std::fs::create_dir_all(&client_dir)?;
        let map_dir = client_dir
            .canonicalize()
            .unwrap_or_else(|_| client_dir.clone());

        let alg = self
            .config
            .security
            .as_ref()
            .map(|s| s.sri_algorithm.clone())
            .unwrap_or_else(|| "sha384".to_string());
        let module_keys: HashMap<ModuleId, String> = self
            .modules
            .iter()
            .map(|(id, m)| (*id, self.module_key(&m.path)))
            .collect();
        let id_by_key: HashMap<String, ModuleId> =
            module_keys.iter().map(|(id, k)| (k.clone(), *id)).collect();
        let emit_chunks: Vec<EmitChunk> = plan
            .chunks
            .iter()
            .map(|c| EmitChunk {
                id: c.name.clone(),
                modules: c.modules.clone(),
                is_entry: false,
                is_async: false,
                stubbed: c.stubbed.clone(),
                export_demand: export_demand.clone(),
            })
            .collect();
        let mut chunk_of: HashMap<ModuleId, usize> = HashMap::new();
        for (i, c) in emit_chunks.iter().enumerate() {
            for m in &c.modules {
                chunk_of.insert(*m, i);
            }
        }
        let mut res_memo: HashMap<(String, PathBuf), Resolution> = HashMap::new();
        let mut files: Vec<String> = Vec::with_capacity(plan.chunks.len());
        // Any `import()` of bundled code needs the loader, even one whose
        // target is another entry (then the plan has no lazy entry point).
        let lazy = plan.has_lazy() || plan.needs_lazy_map.iter().any(|x| *x);
        // Goals 156/157: interop and async helpers only when used.
        let asynchronous = !self
            .async_module_keys(&module_keys, &mut res_memo, None)
            .is_empty();
        let interop = self.modules.values().any(|m| {
            self.cached_for(m).is_some_and(|c| {
                !c.is_css && crate::bundle::needs_interop_helpers(&c.code, self.node_esm(&m.path))
            })
        }) || self
            // `import()` of a CommonJS module gives a namespace too.
            .module_graph
            .modules
            .values()
            .flat_map(|n| &n.dynamic_dependencies)
            .any(|id| self.is_common_js(*id));
        let prelude = crate::bundle::compact_runtime(&crate::bundle::runtime_prelude_v3_with(
            server,
            lazy,
            asynchronous,
            interop,
        ));
        let plan_entries: HashSet<ModuleId> = plan.entry_points.iter().map(|e| e.module).collect();
        let mut result = ClientEmit::default();
        let sri_of = |name: &str| -> Result<String> {
            let bytes = std::fs::read(client_dir.join(name))?;
            Ok(crate::security::generate_sri_hash_with(&bytes, &alg))
        };

        // Fixed lazy-map name (goal 283): content is built after all chunks
        // are emitted so CSS URLs are known. Entry chunks import this fixed
        // name; the file is rewritten once with the complete map.
        if plan.has_lazy() && !server {
            result.lazy_map = Some(format!("{sub}/__pp_lazy.js"));
        }

        for (i, pc) in plan.chunks.iter().enumerate() {
            let policy_entry = pc.owner.filter(|&e| !plan.entry_points[e].lazy);

            let rendered = self.render_chunk_with(
                &emit_chunks[i],
                &module_keys,
                &id_by_key,
                &chunk_of,
                &emit_chunks,
                &mut res_memo,
                runner,
                &prelude,
                true,
                &if server {
                    Assets::Keep
                } else {
                    Assets::BesideChunk(client_dir.clone())
                },
                &plan_entries,
            )?;
            let mut imports: Vec<String> = pc.imports.iter().map(|&d| files[d].clone()).collect();
            if let Some(e) = policy_entry
                && plan.needs_lazy_map.get(e).copied().unwrap_or(true)
                && let Some(m) = &result.lazy_map
            {
                imports.push(m[sub.len() + 1..].to_string());
            }
            let missing = crate::bundle::missing_helpers(&rendered.content, &prelude);
            if !missing.is_empty() {
                anyhow::bail!(
                    "{}: the module runtime lacks what this file calls ({}). This is a bug in pledgepack: please report it.",
                    pc.name,
                    missing.join(", ")
                );
            }
            let bare = self.bare_chunk_imports && !server;
            let mut content = String::new();
            for f in &imports {
                let spec = if bare {
                    format!("{CHUNK_SPECIFIER_PREFIX}{}", chunk_stem(f))
                } else {
                    format!("./{f}")
                };
                content.push_str(&format!("import {};\n", crate::bundle::js_str_pub(&spec)));
            }
            if server {
                content.push_str(SERVER_CHUNK_HEADER);
            }
            let header_lines = content.matches('\n').count();
            if server {
                // Server modules see the chunk's own URL as `import.meta.url`
                // (like other bundlers' ESM output) and `import.meta.env.SSR`.
                content.push_str(&rendered.content.replace(
                    "var __pp_meta={url:typeof location<\"u\"?location.href:\"\",env:{SSR:!1,",
                    "var __pp_meta={url:import.meta.url,env:{SSR:!0,",
                ));
            } else {
                content.push_str(&rendered.content);
            }
            if let Some(e) = policy_entry
                && let Some(key) = module_keys.get(&plan.entry_points[e].module)
            {
                if server {
                    let names = self.export_names(plan.entry_points[e].module);
                    content.push_str(&server_entry_exports(key, &names));
                } else {
                    content.push_str(&format!("__pp.req({});\n", crate::bundle::js_str_pub(key)));
                }
            }

            let mut plugin_map: Option<String> = None;
            let mut code_rendered = false;
            if let Some(r) = runner {
                let chunk_type = if pc.owner.is_some() { "entry" } else { "chunk" };
                if let Some(res) =
                    r.render_chunk(&content, &format!("{}.js", pc.name), chunk_type)?
                {
                    content = res.code;
                    plugin_map = res.map;
                    code_rendered = true;
                }
            }
            let hash = blake3::hash(content.as_bytes());
            let filename = if server && policy_entry.is_some() {
                format!("{}.js", pc.name)
            } else {
                format!("{}.{}.js", pc.name, &hash.to_hex()[..8])
            };
            let sections: Vec<(usize, String)> = rendered
                .map_sections
                .into_iter()
                .map(|(l, m)| (l + header_lines, m))
                .collect();
            // Goal 118: `sources` relative to the map, so maps are the same
            // in every checkout and leak no absolute paths. `hidden` writes
            // the map but no `sourceMappingURL` comment.
            let hidden_map = self.config.build.source_map_mode == "hidden";
            let chunk_map = if code_rendered {
                plugin_map.map(|m| relative_map_sources(&m, &map_dir))
            } else {
                merge_chunk_source_maps(&filename, &sections, Some(&map_dir))
            };
            let write_map = chunk_map.is_some();
            if write_map {
                if hidden_map {
                    write_output_file(&client_dir.join(&filename), &content)?;
                } else {
                    write_output_file(
                        &client_dir.join(&filename),
                        &format!("{content}//# sourceMappingURL={filename}.map\n"),
                    )?;
                }
                if let Some(map) = &chunk_map {
                    std::fs::write(client_dir.join(format!("{filename}.map")), map)?;
                }
            } else {
                write_output_file(&client_dir.join(&filename), &content)?;
            }
            let css = if rendered.css.is_empty() {
                None
            } else {
                let css_name = format!(
                    "{}.{}.css",
                    pc.name,
                    &blake3::hash(rendered.css.as_bytes()).to_hex()[..8]
                );
                std::fs::write(client_dir.join(&css_name), &rendered.css)?;
                Some(format!("{sub}/{css_name}"))
            };
            if self.bare_chunk_imports && !server {
                result.import_map.insert(
                    format!("{CHUNK_SPECIFIER_PREFIX}{}", chunk_stem(&filename)),
                    format!("{sub}/{filename}"),
                );
            }
            result.chunks.push(ClientChunkOut {
                assets: rendered
                    .assets
                    .iter()
                    .map(|a| format!("{sub}/{a}"))
                    .collect(),
                file: format!("{sub}/{filename}"),
                css,
                imports: imports.iter().map(|f| format!("{sub}/{f}")).collect(),
            });
            files.push(filename);
        }

        // Build the complete lazy map with CSS URLs (goal 283) now that all
        // chunks are emitted and their CSS filenames are known.
        if let Some(lazy_map_path) = &result.lazy_map {
            let mut map: Vec<(String, Vec<(Option<String>, Option<String>, Option<String>, Option<String>)>)> = Vec::new();
            for (e, ep) in plan.entry_points.iter().enumerate() {
                if !ep.lazy {
                    continue;
                }
                let Some(key) = module_keys.get(&ep.module) else {
                    continue;
                };
                let own = plan.own_chunk[e];
                let mut list = Vec::new();
                let sub_prefix = format!("{sub}/");
                for c in std::iter::once(own).chain(plan.chunks[own].imports.iter().copied()) {
                    let chunk = &result.chunks[c];
                    let js_rel = &chunk.file[sub_prefix.len()..];
                    let js_sri = sri_of(js_rel).ok();
                    let (css_rel, css_sri) = chunk.css.as_ref().map(|css| {
                        let rel = &css[sub_prefix.len()..];
                        (format!("./{rel}"), sri_of(rel).ok())
                    }).unwrap_or_else(|| (String::new(), None));
                    list.push((
                        Some(format!("./{js_rel}")),
                        js_sri,
                        if css_rel.is_empty() { None } else { Some(css_rel) },
                        css_sri,
                    ));
                }
                map.push((key.clone(), list));
            }
            map.sort();
            let code = crate::bundle::lazy_map_code(&map);
            let lazy_map_path = client_dir.join(lazy_map_path.strip_prefix(&format!("{sub}/")).unwrap_or(lazy_map_path));
            write_output_file(&lazy_map_path, &code)?;
            if self.bare_chunk_imports && !server {
                result.import_map.insert(
                    format!("{CHUNK_SPECIFIER_PREFIX}__pp_lazy"),
                    format!("{sub}/__pp_lazy.js"),
                );
            }
        }

        Ok(result)
    }

    /// ROADMAP goal 12: say where a missing entry came from. With a config
    /// file it is "referenced in <that file>"; without one it is the built-in
    /// default (`src/index.tsx` or an `index.html` script), and the message
    /// says so instead of blaming a config file that does not exist.
    pub fn missing_entry_message(entry: &str, root: &Path) -> String {
        match crate::config::PledgeConfig::find_config_file(root) {
            Some(cfg) => format!(
                "File not found: {entry}\n  It is referenced by `entry` in {}. Create it or fix the path.",
                cfg.file_name()
                    .map(|n| n.to_string_lossy().into_owned())
                    .unwrap_or_default()
            ),
            None => format!(
                "File not found: {entry}\n  No config file was found, so `{entry}` is the default entry \
             (or comes from an index.html <script>). Create it, or add a pledge.json with \
             \"entry\": [\"path/to/entry.tsx\"]."
            ),
        }
    }

    /// Generate a default index.html when the project doesn't have one.
    fn generate_default_html(css_links: &str, module_preloads: &str, script_tags: &str) -> String {
        let mut html =
            String::from("<!DOCTYPE html>\n<html>\n  <head>\n    <meta charset=\"utf-8\" />\n");
        if !css_links.is_empty() {
            html.push_str(css_links);
            html.push('\n');
        }
        if !module_preloads.is_empty() {
            html.push_str(module_preloads);
            html.push('\n');
        }
        html.push_str("  </head>\n  <body>\n    <div id=\"root\"></div>\n");
        if !script_tags.is_empty() {
            html.push_str(script_tags);
            html.push('\n');
        }
        html.push_str("  </body>\n</html>\n");
        html
    }

    /// Emit production build artifacts to the output directory.
    /// Writes each module as a separate file with content hashes and generates index.html + manifest.json.
    /// Supports CSS code splitting, CSS extraction from JS, manual chunks, inline dynamic imports,
    /// module preload directives with configurable strategy (#52), preload/prefetch links,
    /// multi-script entry, build manifest, incremental output diff (#54), and build verification (#53).
    pub fn emit(&self) -> Result<()> {
        self.emit_with_hooks(None)
    }

    /// [`emit`](Self::emit) with plugin hooks: `renderChunk(code, "<rel path>", "module")`
    /// runs on every emitted module file and `transformIndexHtml` on the page,
    /// both before hashing / writing. A module whose code a `renderChunk`
    /// plugin changed gets no source map (the module map no longer applies).
    pub fn emit_with_hooks(&self, hooks: Option<&dyn PluginHooks>) -> Result<()> {
        let _phase = crate::profile::phase("emit");
        // All emit paths funnel through the wrapped-chunk emitter: module
        // bodies are lowered to `__pp.def`/`__pp.req` calls so no raw
        // `import`/`export` specifiers survive into output. (The legacy
        // per-module emit left unresolved specifiers and was removed.)
        let modules: Vec<ModuleId> = self.modules_sorted().iter().map(|m| m.id).collect();
        self.emit_with_chunks_hooks(
            &[EmitChunk {
                id: "entry-0".to_string(),
                modules,
                is_entry: true,
                is_async: false,
                stubbed: Vec::new(),
                export_demand: None,
            }],
            hooks,
        )
    }

    /// Scan emitted client output for embedded secrets.
    ///
    /// Two tiers: recognized credential shapes and `.env` values that fall
    /// outside `env_prefix` are hard failures (the build refuses to ship a
    /// known credential); high-entropy string literals only warn, since
    /// minified payloads and inline data can trip the heuristic.
    /// Scan emitted client output for embedded secrets. `pub` so the CLI can
    /// re-run it after post-build steps that write files *after* `emit` —
    /// `sw.js`, SRI-rewritten `index.html`, the CSP `_headers` file — all of
    /// which previously shipped unverified.
    pub fn scan_emitted_for_secrets(&self, out_dir: &std::path::Path) -> Result<()> {
        let findings = self.secret_findings(out_dir);
        self.report_secret_findings(findings)
    }

    /// Every secret-scan finding in the files under `out_dir` (paths in the
    /// findings are relative to `out_dir`). CONTRACT-V3 PP-SEC-003 turns
    /// these into diagnostics.
    pub fn secret_findings(
        &self,
        out_dir: &std::path::Path,
    ) -> Vec<crate::security::SecretFinding> {
        // Non-prefixed .env values must never appear in client output —
        // collecting them here catches leaks even when some other code path
        // (a plugin, a define, a manual string) smuggled them past
        // `inject_into_code`'s prefix filter.
        let env =
            crate::env::EnvVars::load(&self.config.root, self.config.mode, &self.config.env_prefix);
        // Internal build secrets (signing seeds, the dev token) start with
        // the default `PLEDGE_` prefix but are never public.
        let is_public = |k: &str| {
            !crate::env::is_internal_env(k)
                && self
                    .config
                    .env_prefix
                    .iter()
                    .any(|p| k.starts_with(p.as_str()))
        };
        let mut leaked_env: Vec<(String, String)> = env
            .all()
            .iter()
            .filter(|(k, _)| !is_public(k))
            .map(|(k, v)| (k.clone(), v.clone()))
            .collect();
        // `${VAR}` expansion exfiltration: a prefixed (public) var that
        // expanded from a NON-prefixed variable carries a secret into the
        // bundle under a public name — treat its value as leaked too.
        for (key, sources) in &env.expanded_from {
            if is_public(key)
                && sources.iter().any(|s| !is_public(s))
                && let Some(value) = env.get(key)
            {
                leaked_env.push((
                    format!("{key} (expanded from private env)"),
                    value.to_string(),
                ));
            }
        }

        fn walk(dir: &std::path::Path, out: &mut Vec<std::path::PathBuf>) {
            if let Ok(rd) = std::fs::read_dir(dir) {
                for e in rd.flatten() {
                    let p = e.path();
                    // `is_dir`/`is_file` follow symlinks; a symlinked dir
                    // pointing outside out_dir would make the scan read
                    // arbitrary files. Skip symlinks entirely.
                    let Ok(ft) = e.file_type() else { continue };
                    if ft.is_symlink() {
                        continue;
                    }
                    if ft.is_dir() {
                        walk(&p, out);
                    } else if ft.is_file() && !is_binary_asset(&p) {
                        // Every file except known binary formats: a copied
                        // `.env`, `config`, `.yml` or `.webmanifest` can leak
                        // a secret as easily as a `.js` file.
                        out.push(p);
                    }
                }
            }
        }
        /// Binary formats (case-insensitive extension) not worth scanning.
        fn is_binary_asset(p: &std::path::Path) -> bool {
            let Some(ext) = p.extension().and_then(|x| x.to_str()) else {
                return false;
            };
            matches!(
                ext.to_ascii_lowercase().as_str(),
                "png"
                    | "jpg"
                    | "jpeg"
                    | "gif"
                    | "webp"
                    | "avif"
                    | "ico"
                    | "bmp"
                    | "woff"
                    | "woff2"
                    | "ttf"
                    | "otf"
                    | "eot"
                    | "wasm"
                    | "mp3"
                    | "mp4"
                    | "webm"
                    | "ogg"
                    | "wav"
                    | "pdf"
                    | "zip"
                    | "gz"
                    | "br"
                    | "zst"
            )
        }
        let mut files = Vec::new();
        walk(out_dir, &mut files);

        // Org-specific credential shapes (security.secretPatterns,
        // SECURITY-100 goal 18). Compile once, invalid patterns warn and are
        // skipped — a typo'd regex must not crash the build.
        let extra_patterns: Vec<regex::Regex> = self
            .config
            .security
            .as_ref()
            .map(|s| s.secret_patterns.as_slice())
            .unwrap_or_default()
            .iter()
            .filter_map(|p| match regex::Regex::new(p) {
                Ok(re) => Some(re),
                Err(e) => {
                    tracing::warn!("invalid security.secretPatterns entry '{p}': {e}");
                    None
                }
            })
            .collect();

        // One file per task (ROADMAP-2 goal 152: the serial scan was most
        // of the emit time of a many-entry build). Findings keep file order.
        let scan = |f: &std::path::PathBuf| {
            // Lossy: one Latin-1 byte must not exempt a file from the scan.
            // Files past 10 MiB are not text worth scanning.
            const MAX_SCAN_BYTES: u64 = 10 * 1024 * 1024;
            if std::fs::metadata(f)
                .map(|m| m.len() > MAX_SCAN_BYTES)
                .unwrap_or(true)
            {
                return Vec::new();
            }
            let Ok(bytes) = std::fs::read(f) else {
                return Vec::new();
            };
            let hash = blake3::hash(&bytes);
            if self.clean_output.get(f).is_some_and(|clean| *clean == hash) {
                return Vec::new();
            }
            let content = String::from_utf8_lossy(&bytes);
            let name = f
                .strip_prefix(out_dir)
                .map(crate::normalize_path)
                .unwrap_or_else(|_| f.to_string_lossy().to_string());
            let found = crate::security::scan_code_for_secrets_full(
                &content,
                &name,
                &leaked_env,
                &extra_patterns,
            );
            if found.is_empty() {
                self.clean_output.insert(f.clone(), hash);
            }
            found
        };
        let parallelism = crate::advanced::determine_parallelism(self.config.build.parallel);
        let per_file: Vec<Vec<crate::security::SecretFinding>> =
            match build_transform_pool(parallelism) {
                Ok(pool) if files.len() > 1 => pool.install(|| {
                    use rayon::prelude::*;
                    files.par_iter().map(scan).collect()
                }),
                _ => files.iter().map(scan).collect(),
            };
        per_file.into_iter().flatten().collect()
    }

    fn report_secret_findings(&self, findings: Vec<crate::security::SecretFinding>) -> Result<()> {
        if findings.is_empty() {
            return Ok(());
        }
        let report = crate::security::format_secret_findings(&findings);
        let hard = findings.iter().filter(|f| f.hard).count();
        if hard > 0 {
            tracing::error!(
                "Secret scan found {} credential(s) in emitted output:\n{}",
                hard,
                report
            );
            bail!(
                "Build refused: {} secret(s) detected in client output. Remove the credential, \
                 keep it out of `env_prefix`, or set `security.secretScan: false` to override.",
                hard
            );
        }
        let strict = self.config.is_security_strict();
        if strict {
            // Under the strict preset the entropy tier also fails — a
            // security-marketed preset that warns on "possible secrets" is
            // not a control.
            bail!(
                "Build refused (security preset 'strict'): {} possible secret(s) detected \
                 in client output:\n{}",
                findings.len(),
                report
            );
        }
        tracing::warn!(
            "Secret scan: {} possible secret(s) in emitted output (build continues):\n{}",
            findings.len(),
            report
        );
        Ok(())
    }

    /// Verify build output integrity (#53).
    /// Checks that all manifest entries exist on disk, no broken import references,
    /// and all referenced assets are present in the output directory.
    fn verify_build_output(
        &self,
        out_dir: &std::path::Path,
        manifest_entries: &std::collections::BTreeMap<String, ManifestEntry>,
    ) -> Result<()> {
        tracing::info!("Verifying build output...");

        let mut errors: Vec<String> = Vec::new();
        let mut checked = 0;

        for (original, entry) in manifest_entries {
            let file_path = out_dir.join(&entry.file);

            // Check 1: file exists
            if !file_path.exists() {
                errors.push(format!(
                    "Missing output file: {} (referenced by {})",
                    entry.file, original
                ));
                continue;
            }

            // Check 2: file is not empty
            let metadata = std::fs::metadata(&file_path)?;
            if metadata.len() == 0 {
                errors.push(format!("Empty output file: {}", entry.file));
                continue;
            }

            // Check 3: for JS files, verify import references resolve
            if !entry.is_css
                && !entry.is_async
                && let Ok(content) = std::fs::read_to_string(&file_path)
            {
                for line in content.lines() {
                    let trimmed = line.trim();
                    if (trimmed.starts_with("import ") || trimmed.starts_with("export "))
                        && let Some(from_pos) = trimmed.find(" from \"")
                    {
                        let rest = &trimmed[from_pos + 7..];
                        if let Some(end) = rest.find('"') {
                            let import_path = &rest[..end];
                            if import_path.starts_with("./") || import_path.starts_with("../") {
                                let resolved = file_path
                                    .parent()
                                    .map(|p| {
                                        p.join(
                                            import_path
                                                .replace(".js", "")
                                                .replace(".ts", "")
                                                .replace(".tsx", ""),
                                        )
                                    })
                                    .unwrap_or_default();
                                let found = [".js", ".mjs", ".css", ".json"].iter().any(|ext| {
                                    resolved
                                        .with_extension(ext.trim_start_matches('.'))
                                        .exists()
                                });
                                if !found && !resolved.exists() {
                                    errors.push(format!(
                                                "Broken import in {}: \"{}\" does not resolve to any output file",
                                                entry.file, import_path
                                            ));
                                }
                            }
                        }
                    }
                }
            }

            // Check 4: for CSS files referenced in manifest, verify they exist
            if let Some(ref css) = entry.css {
                let css_path = out_dir.join(css);
                if !css_path.exists() {
                    errors.push(format!(
                        "Missing CSS file: {} (referenced by {})",
                        css, original
                    ));
                }
            }

            checked += 1;
        }

        // Check 5: every emitted .js file must parse, and no specifier may
        // dangle. Internal imports are lowered to `__pp.req("module/key")`
        // calls at emit time, so a surviving `./x` or `/x` specifier in an
        // emitted chunk must resolve to a real output file.
        fn walk_js(dir: &std::path::Path, out: &mut Vec<std::path::PathBuf>) {
            if let Ok(rd) = std::fs::read_dir(dir) {
                for e in rd.flatten() {
                    let p = e.path();
                    if p.is_dir() {
                        walk_js(&p, out);
                    } else if p.extension().is_some_and(|x| x == "js") {
                        out.push(p);
                    }
                }
            }
        }
        let mut js_files = Vec::new();
        walk_js(out_dir, &mut js_files);
        for js in &js_files {
            let Ok(content) = std::fs::read_to_string(js) else {
                continue;
            };
            let name = js
                .strip_prefix(out_dir)
                .map(crate::normalize_path)
                .unwrap_or_else(|_| js.to_string_lossy().to_string());
            for e in crate::bundle::chunk_syntax_errors(&content, &name) {
                errors.push(format!("Unparseable output: {e}"));
            }
            for spec in crate::bundle::scan_unresolved_specifiers(&content) {
                if let Some(rel) = spec.strip_prefix('/') {
                    // Root-relative URL → resolve under out_dir.
                    if !out_dir.join(rel).exists() {
                        errors.push(format!(
                            "Dangling import in {name}: \"{spec}\" does not resolve to an output file"
                        ));
                    }
                } else if spec.starts_with("./") || spec.starts_with("../") {
                    let resolved = js.parent().map(|p| p.join(&spec)).unwrap_or_default();
                    if !resolved.exists() {
                        errors.push(format!(
                            "Dangling import in {name}: \"{spec}\" does not resolve to an output file"
                        ));
                    }
                }
                // Bare specifiers are intentional externals — allowed.
            }
        }

        // Check 6: verify index.html exists
        if !out_dir.join("index.html").exists() {
            errors.push("Missing index.html in output directory".to_string());
        }

        // Check 6: verify manifest.json exists
        if !out_dir.join("manifest.json").exists() {
            errors.push("Missing manifest.json in output directory".to_string());
        }

        if errors.is_empty() {
            tracing::info!(
                "Build verification passed: {} files checked, all OK",
                checked
            );
        } else {
            tracing::error!("Build verification failed with {} error(s):", errors.len());
            for err in &errors {
                tracing::error!("  ✗ {}", err);
            }
            bail!(
                "Build output verification failed: {} error(s)",
                errors.len()
            );
        }

        Ok(())
    }

    /// Emit a single-file bundle — concatenate all modules into one ESM file.
    /// All imports are inlined, no separate chunks.
    pub fn emit_single_file(&self) -> Result<()> {
        self.emit_single_file_hooks(None)
    }

    /// [`emit_single_file`](Self::emit_single_file) with plugin hooks
    /// (`renderChunk(code, "index.js", "entry")`, `transformIndexHtml`).
    pub fn emit_single_file_hooks(&self, hooks: Option<&dyn PluginHooks>) -> Result<()> {
        // Single-file output goes through the wrapped-chunk emitter too —
        // a single entry chunk inlines every module, and `import()` targets
        // resolve locally via `__pp.req` instead of loading a chunk file.
        let modules: Vec<ModuleId> = self.modules_sorted().iter().map(|m| m.id).collect();
        self.emit_with_chunks_hooks(
            &[EmitChunk {
                id: "entry-0".to_string(),
                modules,
                is_entry: true,
                is_async: false,
                stubbed: Vec::new(),
                export_demand: None,
            }],
            hooks,
        )
    }

    /// Collect module code for a single-file bundle: `module_id` and all of
    /// its static dependencies, dependencies first (post-order), each module
    /// once. Iterative so deep import chains cannot overflow the stack, and
    /// cycle-safe via `visited`.
    pub fn collect_module_code(
        &self,
        module_id: ModuleId,
        visited: &mut std::collections::HashSet<ModuleId>,
        bundle: &mut String,
        css_bundle: &mut String,
    ) {
        // (id, children_already_pushed)
        let mut stack: Vec<(ModuleId, bool)> = vec![(module_id, false)];
        while let Some((id, expanded)) = stack.pop() {
            if expanded {
                self.append_module_code(id, bundle, css_bundle);
                continue;
            }
            if !visited.insert(id) {
                continue;
            }
            stack.push((id, true));
            if let Some(node) = self.module_graph.modules.get(&id) {
                // Reverse so the first import is processed (and emitted) first.
                for dep in node.dependencies.iter().rev() {
                    if !visited.contains(dep) {
                        stack.push((*dep, false));
                    }
                }
            }
        }
    }

    fn append_module_code(
        &self,
        module_id: ModuleId,
        bundle: &mut String,
        css_bundle: &mut String,
    ) {
        if let Some(module) = self.modules.get(&module_id) {
            // Add this module's code
            if let Some(cached) = self.cached_for(module) {
                if cached.is_css {
                    // CSS Modules are scoped here too, as in the chunk emitter
                    // (BUGS-2026-12-17 pledgepack #23 follow-up). The class
                    // map needs the module runtime, which a plain
                    // concatenation has no place for.
                    match cached.css_modules.as_deref() {
                        Some(map) => css_bundle.push_str(
                            &crate::transform::scope_css_module_classes(&cached.code, map),
                        ),
                        None => css_bundle.push_str(&cached.code),
                    }
                    css_bundle.push('\n');
                } else {
                    let rel = module
                        .path
                        .strip_prefix(&self.config.root)
                        .unwrap_or(&module.path);
                    bundle.push_str(&format!("// === {} ===\n", crate::display_path(rel)));
                    bundle.push_str(&cached.code);
                    bundle.push('\n');
                }
            }
        }
    }

    /// Invalidate modules that depend on a changed file
    pub fn invalidate(&mut self, changed_path: &PathBuf) -> Vec<ModuleId> {
        if let Some(&id) = self.path_to_id.get(changed_path) {
            let dependents = self
                .graph
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .get_all_dependents(id);

            // Remove from function cache
            if let Some(module) = self.modules.get(&id) {
                self.function_cache.remove(&module_cache_key(
                    module.content_hash,
                    &module.path,
                    self.env_fingerprint,
                ));
            }

            // Also invalidate dependents
            for dep_id in &dependents {
                if let Some(module) = self.modules.get(dep_id) {
                    self.function_cache.remove(&module_cache_key(
                        module.content_hash,
                        &module.path,
                        self.env_fingerprint,
                    ));
                }
            }

            let mut all = vec![id];
            all.extend(dependents);
            all
        } else {
            warn!("Invalidation: module not found: {:?}", changed_path);
            vec![]
        }
    }
}

/// Outcome of resolving an import.
#[derive(Debug, Clone)]
enum Resolution {
    /// A module (a real file, or a virtual id a plugin `load` hook provides).
    File(PathBuf),
    /// Left as-is in the output (plugin `resolveId` returned `external`).
    External,
}

/// Key of the in-memory function cache. It mixes the path and module kind
/// into the content hash: keyed by content alone, two files with identical
/// text at different paths (or `x.ts` vs `x.tsx`, which compile differently)
/// shared one entry — and therefore one output.
/// Everything besides the file itself that a module's transformed output
/// depends on: the compiler, the build mode and target, and the resolved
/// env values (transformed output embeds them). Shared by the build's
/// transform cache and the dev server's persistent cache (goal 136).
pub fn transform_env_fingerprint(config: &PledgeConfig) -> u64 {
    let env = crate::env::EnvVars::load(&config.root, config.mode, &config.env_prefix);
    let mut pairs: Vec<(&String, &String)> = env.all().iter().collect();
    pairs.sort();
    let mut h = blake3::Hasher::new();
    // Transform output also depends on the compiler and the build
    // mode: without these, a dev transform (unminified) or one from
    // an older pledgepack was served from the persistent cache to a
    // production build, so cold and warm builds differed.
    h.update(env!("CARGO_PKG_VERSION").as_bytes());
    h.update(&TRANSFORM_REVISION.to_le_bytes());
    h.update(format!("{:?}", config.mode).as_bytes());
    // A server (Node) build and a client build of the same file, or
    // builds with and without source maps, must not share entries.
    h.update(format!("{:?}|{}", config.target, config.source_maps).as_bytes());
    // Goals 120/128: the syntax target (`build.target`, `engines.node`
    // for server builds, browserslist) decides what is lowered.
    if let Some(t) = crate::transform::effective_js_target(config) {
        h.update(b"|target:");
        h.update(t.as_bytes());
    }
    // tsconfig `jsxImportSource` (`pledgestack/html`) decides every JSX
    // module's runtime import.
    if let Some(jsx) = crate::transform::tsconfig_jsx_import_source(config) {
        h.update(b"|jsx:");
        h.update(jsx.as_bytes());
    }
    let (decorators, metadata) = crate::transform::tsconfig_decorators(config);
    h.update(&[b'|', decorators.into(), metadata.into()]);
    if config.build.strip_legal_comments {
        h.update(b"|legal:none");
    }
    // `optimize.minify: false` turns off compression and mangling.
    if config.optimize.as_ref().and_then(|o| o.minify) == Some(false) {
        h.update(b"|minify:off");
    }
    if config.optimize.as_ref().and_then(|o| o.keep_names) == Some(true) {
        h.update(b"|keep-names");
    }
    // Public `.env` values are folded into the AST (goal 130) and the
    // client/server split decides which reads survive.
    for p in &config.env_prefix {
        h.update(b"|prefix:");
        h.update(p.as_bytes());
    }
    // Template `import()` is accepted or refused per these globs.
    for g in &config.build.dynamic_import_globs {
        h.update(b"|dyn:");
        h.update(g.as_bytes());
    }
    h.update(&[0xfe]);
    for (k, v) in pairs {
        h.update(k.as_bytes());
        h.update(&[0]);
        h.update(v.as_bytes());
        h.update(&[0xff]);
    }
    u64::from_le_bytes(h.finalize().as_bytes()[0..8].try_into().unwrap())
}

pub fn module_cache_key(content_hash: u64, path: &Path, env_fingerprint: u64) -> u64 {
    let mut h = blake3::Hasher::new();
    h.update(&content_hash.to_le_bytes());
    h.update(&env_fingerprint.to_le_bytes());
    h.update(crate::normalize_path(path).as_bytes());
    h.update(&[0]);
    h.update(format!("{:?}", ModuleKind::from_path(path)).as_bytes());
    u64::from_le_bytes(h.finalize().as_bytes()[0..8].try_into().unwrap())
}

/// Modules of a previous build's graph whose cached output can be reused:
/// everything except modules whose content changed and the modules that
/// (transitively) depend on them. Identity is the module *path* — ids are
/// per-build and shift when discovery order changes — so `current` supplies
/// `(path, content_hash)` for modules known in this build. Returns
/// `(path, previous content hash)` pairs.
fn unchanged_prev_modules(
    prev: &SerializableModuleGraph,
    current: &[(PathBuf, u64)],
) -> Vec<(PathBuf, u64)> {
    let prev_by_path: HashMap<&Path, &crate::module_graph::ModuleNode> = prev
        .modules
        .values()
        .map(|n| (n.path.as_path(), n))
        .collect();
    let mut changed: HashSet<ModuleId> = HashSet::new();
    for (path, hash) in current {
        if let Some(node) = prev_by_path.get(path.as_path())
            && node.content_hash != *hash
        {
            changed.insert(node.id);
        }
    }
    let affected = prev.compute_affected(&changed);
    let mut out: Vec<(PathBuf, u64)> = prev
        .modules
        .iter()
        .filter(|(id, _)| !affected.contains(id))
        .map(|(_, n)| (n.path.clone(), n.content_hash))
        .collect();
    out.sort();
    out
}

fn sanitize_path_component(c: &str) -> String {
    c.chars()
        .map(|ch| match ch {
            ':' | '*' | '?' | '"' | '<' | '>' | '|' | '\0' => '_',
            other => other,
        })
        .collect()
}

/// Make a chunk id safe to use as a file-name stem: only `[A-Za-z0-9._-]`
/// survive (path separators, `..`, `:` and friends become `_`), no leading
/// dot, never empty.
pub fn sanitize_chunk_id(id: &str) -> String {
    let mapped: String = id
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.') {
                c
            } else {
                '_'
            }
        })
        .collect();
    // `..` can only survive as dots; neutralise them so an id can never
    // read as a parent-directory reference.
    let mapped = mapped.replace("..", "_");
    let trimmed = mapped.trim_start_matches('.');
    if trimmed.is_empty() {
        "chunk".to_string()
    } else {
        trimmed.to_string()
    }
}

/// The addresses a compiled module gives its own file, as written in its
/// code; with the sibling file when the address is another file's.
fn own_file_literals(file: &Path) -> Vec<(String, Option<PathBuf>)> {
    let own = format!("/{}", crate::normalize_path_str(&file.to_string_lossy()));
    let mut out = vec![(crate::bundle::js_str_pub(&own), None)];
    let stem = file.file_stem().map(|s| s.to_string_lossy().into_owned());
    if let (Some(stem), Some((base, _))) = (stem, own.rsplit_once('.')) {
        for ext in ["simd.wasm", "poster.jpg"] {
            out.push((
                crate::bundle::js_str_pub(&format!("{base}.{ext}")),
                Some(file.with_file_name(format!("{stem}.{ext}"))),
            ));
        }
    }
    out
}

/// Whether `module` stands for a file that must be in the output.
fn names_its_file(module: &ResolvedModule, code: &str, assets_to: &Assets) -> bool {
    if !matches!(module.kind, ModuleKind::Asset | ModuleKind::Wasm) {
        return false;
    }
    match assets_to {
        Assets::Keep => false,
        // CONTRACT-V3: every asset of a client build is a file.
        Assets::BesideChunk(_)
            if module.kind == ModuleKind::Asset
                && crate::module::split_query(&module.path)
                    .is_none_or(|(_, q)| matches!(q.as_str(), "url" | "no-inline")) =>
        {
            true
        }
        _ => own_file_literals(&crate::module::file_of(&module.path))
            .iter()
            .any(|(literal, _)| code.contains(literal)),
    }
}

/// A module body whose default export is the expression `value`.
fn default_export(value: &str) -> String {
    format!(
        "Object.defineProperty(exports,\"__esModule\",{{value:!0}});\nexports.default={value};\n"
    )
}

/// Drop a trailing `//# sourceMappingURL=...` line from module code.
fn strip_source_mapping_url(code: &str) -> &str {
    let trimmed = code.trim_end();
    match trimmed.rfind('\n') {
        Some(nl) if trimmed[nl + 1..].starts_with("//# sourceMappingURL=") => &code[..nl],
        None if trimmed.starts_with("//# sourceMappingURL=") => "",
        _ => code,
    }
}

/// Rewrite absolute `sources` of a source map (also inside `sections`)
/// relative to `map_dir`, with `/` separators (ROADMAP-2 goal 118).
fn relative_map_sources(map: &str, map_dir: &Path) -> String {
    let Ok(mut v) = serde_json::from_str::<serde_json::Value>(map) else {
        return map.to_string();
    };
    let base = crate::normalize_path(map_dir);
    relative_sources_in(&mut v, &base);
    if let Some(sections) = v.get_mut("sections").and_then(|s| s.as_array_mut()) {
        for sec in sections {
            if let Some(m) = sec.get_mut("map") {
                relative_sources_in(m, &base);
            }
        }
    }
    v.to_string()
}

/// Rewrite the absolute `sources` of one source map relative to `base` (a
/// normalized directory path).
fn relative_sources_in(v: &mut serde_json::Value, base: &str) {
    if let Some(list) = v.get_mut("sources").and_then(|s| s.as_array_mut()) {
        for s in list.iter_mut() {
            if let Some(src) = s.as_str()
                && (Path::new(src).is_absolute() || src.starts_with(r"\\?\"))
            {
                *s = serde_json::Value::String(relative_to(base, &crate::normalize_path_str(src)));
            }
        }
    }
}

/// `/`-separated path of `target` relative to the directory `base` (both
/// absolute, `/`-separated). Windows drive letters compare case-insensitively.
fn relative_to(base: &str, target: &str) -> String {
    let b: Vec<&str> = base.split('/').filter(|s| !s.is_empty()).collect();
    let t: Vec<&str> = target.split('/').filter(|s| !s.is_empty()).collect();
    let same = |x: &str, y: &str| {
        if cfg!(windows) {
            x.eq_ignore_ascii_case(y)
        } else {
            x == y
        }
    };
    let common = b.iter().zip(&t).take_while(|(x, y)| same(x, y)).count();
    // Nothing in common is only unbridgeable across Windows drives (or when
    // one path is not absolute). Two absolute unix paths always share `/`:
    // keeping the target absolute leaked `/opt/...` into shipped maps.
    let both_unix_absolute = base.starts_with('/') && target.starts_with('/');
    if common == 0 && !both_unix_absolute {
        return target.to_string(); // different drive: keep as is
    }
    let mut out: Vec<&str> = vec![".."; b.len() - common];
    out.extend(&t[common..]);
    out.join("/")
}

/// Merge per-module source maps into one map for a concatenated chunk.
///
/// `sections` holds `(line, map)` where `line` is the 0-based line of the
/// chunk at which that module's code starts (columns start at 0). The result
/// is a standard *indexed* source map (`sections`), which every consumer
/// (browsers, `source-map`) understands, so no VLQ re-encoding is needed and
/// mappings stay exact. A single map starting at line 0 is returned as a
/// plain map. Unparseable maps are skipped.
///
/// With `map_dir`, each module map's `sources` are made relative to it as it
/// is parsed (what [`relative_map_sources`] does to the merged map, without
/// parsing and printing the merged map a second time). Module maps are parsed
/// in parallel; their order is kept.
fn merge_chunk_source_maps(
    file: &str,
    sections: &[(usize, String)],
    map_dir: Option<&Path>,
) -> Option<String> {
    use rayon::prelude::*;
    let base = map_dir.map(crate::normalize_path);
    let parse = |(line, json): &(usize, String)| {
        let mut v: serde_json::Value = serde_json::from_str(json).ok()?;
        if let Some(base) = &base {
            relative_sources_in(&mut v, base);
        }
        Some((*line, v))
    };
    let mut parsed: Vec<(usize, serde_json::Value)> = if sections.len() > 64 {
        sections.par_iter().filter_map(parse).collect()
    } else {
        sections.iter().filter_map(parse).collect()
    };
    match parsed.len() {
        0 => None,
        1 if parsed[0].0 == 0 => {
            let mut map = parsed.remove(0).1;
            map["file"] = serde_json::Value::String(file.to_string());
            Some(map.to_string())
        }
        _ => {
            // Each section is written on its own, so that uses every core.
            let write = |(line, map): (usize, serde_json::Value)| {
                serde_json::json!({ "offset": { "line": line, "column": 0 }, "map": map })
                    .to_string()
            };
            let sections: Vec<String> = parsed.into_par_iter().map(write).collect();
            let empty = "\"sections\":[]";
            let whole = serde_json::json!({ "version": 3, "file": file, "sections": [] });
            Some(whole.to_string().replacen(
                empty,
                &format!("\"sections\":[{}]", sections.join(",")),
                1,
            ))
        }
    }
}

/// Write output file to disk.
///
/// This previously used `MAP_SHARED` mmap for large files, but that path did
/// not verify that dirty pages were flushed before the mapping was torn down
/// (`munmap` does flush, but a `msync(MS_SYNC)` check was missing and error
/// handling was incomplete). A plain write is used for all sizes, with no
/// per-file `fsync`: build output can always be rebuilt, every other output
/// file (maps, CSS, manifests) was written without one anyway, and on NTFS
/// and CI disks syncing each chunk dominated emit time.
fn write_output_file(path: &std::path::Path, content: &str) -> Result<()> {
    std::fs::write(path, content)?;
    Ok(())
}

/// Opens a file just written, in the background. A virus scanner looks at a
/// new file when it is first opened, and the secret scan opens it soon.
fn open_ahead(path: &Path) {
    let path = path.to_path_buf();
    rayon::spawn(move || drop(std::fs::File::open(path)));
}

/// Extract the module specifier from an import statement
/// e.g., "import React from 'react'" → "react"
/// Refuse to wipe an output directory that would destroy project sources.
///
/// `out_dir == root` is not enough: `outDir: "."`, `".."`, an absolute path to
/// the root spelled differently, or a source folder such as `src` all pass a
/// literal comparison yet get recursively deleted by `emit*`. Only checked
/// when `out_dir` exists (nothing is deleted otherwise), so both sides can be
/// canonicalized consistently.
pub fn ensure_safe_out_dir(out_dir: &Path, config: &PledgeConfig) -> Result<()> {
    let root = &config.root;
    if !out_dir.exists() {
        return Ok(());
    }
    let Ok(out) = out_dir.canonicalize() else {
        return Ok(());
    };
    let root_canon = root.canonicalize().unwrap_or_else(|_| root.to_path_buf());
    if root_canon.starts_with(&out) {
        bail!(
            "Refusing to delete output directory {}: it is the project root or one of its parents",
            crate::display_path(&out)
        );
    }
    for entry in &config.entry {
        if let Ok(e) = root.join(entry).canonicalize()
            && e.starts_with(&out)
        {
            bail!(
                "Refusing to delete output directory {}: it contains the entry point {}",
                crate::display_path(&out),
                entry
            );
        }
    }
    // BUGS-2026-12-17 pledgepack #32: app-router projects have no `entry`,
    // so `outDir: "app"` used to wipe the page sources. Source and static
    // directories are never an output directory (or inside one).
    let mut protected: Vec<String> = ["app", "pages", "src", "src/app", "src/pages", "public"]
        .iter()
        .map(|s| s.to_string())
        .collect();
    protected.extend(config.resolve_app_dir());
    protected.push(config.dev_server.public_dir.clone());
    // Never the repository or the installed dependencies.
    protected.extend([".git".to_string(), "node_modules".to_string()]);
    for dir in protected.iter().filter(|d| !d.is_empty()) {
        if let Ok(p) = root.join(dir).canonicalize()
            && p.starts_with(&out)
        {
            bail!(
                "Refusing to delete output directory {}: it contains the source directory {}",
                crate::display_path(&out),
                dir
            );
        }
    }
    Ok(())
}

/// The generated app-router entry module of a build (BUGS-2026-12-17
/// pledgepack #33). Its link handler only takes over plain left clicks on
/// same-origin links inside `base` (no modifier keys, `target`, `download`
/// or prior `preventDefault`), keeps `?query` and `#hash`, leaves
/// same-page hash links to the browser, and routes on the path with `base`
/// removed.
fn spa_entry_module(base: &str) -> String {
    // The router compares page paths: of a CDN or relative base only a path
    // on this site can be part of them.
    let base = if base.starts_with('/') { base } else { "" };
    let base = base.trim_end_matches('/');
    format!(
        r#"// Auto-generated by Pledge build — do not edit
// Entry module with route rendering and SPA navigation.

import React from "react";
import {{ createRoot }} from "react-dom/client";
import {{ render }} from "./__pledge_router";

var BASE = {base_js};
var root = createRoot(document.getElementById("root"));

function routePath(pathname) {{
  if (!BASE) return pathname;
  if (pathname === BASE) return "/";
  return pathname.indexOf(BASE + "/") === 0 ? pathname.slice(BASE.length) : null;
}}

function renderApp() {{
  var path = routePath(window.location.pathname);
  root.render(render(path === null ? window.location.pathname : path));
}}

renderApp();

window.addEventListener("popstate", renderApp);

document.addEventListener("click", function(e) {{
  if (e.defaultPrevented || e.button !== 0 || e.metaKey || e.ctrlKey || e.shiftKey || e.altKey) return;
  var target = e.target;
  var anchor = target && target.closest && target.closest("a[href]");
  if (!anchor || anchor.hasAttribute("download")) return;
  var t = anchor.getAttribute("target");
  if (t && t !== "_self") return;
  var url = new URL(anchor.href, window.location.href);
  if (url.origin !== window.location.origin || routePath(url.pathname) === null) return;
  if (url.pathname === window.location.pathname && url.search === window.location.search && url.hash) return;
  e.preventDefault();
  window.history.pushState({{}}, "", url.pathname + url.search + url.hash);
  renderApp();
}});
"#,
        base_js = crate::bundle::js_str_pub(base)
    )
}

/// Every missing import found in one level of the graph walk as one error.
fn join_import_errors(mut errors: Vec<anyhow::Error>) -> Option<anyhow::Error> {
    if errors.len() < 2 {
        return errors.pop();
    }
    let n = errors.len();
    let body = errors
        .iter()
        .map(|e| format!("{e:#}"))
        .collect::<Vec<_>>()
        .join("\n\n");
    Some(anyhow::anyhow!(
        "{body}\n\nerror: {n} imports could not be resolved"
    ))
}

/// One error for all failed modules (ROADMAP-2 goal 165): a single failure
/// passes through unchanged; several are listed in path order, each with
/// its own rendered diagnostic, followed by a count.
fn join_module_errors(mut errors: Vec<anyhow::Error>) -> Option<anyhow::Error> {
    match errors.len() {
        0 => None,
        1 => errors.pop(),
        n => {
            let mut rendered: Vec<String> = errors.iter().map(|e| format!("{e:#}")).collect();
            rendered.sort();
            rendered.dedup();
            let body = rendered
                .iter()
                .map(|m| {
                    if m.starts_with("error:") {
                        m.clone()
                    } else {
                        format!("error: {m}")
                    }
                })
                .collect::<Vec<_>>()
                .join("\n\n");
            Some(anyhow::anyhow!(
                "{body}\n\nerror: {n} modules failed to build"
            ))
        }
    }
}

pub(crate) fn extract_module_specifier(source: &str, offset: usize) -> Option<String> {
    // `offset` comes from a byte scan of the raw source; the lossy UTF-8 string
    // can differ in length, so never slice off a char boundary.
    let rest = source.get(offset..)?;
    let before = source.get(..offset)?;
    if !rest.starts_with("import") && !rest.starts_with("export") {
        return None;
    }
    let keyword_len = 6;
    let after = rest[keyword_len..].trim_start();

    // import.meta — a builtin, not a dependency.
    if after.starts_with(".meta") {
        return None;
    }

    let first = after.chars().next()?;
    let dynamic = first == '(';
    if dynamic {
        // `import(x)` only names a dependency when its argument *is* a
        // string. A template with `${…}` (goal 161, expanded by the
        // transform) or any expression has none: scanning on would take
        // the next string literal in the file as the specifier.
        let arg = after[1..].trim_start();
        if let Some(body) = arg.strip_prefix('`') {
            let end = body.find('`')?;
            let spec = &body[..end];
            return (!spec.contains("${")).then(|| spec.to_string());
        }
        if !arg.starts_with('"') && !arg.starts_with('\'') {
            return None;
        }
    }
    if !dynamic {
        // Statement-position check: the match must start a statement. Scanning
        // back, a newline counts as a boundary (ASI); otherwise the previous
        // non-whitespace char must be `;`, `{`, or `}`.
        let mut at_boundary = before.trim().is_empty();
        for ch in before.chars().rev() {
            if ch == '\n' {
                at_boundary = true;
                break;
            }
            if ch.is_whitespace() {
                continue;
            }
            at_boundary = matches!(ch, ';' | '{' | '}');
            break;
        }
        if !at_boundary {
            return None;
        }
    }

    if !dynamic && first != '"' && first != '\'' {
        // Clause form (import {..}/import x/export {..}): require a `from`
        // token before the statement ends. `;` ends the statement; `<`/`>`
        // can't appear in an import/export clause, so they also bound it —
        // this stops the scan from wandering into JSX text.
        let mut has_from = false;
        let mut cur = String::new();
        for ch in after.chars() {
            match ch {
                ';' | '<' | '>' => break,
                // A quote right after `from` is the specifier (`from"x"`);
                // anywhere else it starts a string *value*, so this is a
                // declaration (`export const s = 'a from b'`), not a clause —
                // scanning on would find the word `from` inside the string.
                '\'' | '"' | '`' => {
                    has_from = cur == "from";
                    cur.clear();
                    break;
                }
                // Declarations / calls never appear inside an import/export
                // clause (`export const x = ..`, `export default function from()`).
                '=' | '(' => {
                    cur.clear();
                    break;
                }
                c if c.is_alphanumeric() || c == '_' || c == '$' => cur.push(c),
                _ => {
                    if cur == "from" {
                        has_from = true;
                        break;
                    }
                    cur.clear();
                }
            }
        }
        if cur == "from" {
            has_from = true;
        }
        if !has_from {
            return None;
        }
    }

    let source = after;
    // Find the first string literal (single or double quoted)
    let bytes = source.as_bytes();
    let mut i = 0;

    while i < bytes.len() {
        if bytes[i] == b'\'' || bytes[i] == b'"' {
            let quote = bytes[i];
            let start = i + 1;
            let mut end = start;

            while end < bytes.len() && bytes[end] != quote {
                end += 1;
            }

            if end < bytes.len() {
                return Some(source[start..end].to_string());
            }
        }
        i += 1;

        // Don't scan too far — just look for the first string. A clause
        // form already proved above that the next quote follows `from`, so
        // it scans to that quote however long the clause is (vue's and
        // svelte's `import {…}`/`export {…}` lists run past 200 chars, and
        // their dependency was silently left out of the graph).
        if i > 200 && (dynamic || first == '"' || first == '\'') {
            break;
        }
    }

    None
}

#[cfg(test)]
#[allow(clippy::field_reassign_with_default)]
mod tests {
    use super::*;

    /// BUGS-2026-12-17 pledgepack #31: the output lock is an OS lock — a
    /// second build is refused while the first holds it, an abandoned lock
    /// file (crashed build, any age) is taken over, and the lock is held
    /// for as long as the guard lives.
    #[test]
    fn output_lock_is_an_os_lock() {
        let dir = tempfile::tempdir().unwrap();
        let out = dir.path().join("dist");
        let cache = dir.path().join("cache");
        let first = OutputLock::acquire(&out, &cache).expect("first build locks");
        drop(first);
        // A leftover unlocked file (crashed build, any age) is reusable.
        let leftover: Vec<_> = std::fs::read_dir(cache.join("locks")).unwrap().collect();
        assert_eq!(leftover.len(), 1);
        let first = OutputLock::acquire(&out, &cache).expect("leftover unlocked file is reusable");
        let err = OutputLock::acquire(&out, &cache)
            .err()
            .expect("second build refused");
        assert!(err.to_string().contains("Another build"), "{err}");
        // The same dir spelled another way is the same lock.
        let other = dir.path().join(".").join("dist");
        assert!(OutputLock::acquire(&other, &cache).is_err());
        drop(first);
        let again = OutputLock::acquire(&out, &cache).expect("released on drop");
        drop(again);
    }

    /// `pledge verify` compares PledgeStack's whole `.pledge/` tree: the
    /// locks of its `client`/`server` builds must not land in it.
    #[test]
    fn output_lock_stays_out_of_the_output_tree() {
        let dir = tempfile::tempdir().unwrap();
        let pledge = dir.path().join(".pledge");
        let cache = dir.path().join("node_modules").join(".pledge-cache");
        let client = OutputLock::acquire(&pledge.join("client"), &cache).unwrap();
        let server = OutputLock::acquire(&pledge.join("server"), &cache).unwrap();
        assert_eq!(
            std::fs::read_dir(&pledge).unwrap().count(),
            0,
            "lock files in .pledge/"
        );
        assert_eq!(std::fs::read_dir(cache.join("locks")).unwrap().count(), 2);
        drop((client, server));
    }

    /// BUGS-2026-12-17 pledgepack #32: an app-router project (no `entry`)
    /// never gets its source directories wiped by `outDir`.
    #[test]
    fn out_dir_may_not_be_a_source_dir() {
        let dir = tempfile::tempdir().unwrap();
        for d in ["app", "pages", "src", "public", "dist"] {
            std::fs::create_dir_all(dir.path().join(d)).unwrap();
        }
        let mut cfg = PledgeConfig::default();
        cfg.root = dir.path().to_path_buf();
        cfg.entry.clear();
        for d in ["app", "pages", "src", "public"] {
            let err = ensure_safe_out_dir(&dir.path().join(d), &cfg).unwrap_err();
            assert!(err.to_string().contains("source directory"), "{d}: {err}");
        }
        ensure_safe_out_dir(&dir.path().join("dist"), &cfg).unwrap();
        // A custom appDir is protected too.
        std::fs::create_dir_all(dir.path().join("routes")).unwrap();
        cfg.app_dir = Some("routes".into());
        assert!(ensure_safe_out_dir(&dir.path().join("routes"), &cfg).is_err());
    }

    /// BUGS-2026-12-17 pledgepack #33: the SPA link handler keeps query and
    /// hash, leaves modified / middle clicks, `download` and `target` links
    /// alone, and honours `base`.
    #[test]
    fn spa_link_handler_is_conservative_and_base_aware() {
        let code = spa_entry_module("/my-app/");
        assert!(code.contains(r#"var BASE = "/my-app";"#), "{code}");
        for needle in [
            "e.button !== 0",
            "e.metaKey || e.ctrlKey || e.shiftKey || e.altKey",
            "hasAttribute(\"download\")",
            "t !== \"_self\"",
            "url.pathname + url.search + url.hash",
            "routePath(url.pathname) === null",
        ] {
            assert!(code.contains(needle), "missing {needle}");
        }
        assert!(spa_entry_module("/").contains(r#"var BASE = "";"#));
        let alloc = oxc::allocator::Allocator::default();
        let ret = oxc::parser::Parser::new(&alloc, &code, oxc::span::SourceType::tsx()).parse();
        assert!(!ret.diagnostics.has_errors(), "{code}");
    }

    #[test]
    fn test_extract_module_specifier() {
        assert_eq!(
            extract_module_specifier("import React from 'react'", 0),
            Some("react".to_string())
        );
        assert_eq!(
            extract_module_specifier("import { foo } from \"./bar\"", 0),
            Some("./bar".to_string())
        );
        assert_eq!(
            extract_module_specifier("import('./lazy')", 0),
            Some("./lazy".to_string())
        );
    }

    #[test]
    fn extract_module_specifier_reads_clauses_longer_than_200_chars() {
        // ROADMAP-2 goal 155: vue's runtime-core imports ~30 names from
        // `@vue/reactivity` on one line, svelte re-exports a multi-line
        // list from `./dom/elements/attributes.js`; both were dropped from
        // the graph ("cannot find module" at runtime).
        let names: Vec<String> = (0..40).map(|i| format!("name{i} as alias{i}")).collect();
        let one_line = format!("import {{ {} }} from '@vue/reactivity';", names.join(", "));
        assert!(one_line.len() > 400);
        assert_eq!(
            extract_module_specifier(&one_line, 0),
            Some("@vue/reactivity".to_string())
        );
        let multi = format!(
            "export {{\n\t{}\n}} from './dom/elements/attributes.js';",
            names.join(",\n\t")
        );
        assert_eq!(
            extract_module_specifier(&multi, 0),
            Some("./dom/elements/attributes.js".to_string())
        );
        // A declaration still names no dependency, however long.
        let decl = format!("export const x = {{ {} }}; 'a';", "k: 1, ".repeat(60));
        assert_eq!(extract_module_specifier(&decl, 0), None);
    }

    #[test]
    fn extract_module_specifier_rejects_false_positive_matches() {
        // find_imports is a raw substring scan — `import` inside JSX text or
        // string literals must not produce bogus deps. Regression: a template
        // page containing "import maps" prose extracted `className="card"` as
        // a dependency and failed the whole build.
        let jsx_text =
            "<p>Debug meta tags, import maps, and script injection.</p>\n<div className=\"card\">";
        let off = jsx_text.find("import").unwrap();
        assert_eq!(extract_module_specifier(jsx_text, off), None);

        // `import` inside a string literal — preceding char is identifier text.
        let in_string = "const s = 'auto-generates import maps for bare specifiers.';";
        let off = in_string.find("import").unwrap();
        assert_eq!(extract_module_specifier(in_string, off), None);

        // `export const` has no dependency despite a quoted literal.
        let export_stmt = "export const x = 'value';";
        assert_eq!(extract_module_specifier(export_stmt, 0), None);

        // import.meta is not a dependency.
        assert_eq!(extract_module_specifier("import.meta.env", 0), None);

        // ASI: newline-separated statement is a valid boundary.
        let asi = "const x = 1\nimport y from 'z';";
        let off = asi.find("import").unwrap();
        assert_eq!(extract_module_specifier(asi, off), Some("z".to_string()));

        // Dynamic import mid-expression doesn't need a statement boundary.
        let dyn_import = "const p = import('./lazy');";
        let off = dyn_import.find("import").unwrap();
        assert_eq!(
            extract_module_specifier(dyn_import, off),
            Some("./lazy".to_string())
        );

        // Dynamic import of a template or an expression names no
        // dependency — not the next string literal in the file.
        let tpl = "const m = import(`./l/${lang}.json`); load(\"fr\");";
        assert_eq!(
            extract_module_specifier(tpl, tpl.find("import").unwrap()),
            None
        );
        let expr = "import(name); f('x');";
        assert_eq!(extract_module_specifier(expr, 0), None);
        let plain_tpl = "import(`./x`);";
        assert_eq!(
            extract_module_specifier(plain_tpl, 0).as_deref(),
            Some("./x")
        );

        // Multi-line clause import.
        let multi = "import {\n  a,\n  b,\n} from 'pkg';";
        assert_eq!(extract_module_specifier(multi, 0), Some("pkg".to_string()));
    }

    // Regression test for a real bug found via an end-to-end `pledge build`
    // smoke test (2026-09-15, see PR-100): production
    // HTML generation injected the built, hashed entry chunk's <script> tag
    // but never removed the template's original dev-mode entry <script>
    // (which points at the raw, untransformed source file) — producing a
    // page with two script tags, one of which 404s / fails MIME-type
    // checking in a real browser since production output never serves the
    // raw source tree.
    #[test]
    fn remove_entry_script_tags_strips_the_dev_mode_entry_reference() {
        let template = r#"<!DOCTYPE html>
<html>
<head><title>app</title></head>
<body>
    <div id="root"></div>
    <script type="module" src="/src/index.tsx"></script>
</body>
</html>"#;
        let entries = vec!["src/index.tsx".to_string()];
        let result = remove_entry_script_tags(template, &entries);
        assert!(
            !result.contains("src/index.tsx"),
            "the raw source entry script tag should be fully removed, got:\n{result}"
        );
        assert!(result.contains("<div id=\"root\"></div>"));
    }

    #[test]
    fn remove_entry_script_tags_matches_with_and_without_leading_slash() {
        let template = r#"<body><script type="module" src="src/index.tsx"></script></body>"#;
        let entries = vec!["/src/index.tsx".to_string()];
        let result = remove_entry_script_tags(template, &entries);
        assert!(!result.contains("script"));
    }

    #[test]
    fn remove_entry_script_tags_matches_dot_slash_and_unquoted() {
        let entries = vec!["src/main.ts".to_string()];
        for template in [
            r#"<body><script type="module" src="./src/main.ts"></script></body>"#,
            r#"<body><script type=module src=/src/main.ts></script></body>"#,
        ] {
            let result = remove_entry_script_tags(template, &entries);
            assert!(!result.contains("script"), "{template} -> {result}");
        }
        // A longer unquoted name is a different file.
        let other = r#"<script src=/src/main.ts.bak></script>"#;
        assert!(remove_entry_script_tags(other, &entries).contains("main.ts.bak"));
    }

    #[test]
    fn remove_entry_script_tags_leaves_unrelated_scripts_alone() {
        let template = r#"<body>
    <script type="module" src="/src/index.tsx"></script>
    <script src="/analytics.js"></script>
</body>"#;
        let entries = vec!["src/index.tsx".to_string()];
        let result = remove_entry_script_tags(template, &entries);
        assert!(!result.contains("index.tsx"));
        assert!(
            result.contains("/analytics.js"),
            "unrelated script tags must not be touched, got:\n{result}"
        );
    }

    #[test]
    fn extract_module_specifier_ignores_from_inside_string_values() {
        // The word `from` inside a string literal used to make a plain
        // declaration look like `export ... from '<string>'`.
        let src = "export const greeting = 'hello from plugin';";
        assert_eq!(extract_module_specifier(src, 0), None);
        let src = "export default function from() {}";
        assert_eq!(extract_module_specifier(src, 0), None);
        // Real clauses still work, including a spaceless `from\"x\"`.
        let src = "export { a } from 'x';";
        assert_eq!(extract_module_specifier(src, 0).as_deref(), Some("x"));
        let src = "import a from\"y\";";
        assert_eq!(extract_module_specifier(src, 0).as_deref(), Some("y"));
        let src = "export * from './z';";
        assert_eq!(extract_module_specifier(src, 0).as_deref(), Some("./z"));
    }

    #[test]
    fn extract_module_specifier_does_not_panic_off_char_boundary() {
        // Offsets come from a byte scan of the raw source; after lossy UTF-8
        // conversion they can land inside a multibyte char.
        assert_eq!(extract_module_specifier("é import x from 'y'", 1), None);
        assert_eq!(extract_module_specifier("abc", 99), None);
    }

    /// Only the legacy engine reads git, which looks at the whole repository:
    /// it delayed every build and dev start in a monorepo by seconds.
    #[test]
    fn the_default_engine_does_not_wait_for_git() {
        let dir = tempfile::tempdir().unwrap();
        let git = |args: &[&str]| {
            let out = std::process::Command::new("git")
                .args(["-c", "user.name=t", "-c", "user.email=t@t"])
                .args(["-c", "commit.gpgsign=false"])
                .args(args)
                .current_dir(dir.path())
                .output();
            assert!(out.expect("git available").status.success(), "{args:?}");
        };
        std::fs::write(dir.path().join("a.ts"), "export const a = 1;").unwrap();
        git(&["init", "-q"]);
        git(&["add", "."]);
        git(&["commit", "-q", "-m", "init"]);
        assert!(resolver_engine(dir.path()).git_invalidator.is_none());
    }

    fn resolver_engine(root: &Path) -> BuildEngine {
        let mut cfg = PledgeConfig::default();
        cfg.root = root.to_path_buf();
        cfg.cache.enabled = false;
        BuildEngine::new(Arc::new(cfg))
    }

    fn write(root: &Path, rel: &str, body: &str) {
        let p = root.join(rel);
        std::fs::create_dir_all(p.parent().unwrap()).unwrap();
        std::fs::write(p, body).unwrap();
    }

    #[test]
    fn resolve_relative_import_with_dotted_filename() {
        let tmp = tempfile::tempdir().unwrap();
        // Resolver returns canonical paths — the fixture root must be too.
        let root = &tmp.path().canonicalize().unwrap();
        write(root, "src/main.ts", "");
        write(root, "src/user.service.ts", "export {}");
        let eng = resolver_engine(root);
        let importer = root.join("src/main.ts");
        let got = eng.resolve("./user.service", Some(&importer)).unwrap();
        assert_eq!(got, root.join("src/user.service.ts"));
    }

    #[test]
    fn resolve_js_specifier_maps_to_ts_source() {
        let tmp = tempfile::tempdir().unwrap();
        let root = &tmp.path().canonicalize().unwrap();
        write(root, "src/main.ts", "");
        write(root, "src/util.ts", "export {}");
        let eng = resolver_engine(root);
        let importer = root.join("src/main.ts");
        let got = eng.resolve("./util.js", Some(&importer)).unwrap();
        assert_eq!(got, root.join("src/util.ts"));
    }

    #[test]
    fn resolve_alias_from_resolve_alias_is_relative_to_root() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().canonicalize().unwrap();
        write(&root, "src/components/button.tsx", "export {}");
        let mut cfg = PledgeConfig::default();
        cfg.root = root.to_path_buf();
        cfg.cache.enabled = false;
        cfg.resolve_alias = vec![crate::config::PathAlias {
            from: "@".to_string(),
            to: "./src".to_string(),
        }];
        let eng = BuildEngine::new(Arc::new(cfg));
        let got = eng.resolve("@/components/button", None).unwrap();
        assert_eq!(got, root.join("src/components/button.tsx"));
    }

    #[test]
    fn resolve_exports_prefers_import_over_require_and_handles_nesting() {
        let tmp = tempfile::tempdir().unwrap();
        let root = &tmp.path().canonicalize().unwrap();
        write(
            root,
            "node_modules/dual/package.json",
            r#"{"name":"dual","exports":{".":{"types":"./t.d.ts","require":"./cjs.js","default":"./esm.js"},"./feat/*":{"import":{"types":"./x.d.ts","default":"./lib/*.mjs"}}}}"#,
        );
        write(root, "node_modules/dual/cjs.js", "");
        write(root, "node_modules/dual/esm.js", "");
        write(root, "node_modules/dual/lib/a.mjs", "");
        let eng = resolver_engine(root);
        assert_eq!(
            eng.resolve("dual", None).unwrap(),
            root.join("node_modules/dual/esm.js"),
            "must not pick the `require` condition for an ESM bundle"
        );
        assert_eq!(
            eng.resolve("dual/feat/a", None).unwrap(),
            root.join("node_modules/dual/lib/a.mjs")
        );
    }

    #[test]
    fn emit_refuses_to_wipe_a_source_directory() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().canonicalize().unwrap();
        write(&root, "src/index.tsx", "export {}");
        let mut cfg = PledgeConfig::default();
        cfg.root = root.clone();
        cfg.cache.enabled = false;
        cfg.entry = vec!["src/index.tsx".to_string()];
        cfg.out_dir = root.join("src");
        let eng = BuildEngine::new(Arc::new(cfg));
        assert!(eng.emit().is_err());
        assert!(root.join("src/index.tsx").exists(), "sources were deleted");

        // Root spelled differently from the literal `root` still refused.
        let mut cfg = PledgeConfig::default();
        cfg.root = root.clone();
        cfg.cache.enabled = false;
        cfg.out_dir = root.join("src").join("..");
        let eng = BuildEngine::new(Arc::new(cfg));
        assert!(eng.emit().is_err());
        assert!(root.join("src/index.tsx").exists(), "project was deleted");
    }

    fn cached(code: &str) -> CachedOutput {
        CachedOutput {
            code: code.to_string(),
            source_map: None,
            deps: vec![],
            is_css: false,
            css_modules: None,
            extracted_css: None,
            is_worker: false,
            dynamic_imports: vec![],
        }
    }

    fn engine_with_modules(
        root: &Path,
        out: &Path,
        entry: &str,
        files: &[(PathBuf, &str)],
    ) -> BuildEngine {
        let mut cfg = PledgeConfig::default();
        cfg.root = root.to_path_buf();
        cfg.cache.enabled = false;
        cfg.entry = vec![entry.to_string()];
        cfg.out_dir = out.to_path_buf();
        let mut eng = BuildEngine::new(Arc::new(cfg));
        for (path, code) in files {
            let id = eng
                .add_module_with_source(path.clone(), code.as_bytes().to_vec(), None)
                .unwrap();
            let hash = eng.modules[&id].content_hash;
            eng.function_cache.insert(
                module_cache_key(hash, path, eng.env_fingerprint),
                cached(code),
            );
        }
        eng
    }

    #[test]
    fn collect_module_code_includes_dependencies_first() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().canonicalize().unwrap();
        let (a, b, c) = (root.join("a.ts"), root.join("b.ts"), root.join("c.ts"));
        let mut eng = engine_with_modules(
            &root,
            &root.join("dist"),
            "a.ts",
            &[(a, "A_CODE"), (b, "B_CODE"), (c, "C_CODE")],
        );
        // a -> b -> c, plus a cycle c -> a
        for id in 0..3u32 {
            let m = eng.modules[&id].clone();
            eng.module_graph
                .add_module(id, m.path.clone(), m.kind, m.content_hash);
        }
        eng.module_graph.add_dependency(0, 1);
        eng.module_graph.add_dependency(1, 2);
        eng.module_graph.add_dependency(2, 0);
        let mut visited = HashSet::new();
        let (mut js, mut css) = (String::new(), String::new());
        eng.collect_module_code(0, &mut visited, &mut js, &mut css);
        let (pa, pb, pc) = (
            js.find("A_CODE").expect("entry missing"),
            js.find("B_CODE").expect("dependency b missing"),
            js.find("C_CODE").expect("transitive dependency c missing"),
        );
        assert!(pc < pb && pb < pa, "dependencies must precede dependents");
    }

    /// The concatenating emitter scopes CSS Modules like the chunk emitter
    /// (#23 follow-up): `.btn` is renamed, `.btn-primary` is not touched.
    #[test]
    fn concat_path_scopes_css_modules() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().canonicalize().unwrap();
        let css = root.join("b.module.css");
        let eng = engine_with_modules(
            &root,
            &root.join("dist"),
            "b.module.css",
            &[(css.clone(), ".btn{a:1}.btn-primary{b:2}")],
        );
        let id = eng.path_to_id[&css];
        let m = eng.modules[&id].clone();
        if let Some(mut c) = eng.function_cache.get_mut(&module_cache_key(
            m.content_hash,
            &m.path,
            eng.env_fingerprint,
        )) {
            c.is_css = true;
            c.css_modules = Some(vec![("btn".into(), "btn_x1".into())]);
        }
        let mut visited = HashSet::new();
        let (mut js, mut out_css) = (String::new(), String::new());
        eng.collect_module_code(id, &mut visited, &mut js, &mut out_css);
        assert!(
            out_css.contains(".btn_x1{a:1}.btn-primary{b:2}"),
            "{out_css}"
        );
    }

    #[test]
    fn emit_keeps_external_modules_inside_out_dir_and_matches_entries_on_boundary() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().canonicalize().unwrap().join("proj");
        let ext = tmp.path().canonicalize().unwrap().join("hoisted");
        std::fs::create_dir_all(&root).unwrap();
        std::fs::create_dir_all(&ext).unwrap();
        let out = root.join("dist");
        let eng = engine_with_modules(
            &root,
            &out,
            "index.tsx",
            &[
                (root.join("index.tsx"), "ENTRY"),
                (root.join("my-index.tsx"), "NOT_ENTRY"),
                (ext.join("dep.js"), "EXTERNAL"),
            ],
        );
        eng.emit().unwrap();
        let leaked: Vec<_> = std::fs::read_dir(&ext)
            .unwrap()
            .flatten()
            .map(|e| e.file_name())
            .collect();
        assert!(leaked.is_empty(), "wrote outside out_dir: {leaked:?}");
        let manifest: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(out.join("manifest.json")).unwrap())
                .unwrap();
        // Manifest is keyed by chunk: the synthesized "entry-0" chunk holds
        // every module (entry + the similarly-named non-entry + external).
        let entries: Vec<_> = manifest
            .as_object()
            .unwrap()
            .values()
            .filter(|v| v["is_entry"] == true)
            .collect();
        assert_eq!(entries.len(), 1, "exactly one entry chunk");
    }

    // ─── Plugin hooks wired into the engine ─────────────────────────────

    use crate::plugin_hooks::{
        BuildHook, CodeResult, HtmlResult, HtmlTagSpec, PluginHooks, ResolvedId,
    };
    use std::cell::RefCell;

    /// One fake plugin implementing every per-module hook.
    #[derive(Default)]
    struct TestPlugin {
        log: RefCell<Vec<String>>,
    }

    impl PluginHooks for TestPlugin {
        fn plugin_count(&self) -> usize {
            1
        }
        fn plugin_name(&self, _: usize) -> String {
            "test-plugin".to_string()
        }
        fn supports(&self, _: usize, _: BuildHook) -> bool {
            true
        }
        fn resolve_id(
            &self,
            _: usize,
            source: &str,
            _: Option<&str>,
        ) -> Result<Option<ResolvedId>> {
            self.log.borrow_mut().push(format!("resolve:{source}"));
            Ok(match source {
                "virtual:greeting" => Some(ResolvedId {
                    id: "virtual:greeting".into(),
                    external: false,
                }),
                "cdn-lib" => Some(ResolvedId {
                    id: "cdn-lib".into(),
                    external: true,
                }),
                _ => None,
            })
        }
        fn load(&self, _: usize, id: &str) -> Result<Option<CodeResult>> {
            Ok((id == "virtual:greeting").then(|| CodeResult {
                code: "export const greeting = 'hello from plugin';".into(),
                map: None,
            }))
        }
        fn transform(&self, _: usize, code: &str, id: &str) -> Result<Option<CodeResult>> {
            if code.contains("FAIL_ME") {
                anyhow::bail!("refusing {id}");
            }
            Ok(code.contains("__ANSWER__").then(|| CodeResult {
                code: code.replace("__ANSWER__", "42"),
                map: None,
            }))
        }
        fn render_chunk(
            &self,
            _: usize,
            code: &str,
            file: &str,
            ty: &str,
        ) -> Result<Option<CodeResult>> {
            Ok(Some(CodeResult {
                code: format!("/* banner {file} {ty} */\n{code}"),
                map: None,
            }))
        }
        fn transform_index_html(&self, _: usize, _: &str, _: &str) -> Result<Option<HtmlResult>> {
            Ok(Some(HtmlResult {
                html: None,
                tags: vec![HtmlTagSpec {
                    tag: "meta".into(),
                    attrs: vec![("name".into(), "from-plugin".into())],
                    ..Default::default()
                }],
            }))
        }
    }

    fn hook_project(index_src: &str) -> (tempfile::TempDir, PathBuf, PathBuf) {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().canonicalize().unwrap();
        write(&root, "index.ts", index_src);
        (tmp, root.clone(), root.join("dist"))
    }

    fn hook_engine(root: &Path, out: &Path) -> BuildEngine {
        let mut cfg = PledgeConfig::default();
        cfg.root = root.to_path_buf();
        cfg.cache.enabled = false;
        cfg.source_maps = false;
        cfg.entry = vec!["index.ts".to_string()];
        cfg.out_dir = out.to_path_buf();
        BuildEngine::new(Arc::new(cfg))
    }

    fn one_chunk(eng: &BuildEngine) -> Vec<EmitChunk> {
        let mut ids: Vec<ModuleId> = eng.modules().keys().copied().collect();
        ids.sort_unstable();
        vec![EmitChunk {
            id: "entry-0".into(),
            modules: ids,
            is_entry: true,
            is_async: false,
            stubbed: Vec::new(),
            export_demand: None,
        }]
    }

    #[test]
    fn plugin_hooks_resolve_load_transform_render_and_html_end_to_end() {
        let (_t, root, out) = hook_project(
            "import { greeting } from 'virtual:greeting';\nimport 'cdn-lib';\nexport const n = __ANSWER__;\nconsole.log(greeting);\n",
        );
        let plugin = TestPlugin::default();
        let mut eng = hook_engine(&root, &out);
        eng.build_with_hooks(Some(&plugin)).unwrap();

        // resolveId + load: the virtual module exists with the plugin's code;
        // the external import was not bundled (and did not fail the build).
        let virt = eng
            .modules()
            .values()
            .find(|m| m.path == Path::new("virtual:greeting"))
            .expect("virtual module missing");
        assert!(String::from_utf8_lossy(&virt.source).contains("hello from plugin"));
        assert_eq!(eng.modules().len(), 2, "cdn-lib must stay external");

        // transform: applied to the source before the built-in transform, so
        // both the stored source and the compiled output carry the change.
        let entry = eng
            .modules()
            .values()
            .find(|m| m.path.ends_with("index.ts"))
            .unwrap();
        assert!(String::from_utf8_lossy(&entry.source).contains("= 42"));
        assert!(eng.cached_for(entry).unwrap().code.contains("42"));

        // renderChunk + transformIndexHtml at emit time.
        eng.emit_with_chunks_hooks(&one_chunk(&eng), Some(&plugin))
            .unwrap();
        let js: Vec<_> = std::fs::read_dir(&out)
            .unwrap()
            .flatten()
            .filter(|e| {
                let n = e.file_name().to_string_lossy().to_string();
                n.ends_with(".js") && !n.starts_with("__pp_")
            })
            .collect();
        assert_eq!(js.len(), 1);
        let name = js[0].file_name().to_string_lossy().to_string();
        let content = std::fs::read_to_string(js[0].path()).unwrap();
        assert!(
            content.starts_with("/* banner entry-0.js entry */"),
            "{content}"
        );
        // The hash in the file name reflects the FINAL (rendered) content.
        let hash = &blake3::hash(content.as_bytes()).to_hex()[..8];
        assert_eq!(name, format!("entry-0.{hash}.js"));
        let html = std::fs::read_to_string(out.join("index.html")).unwrap();
        assert!(html.contains("<meta name=\"from-plugin\">"), "{html}");
        assert!(
            html.contains(&name),
            "html must reference the hashed chunk: {html}"
        );
    }

    /// SECURITY-100 goal 33: every plugin-returned id that names a real
    /// path must pass the canonicalize+root check before it can cause a
    /// file read. `resolveId` is the entry point: `plugin_id_to_path`
    /// refuses absolute and traversal ids that escape the project root,
    /// while legitimate ids (inside-root absolute, project-relative,
    /// virtual) keep working.
    #[test]
    fn plugin_resolved_ids_cannot_escape_the_project_root() {
        let (tmp, root, out) = hook_project("export const x = 1;\n");
        let eng = hook_engine(&root, &out);

        // A secret file OUTSIDE the project root.
        let outside = tmp.path().parent().unwrap().join("pledge-secret-e33.txt");
        std::fs::write(&outside, "SECRET").unwrap();
        let outside_abs = outside.canonicalize().unwrap();

        // Absolute path outside root: refused.
        let e = eng
            .plugin_id_to_path(outside_abs.to_str().unwrap())
            .unwrap_err();
        assert!(
            e.to_string().contains("outside the project root"),
            "absolute outside-root id must bail, got: {e}"
        );

        // Traversal to the same file: refused.
        let e = eng
            .plugin_id_to_path("../pledge-secret-e33.txt")
            .unwrap_err();
        assert!(
            e.to_string().contains("outside the project root"),
            "traversal id must bail, got: {e}"
        );

        // Absolute path inside root: accepted (canonicalized).
        let inside = root.join("index.ts");
        let ok = eng.plugin_id_to_path(inside.to_str().unwrap()).unwrap();
        assert_eq!(ok, inside.canonicalize().unwrap());

        // Project-relative existing file: accepted.
        let ok = eng.plugin_id_to_path("index.ts").unwrap();
        assert_eq!(ok, inside.canonicalize().unwrap());

        // Virtual ids (no file behind them): kept verbatim, never a read.
        let ok = eng.plugin_id_to_path("\0virtual:mod").unwrap();
        assert_eq!(ok, std::path::Path::new("\0virtual:mod"));
    }

    #[test]
    fn package_json_imports_specifiers_resolve_for_the_importing_package() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().canonicalize().unwrap();
        write(
            &root,
            "package.json",
            r##"{"name":"app","imports":{
                "#utils/*":"./src/utils/*.ts",
                "#cfg":{"browser":"./src/cfg.browser.ts","default":"./src/cfg.ts"},
                "#dep":"dep-pkg",
                "#gone":"./src/does-not-exist.ts"}}"##,
        );
        write(&root, "src/utils/a.ts", "export const a = 1;\n");
        write(&root, "src/cfg.ts", "export const c = 'default';\n");
        write(&root, "src/cfg.browser.ts", "export const c = 'browser';\n");
        write(&root, "src/main.ts", "import '#utils/a';\nimport '#cfg';\n");
        write(
            &root,
            "node_modules/dep-pkg/package.json",
            r#"{"name":"dep-pkg","main":"./main.js"}"#,
        );
        write(
            &root,
            "node_modules/dep-pkg/main.js",
            "export const d = 1;\n",
        );
        // A nested package WITHOUT `imports`: its scope ends at its own
        // package.json, so it cannot use the parent's map.
        write(&root, "packages/inner/package.json", r#"{"name":"inner"}"#);
        write(&root, "packages/inner/x.ts", "export {};\n");

        let mut cfg = PledgeConfig::default();
        cfg.root = root.clone();
        cfg.cache.enabled = false;
        cfg.entry = vec!["src/main.ts".to_string()];
        cfg.out_dir = root.join("dist");
        cfg.conditions = vec!["browser".to_string()];
        let eng = BuildEngine::new(Arc::new(cfg));
        let importer = root.join("src/main.ts");

        let r = |spec: &str, imp: &Path| eng.resolve(spec, Some(&imp.to_path_buf()));
        assert_eq!(
            r("#utils/a", &importer).unwrap(),
            root.join("src/utils/a.ts")
        );
        // Configured condition ("browser") wins over `default`.
        assert_eq!(
            r("#cfg", &importer).unwrap(),
            root.join("src/cfg.browser.ts")
        );
        // Bare package target.
        assert_eq!(
            r("#dep", &importer).unwrap(),
            root.join("node_modules/dep-pkg/main.js")
        );
        // Mapped-but-missing target and unknown key are clear errors.
        // `{:#}` walks the anyhow chain — the engine wraps resolver errors
        // in "Cannot resolve module: <spec>".
        let e = format!("{:#}", r("#gone", &importer).unwrap_err());
        assert!(e.contains("does not exist"), "{e}");
        let e = format!("{:#}", r("#nope", &importer).unwrap_err());
        assert!(e.contains("not defined"), "{e}");
        // Package scope: the inner package has no `imports`.
        let e = format!(
            "{:#}",
            r("#utils/a", &root.join("packages/inner/x.ts")).unwrap_err()
        );
        assert!(e.contains("no \"imports\" field"), "{e}");
    }

    #[test]
    fn plugin_transform_error_aborts_the_build_naming_plugin_and_file() {
        let (_t, root, out) = hook_project("export const x = 'FAIL_ME';\n");
        let plugin = TestPlugin::default();
        let mut eng = hook_engine(&root, &out);
        let err = eng.build_with_hooks(Some(&plugin)).unwrap_err().to_string();
        assert!(err.contains("test-plugin"), "{err}");
        assert!(err.contains("transform"), "{err}");
        assert!(err.contains("index.ts"), "{err}");
    }

    /// A transform-only plugin that counts invocations, with a configurable
    /// cache fingerprint and optional source map.
    struct CountingPlugin {
        calls: std::cell::Cell<usize>,
        fingerprint: Option<&'static str>,
        with_map: bool,
    }

    impl PluginHooks for CountingPlugin {
        fn plugin_count(&self) -> usize {
            1
        }
        fn plugin_name(&self, _: usize) -> String {
            "counting".to_string()
        }
        fn supports(&self, _: usize, hook: BuildHook) -> bool {
            hook == BuildHook::Transform
        }
        fn transform_fingerprint(&self, _: usize) -> Option<String> {
            self.fingerprint.map(String::from)
        }
        fn resolve_id(&self, _: usize, _: &str, _: Option<&str>) -> Result<Option<ResolvedId>> {
            Ok(None)
        }
        fn load(&self, _: usize, _: &str) -> Result<Option<CodeResult>> {
            Ok(None)
        }
        fn transform(&self, _: usize, code: &str, _: &str) -> Result<Option<CodeResult>> {
            self.calls.set(self.calls.get() + 1);
            Ok(code.contains("__ANSWER__").then(|| CodeResult {
                code: code.replace("__ANSWER__", "42"),
                // One segment: plugin output (0,0) -> original-source.ts (0,0).
                map: self.with_map.then(|| {
                    r#"{"version":3,"sources":["original-source.ts"],"names":[],"mappings":"AAAA"}"#
                        .to_string()
                }),
            }))
        }
        fn render_chunk(&self, _: usize, _: &str, _: &str, _: &str) -> Result<Option<CodeResult>> {
            Ok(None)
        }
        fn transform_index_html(&self, _: usize, _: &str, _: &str) -> Result<Option<HtmlResult>> {
            Ok(None)
        }
    }

    fn cached_hook_engine(root: &Path, out: &Path, cache_dir: &Path) -> BuildEngine {
        let mut cfg = PledgeConfig::default();
        cfg.root = root.to_path_buf();
        cfg.cache.enabled = true;
        cfg.cache.dir = cache_dir.to_path_buf();
        cfg.source_maps = false;
        cfg.entry = vec!["index.ts".to_string()];
        cfg.out_dir = out.to_path_buf();
        BuildEngine::new(Arc::new(cfg))
    }

    #[test]
    fn plugin_transform_results_are_cached_and_keyed_by_plugin_fingerprint() {
        let (_t, root, out) = hook_project("export const n = __ANSWER__;\n");
        let cache = root.join(".cache-plugin-transform");
        let run = |fingerprint: Option<&'static str>| -> (usize, String) {
            let plugin = CountingPlugin {
                calls: std::cell::Cell::new(0),
                fingerprint,
                with_map: false,
            };
            let mut eng = cached_hook_engine(&root, &out, &cache);
            eng.build_with_hooks(Some(&plugin)).unwrap();
            let src = eng
                .modules()
                .values()
                .find(|m| m.path.ends_with("index.ts"))
                .map(|m| String::from_utf8_lossy(&m.source).to_string())
                .unwrap();
            (plugin.calls.get(), src)
        };

        // First build runs the plugin; identical fingerprint + input afterwards
        // is served from the cache, with the same (post-plugin) source.
        let (calls, src) = run(Some("v1"));
        assert_eq!(calls, 1);
        assert!(src.contains("= 42"), "{src}");
        let (calls, src) = run(Some("v1"));
        assert_eq!(
            calls, 0,
            "same plugin identity/version/config must hit the cache"
        );
        assert!(src.contains("= 42"), "{src}");

        // A different plugin version/config fingerprint must NOT reuse it.
        let (calls, _) = run(Some("v2"));
        assert_eq!(calls, 1, "changed fingerprint must re-run the plugin");

        // No fingerprint = opaque/impure plugin: never cached.
        let (calls, _) = run(None);
        assert_eq!(calls, 1);
        let (calls, _) = run(None);
        assert_eq!(calls, 1, "unfingerprinted plugins always run");
    }

    #[test]
    fn plugin_source_map_is_chained_into_the_emitted_map() {
        let (_t, root, out) = hook_project("export const n = __ANSWER__;\n");
        let plugin = CountingPlugin {
            calls: std::cell::Cell::new(0),
            fingerprint: None,
            with_map: true,
        };
        let mut cfg = PledgeConfig::default();
        cfg.root = root.clone();
        cfg.cache.enabled = false;
        cfg.source_maps = true;
        cfg.entry = vec!["index.ts".to_string()];
        cfg.out_dir = out.clone();
        let mut eng = BuildEngine::new(Arc::new(cfg));
        eng.build_with_hooks(Some(&plugin)).unwrap();
        eng.emit_with_hooks(Some(&plugin)).unwrap();

        fn find_maps(dir: &Path, out: &mut Vec<PathBuf>) {
            for e in std::fs::read_dir(dir).unwrap().flatten() {
                let p = e.path();
                if p.is_dir() {
                    find_maps(&p, out);
                } else if p.extension().is_some_and(|x| x == "map") {
                    out.push(p);
                }
            }
        }
        let mut maps = Vec::new();
        find_maps(&out, &mut maps);
        // Chunk emit produces one indexed map per chunk: entry-0.*.js.map.
        let entry_map = maps
            .iter()
            .find(|p| p.to_string_lossy().contains("entry-0"))
            .unwrap_or_else(|| panic!("no source map emitted: {maps:?}"));
        let map: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(entry_map).unwrap()).unwrap();
        // The plugin's map was composed in: the chunk map's single section
        // points at the plugin's ORIGINAL source, not the intermediate output.
        let sections = map["sections"].as_array().expect("indexed map");
        assert_eq!(
            sections[0]["map"]["sources"],
            serde_json::json!(["original-source.ts"]),
            "{map}"
        );
        assert!(
            !sections[0]["map"]["mappings"].as_str().unwrap().is_empty(),
            "{map}"
        );
    }

    #[test]
    fn virtual_module_without_a_load_hook_is_a_clear_error() {
        struct ResolveOnly;
        impl PluginHooks for ResolveOnly {
            fn plugin_count(&self) -> usize {
                1
            }
            fn plugin_name(&self, _: usize) -> String {
                "resolve-only".into()
            }
            fn supports(&self, _: usize, h: BuildHook) -> bool {
                h == BuildHook::ResolveId
            }
            fn resolve_id(&self, _: usize, s: &str, _: Option<&str>) -> Result<Option<ResolvedId>> {
                Ok((s == "ghost").then(|| ResolvedId {
                    id: "ghost".into(),
                    external: false,
                }))
            }
            fn load(&self, _: usize, _: &str) -> Result<Option<CodeResult>> {
                Ok(None)
            }
            fn transform(&self, _: usize, _: &str, _: &str) -> Result<Option<CodeResult>> {
                Ok(None)
            }
            fn render_chunk(
                &self,
                _: usize,
                _: &str,
                _: &str,
                _: &str,
            ) -> Result<Option<CodeResult>> {
                Ok(None)
            }
            fn transform_index_html(
                &self,
                _: usize,
                _: &str,
                _: &str,
            ) -> Result<Option<HtmlResult>> {
                Ok(None)
            }
        }
        let (_t, root, out) = hook_project("import 'ghost';\n");
        let mut eng = hook_engine(&root, &out);
        let err = eng
            .build_with_hooks(Some(&ResolveOnly))
            .unwrap_err()
            .to_string();
        assert!(err.contains("ghost") && err.contains("load"), "{err}");
    }

    #[test]
    fn build_without_hooks_is_unchanged() {
        let (_t, root, out) = hook_project("export const n = __ANSWER__;\n");
        let mut eng = hook_engine(&root, &out);
        eng.build_with_hooks(None).unwrap();
        let entry = eng.modules().values().next().unwrap();
        assert!(String::from_utf8_lossy(&entry.source).contains("__ANSWER__"));
    }

    // ─── Engine fixes ───────────────────────────────────────────────────

    #[test]
    fn function_cache_does_not_share_entries_between_paths_or_kinds() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().canonicalize().unwrap();
        let (a, b) = (root.join("a.ts"), root.join("dir/a.tsx"));
        let same = "export const x = 1;";
        let mut eng = engine_with_modules(&root, &root.join("dist"), "a.ts", &[]);
        for (path, out) in [(&a, "OUT_TS"), (&b, "OUT_TSX")] {
            let id = eng
                .add_module_with_source(path.clone(), same.as_bytes().to_vec(), None)
                .unwrap();
            let hash = eng.modules[&id].content_hash;
            eng.function_cache.insert(
                module_cache_key(hash, path, eng.env_fingerprint),
                cached(out),
            );
        }
        let ma = eng.modules.values().find(|m| m.path == a).unwrap();
        let mb = eng.modules.values().find(|m| m.path == b).unwrap();
        assert_eq!(
            ma.content_hash, mb.content_hash,
            "premise: identical content"
        );
        assert_eq!(eng.cached_for(ma).unwrap().code, "OUT_TS");
        assert_eq!(eng.cached_for(mb).unwrap().code, "OUT_TSX");
    }

    #[test]
    fn worker_files_get_the_worker_kind() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().canonicalize().unwrap();
        let mut eng = engine_with_modules(&root, &root.join("dist"), "a.ts", &[]);
        let id = eng
            .add_module_with_source(
                root.join("job.worker.ts"),
                b"self.onmessage=()=>{}".to_vec(),
                None,
            )
            .unwrap();
        assert_eq!(eng.modules[&id].kind, ModuleKind::Worker);
    }

    #[test]
    fn unchanged_prev_modules_is_keyed_by_path_not_shifting_ids() {
        // Previous build: a(0) -> b(1); c(2) unrelated.
        let mut prev = SerializableModuleGraph::new();
        prev.add_module(0, "/p/a.ts".into(), ModuleKind::TypeScript, 10);
        prev.add_module(1, "/p/b.ts".into(), ModuleKind::TypeScript, 20);
        prev.add_module(2, "/p/c.ts".into(), ModuleKind::TypeScript, 30);
        prev.add_dependency(0, 1);
        // This build discovered the modules in another order (ids differ —
        // they are not even part of the input); b changed.
        let current = vec![
            (PathBuf::from("/p/c.ts"), 30),
            (PathBuf::from("/p/b.ts"), 999),
            (PathBuf::from("/p/a.ts"), 10),
        ];
        let reusable = unchanged_prev_modules(&prev, &current);
        // b changed and a depends on it → only c is reusable. With id-based
        // comparison c(now id 0) would have been matched against a(0).
        assert_eq!(reusable, vec![(PathBuf::from("/p/c.ts"), 30)]);
    }

    #[test]
    fn sanitize_chunk_id_cannot_escape_or_produce_bad_names() {
        assert_eq!(sanitize_chunk_id("entry-0"), "entry-0");
        assert_eq!(sanitize_chunk_id("vendor.react"), "vendor.react");
        for bad in ["../../evil", "a/b\\c", "we:ird*name?", "..", "", "."] {
            let s = sanitize_chunk_id(bad);
            assert!(
                !s.contains('/') && !s.contains('\\') && !s.contains(':'),
                "{s}"
            );
            assert!(!s.starts_with('.') && !s.contains(".."), "{s}");
            assert!(!s.is_empty());
        }
    }

    #[test]
    fn emit_with_chunks_sanitises_ids_in_file_names() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().canonicalize().unwrap();
        let out = root.join("dist");
        let eng = engine_with_modules(&root, &out, "a.ts", &[(root.join("a.ts"), "A")]);
        eng.emit_with_chunks(&[EmitChunk {
            id: "../../escape:me".into(),
            modules: vec![0],
            is_entry: true,
            is_async: false,
            stubbed: Vec::new(),
            export_demand: None,
        }])
        .unwrap();
        assert!(!root.join("escape").exists());
        let names: Vec<String> = std::fs::read_dir(&out)
            .unwrap()
            .flatten()
            .map(|e| e.file_name().to_string_lossy().to_string())
            .collect();
        assert!(
            names
                .iter()
                .any(|n| n.contains("escape_me.") && n.ends_with(".js") && !n.contains('/')),
            "{names:?}"
        );
        // The manifest is still keyed by the original id.
        let manifest = std::fs::read_to_string(out.join("manifest.json")).unwrap();
        assert!(manifest.contains("../../escape:me"));
    }

    #[test]
    fn emit_with_chunks_errors_when_a_module_is_missing_from_the_cache() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().canonicalize().unwrap();
        let eng = engine_with_modules(
            &root,
            &root.join("dist"),
            "a.ts",
            &[(root.join("a.ts"), "A"), (root.join("b.ts"), "B")],
        );
        let key = {
            let m = &eng.modules[&1];
            module_cache_key(m.content_hash, &m.path, eng.env_fingerprint)
        };
        eng.function_cache.remove(&key);
        let chunk = |modules: Vec<ModuleId>| EmitChunk {
            id: "entry-0".into(),
            modules,
            is_entry: true,
            is_async: false,
            stubbed: Vec::new(),
            export_demand: None,
        };
        let err = eng
            .emit_with_chunks(&[chunk(vec![0, 1])])
            .unwrap_err()
            .to_string();
        assert!(err.contains("b.ts") && err.contains("missing"), "{err}");
        // A module id the build never produced is an error too.
        let err = eng
            .emit_with_chunks(&[chunk(vec![0, 77])])
            .unwrap_err()
            .to_string();
        assert!(err.contains("77"), "{err}");
    }

    #[test]
    fn emit_with_chunks_merges_module_source_maps_into_a_correct_chunk_map() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().canonicalize().unwrap();
        let out = root.join("dist");
        let eng = engine_with_modules(
            &root,
            &out,
            "a.ts",
            &[(root.join("a.ts"), "x"), (root.join("b.ts"), "y")],
        );
        let map = |src: &str| {
            format!(r#"{{"version":3,"sources":["{src}"],"names":[],"mappings":"AAAA"}}"#)
        };
        for (id, code, src) in [
            (0u32, "l1\nl2\n//# sourceMappingURL=a.js.map", "a.ts"),
            (1u32, "m1\n//# sourceMappingURL=b.js.map", "b.ts"),
        ] {
            let m = eng.modules[&id].clone();
            let mut c = cached(code);
            c.source_map = Some(map(src));
            eng.function_cache.insert(
                module_cache_key(m.content_hash, &m.path, eng.env_fingerprint),
                c,
            );
        }
        eng.emit_with_chunks(&[EmitChunk {
            id: "entry-0".into(),
            modules: vec![0, 1],
            is_entry: true,
            is_async: false,
            stubbed: Vec::new(),
            export_demand: None,
        }])
        .unwrap();
        let entries: Vec<_> = std::fs::read_dir(&out).unwrap().flatten().collect();
        let map_file = entries
            .iter()
            .find(|e| e.file_name().to_string_lossy().ends_with(".js.map"))
            .expect("chunk map missing");
        // The chunk is the .js next to the map. `read_dir` order is not
        // sorted on Linux/macOS, and the output also holds the async-chunk
        // manifest, so "the first .js" is not necessarily the chunk.
        let map_name = map_file.file_name().to_string_lossy().into_owned();
        let js_name = map_name.trim_end_matches(".map");
        let js = entries
            .iter()
            .find(|e| e.file_name().to_string_lossy() == js_name)
            .expect("chunk next to its map");
        let code = std::fs::read_to_string(js.path()).unwrap();
        // Exactly one sourceMappingURL: the chunk's own, not the modules'.
        assert_eq!(code.matches("sourceMappingURL").count(), 1, "{code}");
        assert!(code.contains(&format!(
            "sourceMappingURL={}.map",
            js.file_name().to_string_lossy()
        )));
        let merged: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(map_file.path()).unwrap()).unwrap();
        let sections = merged["sections"].as_array().expect("indexed map");
        assert_eq!(sections.len(), 2, "both modules' maps must be present");
        // Wrapped emit: each module starts at its `__pp.def("key", ...)` line,
        // preceded by the runtime prelude.
        let def_lines: Vec<usize> = code
            .lines()
            .enumerate()
            .filter(|(_, l)| l.starts_with("__pp.def("))
            .map(|(i, _)| i)
            .collect();
        assert_eq!(def_lines.len(), 2, "{code}");
        // Section offsets point at the first body line inside the wrapper.
        assert_eq!(sections[0]["offset"]["line"], def_lines[0] + 1);
        assert_eq!(sections[1]["offset"]["line"], def_lines[1] + 1);
        assert_eq!(sections[0]["map"]["sources"][0], "a.ts");
        assert_eq!(sections[1]["map"]["sources"][0], "b.ts");
        // The offset really points at module b's first line in the chunk.
        assert!(code.lines().nth(def_lines[1]).unwrap().contains("b.ts"));
    }
}

#[cfg(test)]
mod import_scanner_props {
    //! Property tests for `extract_module_specifier` — the raw byte scanner
    //! that feeds dep discovery from `summarize_module` offsets. Historically
    //! it matched the word `from` inside a string literal
    //! (`export const s = 'a from b'`); these properties pin the boundaries it
    //! must respect and prove it cannot panic on adversarial source.
    use super::extract_module_specifier;
    use proptest::prelude::*;

    /// Adversarial JS-ish fragments: module keywords, delimiters, strings that
    /// contain keyword text, comment-like text, unicode, and escapes.
    fn jsish() -> impl Strategy<Value = String> {
        prop::collection::vec(
            prop::sample::select(vec![
                "import",
                "export",
                "from",
                "'",
                "\"",
                "`",
                ";",
                "{",
                "}",
                "(",
                ")",
                "=",
                "<",
                ">",
                "const",
                "default",
                "class",
                "//",
                "/*",
                "*/",
                "a",
                "b",
                "./x",
                "pkg",
                "@scope/y",
                " ",
                "\n",
                "\\",
                "\\\\",
                "\'",
                "\\\"",
                "\u{e9}",
                "\u{1f980}",
                "from from",
                "impor",
                "exportx",
            ]),
            0..80,
        )
        .prop_map(|v| v.concat())
    }

    proptest! {
        /// Must never panic — at any byte offset, on any source. Offsets from
        /// the SIMD scanner can land mid-codepoint after lossy UTF-8 decode.
        #[test]
        fn never_panics(src in jsish(), off in any::<usize>()) {
            let at = off % (src.len() + 1);
            let _ = extract_module_specifier(&src, at);
        }

        /// Well-formed static imports yield their specifier.
        #[test]
        fn static_import_roundtrips(spec in "[a-zA-Z0-9./@_-]{1,40}") {
            let src = format!("import x from \"{spec}\"");
            let got = extract_module_specifier(&src, 0);
            prop_assert_eq!(got.as_deref(), Some(spec.as_str()));
        }

        /// Re-exports yield their specifier.
        #[test]
        fn export_from_roundtrips(spec in "[a-zA-Z0-9./@_-]{1,40}") {
            let src = format!("export {{ a, b }} from '{spec}'");
            let got = extract_module_specifier(&src, 0);
            prop_assert_eq!(got.as_deref(), Some(spec.as_str()));
        }

        /// Dynamic `import("spec")` yields its specifier.
        #[test]
        fn dynamic_import_roundtrips(spec in "[a-zA-Z0-9./@_-]{1,40}") {
            let src = format!("import(\"{spec}\")");
            let got = extract_module_specifier(&src, 0);
            prop_assert_eq!(got.as_deref(), Some(spec.as_str()));
        }

        /// `from` inside a string literal is never treated as a clause —
        /// declarations export values, they don't re-export modules.
        #[test]
        fn string_contents_never_become_specifiers(
            name in "[a-z]{1,12}",
            val in "[a-z ]*from[a-z ]*",
        ) {
            let src = format!("export const {name} = '{val}'");
            prop_assert_eq!(extract_module_specifier(&src, 0), None);
        }

        /// `import`/`export` in the middle of an expression or identifier is
        /// not a statement — the boundary check must reject it.
        #[test]
        fn non_statement_position_is_rejected(spec in "[a-zA-Z0-9./@_-]{1,40}") {
            let src = format!("x = import x from \"{spec}\"");
            prop_assert_eq!(extract_module_specifier(&src, 4), None);
        }
    }
}
