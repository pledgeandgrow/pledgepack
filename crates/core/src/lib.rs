//! pledge-core: The core build engine
//!
//! Orchestrates the build pipeline:
//!   1. Resolve entry point
//!   2. Parse + transform modules (via SWC)
//!   3. Build module graph (via Zig native layer)
//!   4. Cache results (function-level incremental computation)
//!   5. Output bundles (dev: serve modules, prod: optimize + chunk)

/// Schema version of the PledgeStack integration contract between
/// `pledgepack-adapter-pledgestack` (which produces `RouteManifest` and
/// stamps it into the `__pledge_ps_manifest.json` file) and
/// `pledgepack-dev-server` (which stamps the same version onto the
/// `/__pledge_router` response as the `X-Pledgepack-Schema-Version`
/// header), so both surfaces PledgeStack's `bundler-pledgepack` adapter
/// checks report the same number from one source of truth instead of two
/// independently-maintained constants drifting apart. Bump when
/// `RouteManifest`'s shape changes in a way a consumer should know about —
/// see `RouteManifest::SCHEMA_VERSION`'s doc comment in
/// `pledgepack-adapter-pledgestack` for the full versioning policy.
/// CONTRACT.md v2 §1: manifest v2 (v1 fields kept) and
/// `X-Pledgepack-Schema-Version: 2`.
pub const PLEDGESTACK_MANIFEST_SCHEMA_VERSION: u32 = 2;
/// Route manifest `schema_version` written with a CONTRACT-V3 (policy v2)
/// build; also the dev `X-Pledgepack-Schema-Version` header with a v2 policy.
pub const PLEDGESTACK_MANIFEST_SCHEMA_VERSION_V3: u32 = 3;

// Printing goes through `term`: no colour codes in files and pipes, no panic
// when a pipe closes.
#[allow(unused_macros)]
macro_rules! println {
    () => { $crate::term::out("\n") };
    ($($t:tt)*) => { $crate::term::out(&(format!($($t)*) + "\n")) };
}
#[allow(unused_macros)]
macro_rules! print {
    ($($t:tt)*) => { $crate::term::out(&format!($($t)*)) };
}
#[allow(unused_macros)]
macro_rules! eprintln {
    () => { $crate::term::err("\n") };
    ($($t:tt)*) => { $crate::term::err(&(format!($($t)*) + "\n")) };
}
#[allow(unused_macros)]
macro_rules! eprint {
    ($($t:tt)*) => { $crate::term::err(&format!($($t)*)) };
}

pub mod a11y;
pub mod advanced;
pub mod analyzer;
pub(crate) mod asset_emit;
pub use asset_emit::is_publishable;
pub mod asset_pipeline;
pub mod ast_pool;
pub mod bench;
pub mod budgets;
pub mod bundle;
/// Bundle analyzer from manifest v3 (ROADMAP-2 goal 192).
pub mod bundle_report;
pub mod client_v3;
pub mod compression;
pub mod config;
pub mod config_validate;
pub mod css_advanced;
pub mod css_features;
pub mod css_in_js;
pub mod css_urls;
pub mod dep_bundler;
pub mod detect;
pub mod diagnostics;
pub mod doctor;
pub mod ecosystem;
pub mod edge;
pub mod encrypt;
pub mod engine;
pub mod env;
pub mod estree;
pub mod export_check;
pub mod fonts;
pub mod hoist;
pub mod html;
pub mod html_doc;
pub(crate) mod html_files;
pub use html_files::decode_percent;
#[cfg(feature = "i18n")]
pub mod i18n;
/// ROADMAP goal 25: i18n is optional; without the feature an enabled i18n
/// config is refused at load.
#[cfg(not(feature = "i18n"))]
#[path = "i18n_off.rs"]
pub mod i18n;
#[cfg(feature = "images")]
pub mod image_pipeline;
/// Imports of a module, read from its syntax tree.
pub mod import_scan;
pub mod integrity;
pub mod js_config;
pub mod migrate;
pub mod mime;
pub mod module;
pub mod module_graph;
pub mod refresh;
/// Transparency-log inclusion checks for releases (ROADMAP-2 goal 175).
pub mod transparency;
// `package_map` lives in `pledgepack-resolver` (the single resolution
// implementation); re-exported so `pledgepack_core::package_map` keeps working.
pub use pledgepack_resolver::package_map;
pub mod performance;
pub mod pipeline;
pub mod plugin_docs;
pub mod plugin_hooks;
pub mod plugin_lock;
pub mod plugin_registry;
pub mod plugin_system;
pub mod plugin_template;
pub mod policy;
pub mod policy_graph;
pub mod polyfills;
pub mod postcss;
pub mod profile;
pub mod router;
pub mod rtl;
pub mod runtime_helpers;
pub mod security;
pub mod service_worker;
pub mod sourcemap_compose;
pub mod svg;
pub mod syntax_level;
pub mod tailwind_v4;
pub mod task_transform;
pub mod term;
pub mod transform;
pub mod type_check;
pub mod unchanged;
pub mod webhooks;

pub use config::BuildConfig;
pub use config::CacheConfig;
pub use config::ExportsConfig;
pub use config::HttpsConfig;
pub use config::ImageConfig;
pub use config::LibraryConfig;
pub use config::OptimizeConfig;
pub use config::OutputFormat;
pub use config::PathAlias;
pub use config::PledgeConfig;
pub use config::PluginPreset;
pub use config::ProxyConfig;
pub use config::RemoteCacheSettings;
pub use config::ResolveConfig;
pub use config::SecurityConfig;
pub use config::SwCacheRule;
pub use config::SwCachingConfig;
pub use config::TestConfig;
pub use config::TransformPipelineConfig;
pub use config::WatchConfig;
pub use config::WorkspaceConfig;
pub use engine::BuildEngine;
pub use engine::EmitChunk;
pub use env::EnvVars;
pub use module::{ModuleId, ModuleKind, ResolvedModule};
pub use module_graph::SerializableModuleGraph;

use pledgepack_native_sys as native;

/// Re-export the Zig-backed graph for internal use
pub use native::Graph;

/// Owns a debounced file watcher. The underlying `notify` watcher (and the
/// callback feeding the channel) lives exactly as long as this handle: dropping
/// it stops watching deterministically. Derefs to the event
/// [`Receiver`](std::sync::mpsc::Receiver), so `handle.recv()`,
/// `handle.try_recv()`, `handle.iter()` etc. work directly.
pub struct WatcherHandle {
    rx: std::sync::mpsc::Receiver<std::path::PathBuf>,
    _debouncer: notify_debouncer_full::Debouncer<
        notify::RecommendedWatcher,
        notify_debouncer_full::RecommendedCache,
    >,
}

impl std::ops::Deref for WatcherHandle {
    type Target = std::sync::mpsc::Receiver<std::path::PathBuf>;
    fn deref(&self) -> &Self::Target {
        &self.rx
    }
}

/// Create a debounced file watcher using notify-debouncer.
/// Returns a [`WatcherHandle`] that yields paths of changed files (debounced)
/// and keeps the watcher alive until dropped.
pub fn create_debounced_watcher(
    root: &std::path::Path,
    debounce_ms: u64,
) -> anyhow::Result<WatcherHandle> {
    use notify::RecursiveMode;
    use notify_debouncer_full::new_debouncer;
    use std::time::Duration;

    let (tx, rx) = std::sync::mpsc::channel::<std::path::PathBuf>();

    let mut debouncer = new_debouncer(
        Duration::from_millis(debounce_ms),
        None,
        move |result: Result<Vec<notify_debouncer_full::DebouncedEvent>, Vec<notify::Error>>| {
            if let Ok(events) = result {
                for event in events {
                    for path in &event.paths {
                        let _ = tx.send(path.clone());
                    }
                }
            }
        },
    )?;

    debouncer.watch(root, RecursiveMode::Recursive)?;

    Ok(WatcherHandle {
        rx,
        _debouncer: debouncer,
    })
}

/// Format a byte count as a human-readable string using humansize.
/// Replaces the 4 duplicate `format_bytes` functions across the codebase.
pub fn format_size(bytes: usize) -> String {
    humansize::format_size(bytes, humansize::BINARY)
}

/// Normalize a path to use forward slashes (cross-platform consistent).
/// Handles both Windows backslashes and already-normalized paths.
pub fn normalize_path(path: &std::path::Path) -> String {
    normalize_path_str(&path.to_string_lossy())
}

/// Normalize a path-like string to use forward slashes (cross-platform
/// consistent). Equivalent to [`normalize_path`] but for string inputs
/// such as URL paths and module specifiers.
///
/// Also strips Windows' `\\?\` extended-length ("verbatim") prefix — added
/// by `Path::canonicalize()` on Windows, harmless for filesystem APIs but
/// leaking into every user-facing message built from a canonicalized path
/// (`why`'s import chains, `generate-env-types`'s success message, etc.) as
/// a confusing `//?/C:/...` once backslashes are converted to slashes.
pub fn normalize_path_str(path: &str) -> String {
    let path = path
        .strip_prefix(r"\\?\UNC\")
        .map(|rest| format!(r"\\{rest}"))
        .unwrap_or_else(|| path.strip_prefix(r"\\?\").unwrap_or(path).to_string());
    path.replace('\\', "/")
}

/// Strip Windows' extended-length ("verbatim") prefix from a path string for
/// display: `\\?\C:\a` -> `C:\a`, `\\?\UNC\srv\sh` -> `\\srv\sh`.
/// Other strings are returned unchanged. Backslashes are NOT converted.
pub fn strip_verbatim_prefix(path: &str) -> String {
    if let Some(rest) = path.strip_prefix(r"\\?\UNC\") {
        format!(r"\\{rest}")
    } else {
        path.strip_prefix(r"\\?\").unwrap_or(path).to_string()
    }
}

/// Render a path for user-facing output (CLI messages, logs, errors). Internal
/// code keeps canonical paths (`canonicalize` yields `\\?\C:\...` on
/// Windows, which is right for filesystem APIs); this only drops the verbatim
/// prefix so users see `C:\...`. Unlike `{:?}` on a `Path` it also does not
/// double every backslash.
pub fn display_path(path: &std::path::Path) -> String {
    strip_verbatim_prefix(&path.to_string_lossy())
}

/// Whether `s` is a valid bare JS identifier — used before emitting a
/// user-controlled string (frontmatter key, GraphQL operation name) as
/// `export const <name>`.
pub fn is_valid_js_ident(s: &str) -> bool {
    let mut chars = s.chars();
    matches!(chars.next(), Some(c) if c.is_ascii_alphabetic() || c == '_' || c == '$')
        && chars.all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '$')
}

/// Whether `s` is a JavaScript reserved word (or `arguments`/`eval`/
/// `await`), which cannot name a `const` binding in a module:
/// `export const default = …` is a syntax error.
pub fn is_reserved_js_word(s: &str) -> bool {
    matches!(
        s,
        "await"
            | "break"
            | "case"
            | "catch"
            | "class"
            | "const"
            | "continue"
            | "debugger"
            | "default"
            | "delete"
            | "do"
            | "else"
            | "enum"
            | "export"
            | "extends"
            | "false"
            | "finally"
            | "for"
            | "function"
            | "if"
            | "import"
            | "in"
            | "instanceof"
            | "new"
            | "null"
            | "return"
            | "super"
            | "switch"
            | "this"
            | "throw"
            | "true"
            | "try"
            | "typeof"
            | "var"
            | "void"
            | "while"
            | "with"
            | "yield"
            | "let"
            | "static"
            | "implements"
            | "interface"
            | "package"
            | "private"
            | "protected"
            | "public"
            | "arguments"
            | "eval"
    )
}

/// Escape a string for safe interpolation into an HTML attribute value or
/// element text (`& < > " '`).
pub fn html_escape(s: &str) -> String {
    s.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
        .replace('\'', "&#39;")
}

/// Generate a JSON Schema for `PledgeConfig`, suitable for IDE autocompletion
/// and config validation. Returns the schema as a `serde_json::Value`.
///
/// Errors during schema serialization are propagated rather than silently
/// swallowed, so callers can surface them to the user.
pub fn generate_config_schema() -> anyhow::Result<serde_json::Value> {
    let schema = schemars::schema_for!(PledgeConfig);
    serde_json::to_value(&schema).map_err(|e| {
        tracing::error!("Failed to serialize config schema: {}", e);
        anyhow::anyhow!("Config schema serialization failed: {}", e)
    })
}

#[cfg(test)]
mod watcher_handle_tests {
    use super::*;

    #[test]
    fn debounced_watcher_reports_changes_and_stops_on_drop() {
        let dir = tempfile::tempdir().unwrap();
        let watcher = create_debounced_watcher(dir.path(), 50).unwrap();
        std::fs::write(dir.path().join("a.txt"), "1").unwrap();
        // macOS (FSEvents) may first report the directory itself, from
        // its creation just before the watch started: wait for the file.
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
        let mut seen = Vec::new();
        loop {
            let left = deadline.saturating_duration_since(std::time::Instant::now());
            let changed = watcher
                .recv_timeout(left)
                .unwrap_or_else(|_| panic!("no change event for a.txt; got {seen:?}"));
            if changed.to_string_lossy().contains("a.txt") {
                break;
            }
            seen.push(changed);
        }
        // Dropping the handle tears down the watcher (previously leaked via
        // `mem::forget`); the receiver-side channel is closed with it.
        drop(watcher);
    }
}

#[cfg(test)]
mod display_path_tests {
    use super::*;

    #[test]
    fn verbatim_prefix_is_stripped_for_display_only() {
        assert_eq!(
            strip_verbatim_prefix(r"\\?\C:\Users\me\proj"),
            r"C:\Users\me\proj"
        );
        assert_eq!(
            strip_verbatim_prefix(r"\\?\UNC\srv\share\p"),
            r"\\srv\share\p"
        );
        assert_eq!(strip_verbatim_prefix(r"C:\plain"), r"C:\plain");
        assert_eq!(strip_verbatim_prefix("/unix/path"), "/unix/path");
        assert_eq!(
            display_path(std::path::Path::new(r"\\?\C:\a\dist")),
            r"C:\a\dist"
        );
    }
}
