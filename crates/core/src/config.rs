use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};

/// Compile test include/exclude patterns into a GlobSet for efficient matching.
/// Invalid glob patterns are logged as warnings rather than silently ignored.
pub fn compile_test_globset(patterns: &[String]) -> globset::GlobSet {
    let mut builder = globset::GlobSetBuilder::new();
    for pattern in patterns {
        match globset::Glob::new(pattern) {
            Ok(glob) => {
                builder.add(glob);
            }
            Err(e) => {
                tracing::warn!("Invalid glob pattern '{}': {}", pattern, e);
            }
        }
    }
    builder.build().unwrap_or_default()
}

/// Find test files under `root` (the whole project, not just `src/`): every
/// file whose root-relative, forward-slash path matches one of `include` and
/// none of `exclude`. `node_modules`, `target`, hidden directories and any
/// directory listed in `skip_dirs` (e.g. the build output) are not entered.
/// Only `.js/.jsx/.ts/.tsx/.mjs/.mts` files are returned, sorted.
pub fn discover_test_files(
    root: &Path,
    include: &[String],
    exclude: &[String],
    skip_dirs: &[PathBuf],
) -> Vec<PathBuf> {
    let include = compile_test_globset(include);
    let exclude = compile_test_globset(exclude);
    let mut files = Vec::new();

    fn walk(
        dir: &Path,
        root: &Path,
        include: &globset::GlobSet,
        exclude: &globset::GlobSet,
        skip_dirs: &[PathBuf],
        files: &mut Vec<PathBuf>,
    ) {
        let Ok(entries) = std::fs::read_dir(dir) else {
            return;
        };
        for entry in entries.flatten() {
            let path = entry.path();
            let name = entry.file_name();
            let name = name.to_string_lossy();
            let Ok(file_type) = entry.file_type() else {
                continue;
            };
            if file_type.is_dir() {
                if name == "node_modules"
                    || name == "target"
                    || name.starts_with('.')
                    || skip_dirs.iter().any(|d| d == &path)
                {
                    continue;
                }
                walk(&path, root, include, exclude, skip_dirs, files);
            } else if file_type.is_file() {
                let is_source = matches!(
                    path.extension().and_then(|e| e.to_str()),
                    Some("js" | "jsx" | "ts" | "tsx" | "mjs" | "mts")
                );
                if !is_source {
                    continue;
                }
                let rel = crate::normalize_path(path.strip_prefix(root).unwrap_or(&path));
                if include.is_match(&rel) && !exclude.is_match(&rel) {
                    files.push(path);
                }
            }
        }
    }

    walk(root, root, &include, &exclude, skip_dirs, &mut files);
    files.sort();
    files
}

#[cfg(test)]
mod discover_tests {
    use super::*;

    #[test]
    fn finds_tests_outside_src_and_honours_excludes() {
        let dir = tempfile::tempdir().unwrap();
        for f in [
            "src/x.test.ts",
            "tests/y.test.ts",
            "tests/deep/z.spec.tsx",
            "a.test.js",
            "src/not_a_test.ts",
            "node_modules/pkg/q.test.js",
            "build/out.test.js",
            ".hidden/h.test.js",
        ] {
            let p = dir.path().join(f);
            std::fs::create_dir_all(p.parent().unwrap()).unwrap();
            std::fs::write(p, "").unwrap();
        }
        let found = discover_test_files(
            dir.path(),
            &default_test_patterns(),
            &default_test_exclude(),
            &[dir.path().join("build")],
        );
        let rel: Vec<String> = found
            .iter()
            .map(|p| crate::normalize_path(p.strip_prefix(dir.path()).unwrap()))
            .collect();
        assert_eq!(
            rel,
            vec![
                "a.test.js",
                "src/x.test.ts",
                "tests/deep/z.spec.tsx",
                "tests/y.test.ts"
            ]
        );
    }

    #[test]
    fn root_relative_patterns_can_target_a_directory() {
        let dir = tempfile::tempdir().unwrap();
        for f in ["tests/a.test.ts", "src/b.test.ts"] {
            let p = dir.path().join(f);
            std::fs::create_dir_all(p.parent().unwrap()).unwrap();
            std::fs::write(p, "").unwrap();
        }
        let found = discover_test_files(dir.path(), &["tests/**/*.test.ts".to_string()], &[], &[]);
        assert_eq!(found.len(), 1);
        assert!(found[0].ends_with("a.test.ts"));
    }
}

/// `"a"` or `["a", "b"]`.
#[derive(JsonSchema)]
#[schemars(untagged, inline)]
#[allow(dead_code)]
enum OneOrMany {
    One(String),
    Many(Vec<String>),
}

fn one_or_many<'de, D: serde::Deserializer<'de>>(d: D) -> Result<Vec<String>, D::Error> {
    match serde_json::Value::deserialize(d)? {
        serde_json::Value::String(one) => Ok(vec![one]),
        many => serde_json::from_value(many).map_err(serde::de::Error::custom),
    }
}

/// Top-level configuration for the Pledge bundler.
#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase", default)]
pub struct PledgeConfig {
    /// Entry points (e.g., ["src/index.tsx"]); one may be written without the list
    #[serde(default, deserialize_with = "one_or_many")]
    #[schemars(with = "OneOrMany")]
    pub entry: Vec<String>,

    /// Output directory (default: ".pledge")
    #[serde(default = "default_out_dir", alias = "output_dir")]
    pub out_dir: PathBuf,

    /// Root directory of the project (default: cwd)
    #[serde(default)]
    pub root: PathBuf,

    /// Whether this is a dev or production build
    #[serde(default)]
    pub mode: BuildMode,

    /// Framework adapter ("react", "vue", "svelte", "solid", "auto")
    #[serde(default)]
    pub framework: Framework,

    /// Path aliases from tsconfig/jsconfig
    #[serde(default)]
    pub alias: Vec<PathAlias>,

    /// File extensions to resolve (default: [".tsx", ".ts", ".jsx", ".js", ".json", ".css"])
    #[serde(default = "default_extensions")]
    pub extensions: Vec<String>,

    /// Nested resolve config (alternative to flat fields, matches pledge.json format)
    /// Supports: { alias: [...], extensions: [...], conditions: [...] }
    #[serde(default)]
    pub resolve: Option<ResolveConfig>,

    /// Whether to enable the persistent filesystem cache
    #[serde(default)]
    pub cache: CacheConfig,

    /// Dev server configuration
    #[serde(default)]
    pub dev_server: DevServerConfig,

    /// Whether to enable source maps
    #[serde(default = "default_true")]
    pub source_maps: bool,

    /// Set when the config file names `sourceMaps` explicitly. Production
    /// builds emit source maps only then (ROADMAP goal 42, CONTRACT §6).
    #[serde(skip)]
    #[schemars(skip)]
    pub source_maps_explicit: bool,

    /// Set when the config file names `entry`. Without it the page's own
    /// module scripts are the entries ([`crate::html::adopt_entries`]).
    #[serde(skip)]
    #[schemars(skip)]
    pub entry_explicit: bool,

    /// Resolve aliases (e.g., { "@": "./src" })
    #[serde(default)]
    pub resolve_alias: Vec<PathAlias>,

    /// Proxy rules for dev server (path prefix → target URL)
    #[serde(default)]
    pub proxy: Vec<ProxyConfig>,

    /// Build profiling (timing per phase)
    #[serde(default)]
    pub profile: bool,

    /// Build target(s) for multi-platform output
    /// Supports: "browser" (default), "node", "worker", "edge", or array for multiple targets
    /// Example: target: ["browser", "node"] builds both browser and Node.js bundles
    #[serde(default = "default_target")]
    pub target: TargetConfig,

    /// Output format ("esm" or "cjs")
    #[serde(default)]
    pub output_format: OutputFormat,

    /// Conditions for package.json exports resolution
    #[serde(default = "default_conditions")]
    pub conditions: Vec<String>,

    /// Optimization config (matches pledge.json format)
    /// Supports: { minify: bool, tree_shake: bool, split_chunks: bool }
    #[serde(default)]
    pub optimize: Option<OptimizeConfig>,

    /// Environment variable prefixes to inject (default: ["PLEDGE_"])
    #[serde(default = "default_env_prefix")]
    pub env_prefix: Vec<String>,

    /// Whether to generate .d.ts for import.meta.env (default: true)
    #[serde(default = "default_true")]
    pub env_dts: bool,

    /// HTML entry point (default: "index.html")
    #[serde(default)]
    pub html_entry: Option<String>,

    /// Whether to generate .gz compressed output (default: false)
    #[serde(default)]
    pub compress_gzip: bool,

    /// Whether to generate .br compressed output (default: false)
    #[serde(default)]
    pub compress_brotli: bool,

    /// Image optimization config
    #[serde(default)]
    pub image: ImageConfig,

    /// Edge deployment target ("cloudflare", "vercel", "deno", or null)
    #[serde(default)]
    pub edge_target: Option<String>,

    /// Plugin paths (JS/TS plugins to load)
    #[serde(default)]
    pub plugins: Vec<String>,

    /// Plugin trust policy — signature + capability enforcement for
    /// `plugins` (default: signed plugins required).
    #[serde(default, alias = "pluginSecurity")]
    pub plugin_security: PluginSecurityConfig,

    /// Library mode configuration (for building npm packages)
    #[serde(default)]
    pub library: Option<LibraryConfig>,

    /// HTTPS configuration for dev server
    #[serde(default)]
    pub https: Option<HttpsConfig>,

    /// Server entry point for SSR/API routes (enables server-only code hot reload)
    #[serde(default)]
    pub server_entry: Option<String>,

    /// Node.js polyfills for browser builds
    #[serde(default)]
    pub node_polyfills: bool,

    /// Compile-time constant replacement (define plugin)
    #[serde(default)]
    pub define: std::collections::HashMap<String, String>,

    /// Watch mode configuration for production builds
    #[serde(default)]
    pub watch: WatchConfig,

    /// Build configuration for chunk splitting, source maps, asset inlining
    #[serde(default)]
    pub build: BuildConfig,

    /// CSS preprocessor configuration
    #[serde(default)]
    pub css_preprocessor: CssPreprocessorConfig,

    /// Template language configuration (Pug, Handlebars, EJS)
    #[serde(default)]
    pub templates: TemplateConfig,

    /// Compiled-to-JS language configuration (CoffeeScript, LiveScript)
    #[serde(default)]
    pub languages: LanguageConfig,

    /// Test configuration (Vitest-compatible)
    #[serde(default)]
    pub test: TestConfig,

    /// App directory for file-based routing (e.g., "app" or "src/app")
    /// When set, enables Next.js/Expo-style file-based routing:
    ///   app/page.tsx          → /
    ///   app/about/page.tsx    → /about
    ///   app/blog/[slug]/page.tsx → /blog/:slug
    ///   app/layout.tsx        → shared layout wrapper
    ///
    /// Auto-detection order (when not explicitly set):
    ///   1. src/app/  — if src/ exists, colocate routes with source
    ///   2. app/      — flat structure at project root
    #[serde(default)]
    pub app_dir: Option<String>,

    /// Build event webhooks (#105)
    /// POST build results to external services on completion
    #[serde(default)]
    pub webhooks: WebhookConfig,

    /// i18n-aware bundling (#106)
    /// Split bundles by locale, only load current locale's strings
    #[serde(default)]
    pub i18n: I18nConfig,

    /// CSS RTL auto-generation (#107)
    #[serde(default)]
    pub css: CssConfig,

    /// Accessibility linting during build (#108)
    #[serde(default)]
    pub a11y: A11yConfig,

    /// Build-time string encryption (#109)
    /// Encrypt sensitive strings in source at build time
    #[serde(default)]
    pub encrypt: EncryptConfig,

    /// Bundle size budgets (#102)
    /// Exit non-zero on budget violations in CI
    #[serde(default)]
    pub budgets: BudgetConfig,

    /// Service worker caching strategies (#113)
    /// sw: { caching: [{ pattern: '/api/*', strategy: 'network-first' }] }
    #[serde(default)]
    pub sw: Option<SwCachingConfig>,

    /// Conditional exports resolution (#119)
    /// Additional conditions for package.json exports resolution
    /// exports: { conditions: ['production', 'browser'] }
    #[serde(default)]
    pub exports: Option<ExportsConfig>,

    /// Plugin presets to apply (#94)
    /// presets: ['react', 'tailwind'] applies a bundle of plugins with sensible defaults
    #[serde(default)]
    pub presets: Vec<String>,

    /// Custom transformer pipeline (#97)
    /// transform: { pipeline: ['oxc', 'custom-transform', 'minify'] }
    /// Insert custom transform steps at any point in the pipeline
    #[serde(default)]
    pub transform_pipeline: Option<TransformPipelineConfig>,

    /// Workspace configuration (#98, #99, #100)
    /// workspaces: true enables auto-detection of npm/pnpm/yarn workspaces
    #[serde(default)]
    pub workspaces: Option<WorkspaceConfig>,

    /// Security configuration (#81, #82)
    /// security: { sri: true, csp: 'auto' }
    #[serde(default)]
    pub security: Option<SecurityConfig>,

    /// Base path for deployment under a subpath (#84)
    /// e.g., base: '/my-app/' — all asset URLs and import paths adjusted automatically
    /// Default: "/" (root deployment)
    #[serde(default = "default_base")]
    pub base: String,

    /// Treat problems in the config file itself (unknown / misspelled keys,
    /// no entry point) as errors instead of warnings. Also enabled by the
    /// global `--strict` CLI flag. Default: false.
    #[serde(default)]
    pub strict: bool,
}

/// Test configuration (Vitest-compatible)
#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct TestConfig {
    /// Test environment: "node" (default), "jsdom", "happy-dom"
    #[serde(default = "default_test_environment")]
    pub environment: String,

    /// Setup files to run before each test file
    #[serde(default)]
    pub setup_files: Vec<String>,

    /// Whether to run tests with globals (describe, it, expect) instead of imports
    #[serde(default)]
    pub globals: bool,

    /// Test isolation mode: "file" (each file in own context), "pool" (shared pool), "none" (no isolation)
    #[serde(default = "default_test_isolation")]
    pub isolation: String,

    /// Whether to collect code coverage
    #[serde(default)]
    pub coverage: bool,

    /// Coverage report format: "text", "json", "html", "lcov"
    #[serde(default = "default_coverage_reporter")]
    pub coverage_reporter: String,

    /// Whether to enable snapshot testing
    #[serde(default = "default_true")]
    pub snapshot: bool,

    /// Directory for snapshot files (default: "__snapshots__")
    #[serde(default = "default_snapshot_dir")]
    pub snapshot_dir: String,

    /// Whether to update snapshots automatically
    #[serde(default)]
    pub update_snapshots: bool,

    /// Test file patterns (default: ["**/*.{test,spec}.{js,ts,jsx,tsx}"])
    #[serde(default = "default_test_patterns")]
    pub include: Vec<String>,

    /// Test file patterns to exclude
    #[serde(default = "default_test_exclude")]
    pub exclude: Vec<String>,
}

fn default_test_environment() -> String {
    "node".to_string()
}

fn default_out_dir() -> PathBuf {
    PathBuf::from(".pledge")
}

fn default_base() -> String {
    "/".to_string()
}

fn default_test_isolation() -> String {
    "file".to_string()
}

fn default_coverage_reporter() -> String {
    "text".to_string()
}

fn default_snapshot_dir() -> String {
    "__snapshots__".to_string()
}

fn default_test_patterns() -> Vec<String> {
    vec!["**/*.{test,spec}.{js,ts,jsx,tsx}".to_string()]
}

fn default_test_exclude() -> Vec<String> {
    vec![
        "**/node_modules/**".to_string(),
        "**/target/**".to_string(),
        "**/.pledge/**".to_string(),
    ]
}

impl Default for TestConfig {
    fn default() -> Self {
        Self {
            environment: default_test_environment(),
            setup_files: Vec::new(),
            globals: false,
            isolation: default_test_isolation(),
            coverage: false,
            coverage_reporter: default_coverage_reporter(),
            snapshot: true,
            snapshot_dir: default_snapshot_dir(),
            update_snapshots: false,
            include: default_test_patterns(),
            exclude: default_test_exclude(),
        }
    }
}

/// Build configuration for production builds
#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct BuildConfig {
    /// Manual chunk splitting configuration
    /// Maps chunk name to list of module paths/globs to include
    #[serde(default)]
    pub manual_chunks: std::collections::HashMap<String, Vec<String>>,

    /// Inline dynamic imports into parent chunk instead of creating async chunks
    #[serde(default)]
    pub inline_dynamic_imports: bool,

    /// Source map mode: "external" (default), "hidden", "inline", "nosources"
    #[serde(default = "default_source_map_mode")]
    pub source_map_mode: String,

    /// Asset inlining threshold in bytes (default: 4096)
    /// Assets smaller than this are inlined as base64 data URIs
    #[serde(default = "default_assets_inline_limit")]
    pub assets_inline_limit: usize,

    /// Minify JSON modules in production (default: true)
    #[serde(default = "default_true")]
    pub json_minify: bool,

    /// Generate modulepreload link tags for async chunks (default: true)
    #[serde(default = "default_true")]
    pub module_preload: bool,

    /// Generate preload link tags for critical assets (default: false)
    #[serde(default)]
    pub preload: bool,

    /// Generate prefetch link tags for assets (default: false)
    #[serde(default)]
    pub prefetch: bool,

    /// Polyfill modulepreload for older browsers (default: false)
    #[serde(default)]
    pub module_preload_polyfill: bool,

    /// Enable font subsetting for production builds (default: false)
    #[serde(default)]
    pub font_subsetting: bool,

    /// Enable SVG sprite generation (default: false)
    #[serde(default)]
    pub svg_sprite: bool,

    /// Inline process.env.* variables at build time (default: true in production)
    /// Replaces process.env.NODE_ENV with "production" / "development" and
    /// tree-shakes unreachable branches (if (DEV) { ... } eliminated)
    #[serde(default = "default_true")]
    pub env_inline: bool,

    /// Drop legal comments (`/*! … */`, `@license`, `@preserve`) from
    /// production output. Set by CONTRACT-V3 builds, which collect them in
    /// `client/LICENSES.txt` instead (ROADMAP-2 goal 126).
    #[serde(default)]
    pub strip_legal_comments: bool,

    /// Globs (project-relative, `*` = one path segment) that a dynamic
    /// `import()` with a template string may load, e.g.
    /// `"src/locales/*.json"` for ``import(`./locales/${lang}.json`)``.
    /// A template import whose glob is not listed fails the build
    /// (ROADMAP-2 goal 161).
    #[serde(default)]
    pub dynamic_import_globs: Vec<String>,

    /// Offline build (ROADMAP goal 40): the build makes no network request.
    /// The only network inputs a build has are declared in config — the
    /// remote cache (`cache.remote`) and webhooks — and both are off when
    /// this is set (also `pledge build --offline` or `PLEDGE_OFFLINE=1`).
    #[serde(default)]
    pub offline: bool,

    /// Module preloading strategy for entry chunks (default: "lazy")
    /// "eager" — preload all entry + async chunks via <link rel="modulepreload">
    /// "lazy" — only preload entry chunks, async chunks loaded on demand
    /// "manual" — don't auto-generate preload tags, user controls via HTML
    #[serde(default = "default_preload_strategy")]
    pub preload_strategy: String,

    /// Verify build output integrity after emit (default: false)
    /// Checks all chunks exist, no broken import references, all assets resolved
    #[serde(default)]
    pub verify_output: bool,

    /// Run TypeScript type checking during build (default: false)
    /// Integrates `tsc --noEmit` into the build pipeline
    /// Fails build on type errors with formatted output
    #[serde(default)]
    pub type_check: bool,

    /// Incremental output: skip writing unchanged chunks in watch mode (default: true)
    /// Compares content hashes and only writes files that changed
    #[serde(default = "default_true")]
    pub incremental_output: bool,

    /// WASM SIMD optimization (default: "auto")
    /// "auto" — detect SIMD support from build target, generate optimized WASM
    /// "always" — always generate SIMD-optimized WASM instantiation
    /// "never" — always use non-SIMD fallback
    #[serde(default = "default_wasm_simd")]
    pub wasm_simd: String,

    /// Build concurrency: max parallel module transforms (default: auto-detect CPU cores)
    /// Set to a specific number to limit concurrency and prevent OOM on large projects (#120)
    #[serde(default)]
    pub parallel: Option<usize>,

    /// JavaScript compilation target for syntax lowering (default: none — modern ES output)
    /// Accepts esbuild-style targets ("es2020", "chrome90", "node18", "esnext")
    /// or a browserslist query ("last 2 versions", "> 0.5%, not dead").
    /// Falls back to the project's .browserslistrc / package.json browserslist
    /// for browser builds when unset.
    #[serde(default)]
    pub target: Option<String>,

    /// Scope-hoist ES modules in production builds (default: true,
    /// ROADMAP goal 61). ES modules of a chunk whose importers all fold
    /// into one record are merged into it: their top-level names are
    /// renamed apart (short names in minified builds), imports become
    /// direct references, and declarations only unused exports need are
    /// dropped, instead of one `__pp.def` record per module. Entry points,
    /// `import()` targets, CommonJS, `export *`, namespace imports,
    /// top-level `await` and `eval` keep their own record, as do folds that
    /// would change evaluation order. `false` gives every module its own
    /// record.
    #[serde(default = "default_true")]
    pub scope_hoist: bool,

    /// Enable TypeScript legacy ("experimental") decorators (default: false)
    /// Mirrors tsconfig `compilerOptions.experimentalDecorators`; also
    /// auto-detected from tsconfig.json when not enabled here.
    #[serde(default)]
    pub experimental_decorators: bool,

    /// Emit decorator metadata for legacy decorators (default: false)
    /// Mirrors tsconfig `compilerOptions.emitDecoratorMetadata`.
    /// Only takes effect when legacy decorators are enabled.
    #[serde(default)]
    pub emit_decorator_metadata: bool,
}

/// CSS preprocessor configuration for multi-preprocessor support
#[derive(Debug, Clone, Default, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase", default)]
pub struct CssPreprocessorConfig {
    /// Enable Less support (default: true if .less files detected)
    pub less: bool,
    /// Enable Stylus support (default: true if .styl files detected)
    pub stylus: bool,
    /// Enable Sass/SCSS support (default: true, built-in via grass crate)
    pub sass: bool,
    /// Additional CSS plugin paths
    pub plugins: Vec<String>,
}

/// Template language configuration for server-side rendering
#[derive(Debug, Clone, Default, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase", default)]
pub struct TemplateConfig {
    /// Enable Pug template compilation (default: false)
    pub pug: bool,
    /// Enable Handlebars template compilation (default: false)
    pub handlebars: bool,
    /// Enable EJS template compilation (default: false)
    pub ejs: bool,
    /// Template file extensions to process (default: auto-detect)
    pub extensions: Vec<String>,
}

/// Compiled-to-JS language configuration
#[derive(Debug, Clone, Default, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase", default)]
pub struct LanguageConfig {
    /// Enable CoffeeScript compilation (default: false)
    pub coffeescript: bool,
    /// Enable LiveScript compilation (default: false)
    pub livescript: bool,
    /// Additional language transformers (plugin paths)
    pub transformers: Vec<String>,
}

/// `sourcemap` is what other tools call `sourceMaps`, and `"hidden"` there is
/// `sourceMaps: true` with that `build.sourceMapMode`. It must not end up as an
/// unknown setting: `sourcemap: false` would leave the maps on.
fn with_source_map_names(mut value: serde_json::Value) -> serde_json::Value {
    let Some(map) = value.as_object_mut() else {
        return value;
    };
    if !map.contains_key("sourceMaps")
        && let Some(v) = map.remove("sourcemap").or_else(|| map.remove("sourcemaps"))
    {
        map.insert("sourceMaps".to_string(), v);
    }
    if let Some(mode) = map.get("sourceMaps").and_then(|v| v.as_str())
        && ["external", "hidden", "nosources"].contains(&mode)
    {
        let mode = serde_json::Value::from(mode);
        map.insert("sourceMaps".to_string(), true.into());
        if let Some(build) = map
            .entry("build")
            .or_insert_with(|| serde_json::json!({}))
            .as_object_mut()
            && !build.contains_key("source_map_mode")
        {
            build.entry("sourceMapMode").or_insert(mode);
        }
    }
    value
}

fn default_source_map_mode() -> String {
    "external".to_string()
}

fn default_assets_inline_limit() -> usize {
    4096
}

fn default_true() -> bool {
    true
}

fn default_extensions() -> Vec<String> {
    [".tsx", ".ts", ".jsx", ".js", ".mjs", ".json", ".css"]
        .iter()
        .map(|s| s.to_string())
        .collect()
}

fn default_conditions() -> Vec<String> {
    ["browser", "import"]
        .iter()
        .map(|s| s.to_string())
        .collect()
}

fn default_env_prefix() -> Vec<String> {
    ["PLEDGE_"].iter().map(|s| s.to_string()).collect()
}

fn default_preload_strategy() -> String {
    "lazy".to_string()
}

fn default_wasm_simd() -> String {
    "auto".to_string()
}

impl Default for BuildConfig {
    fn default() -> Self {
        Self {
            strip_legal_comments: false,
            dynamic_import_globs: Vec::new(),
            offline: false,
            manual_chunks: std::collections::HashMap::new(),
            inline_dynamic_imports: false,
            source_map_mode: "external".to_string(),
            assets_inline_limit: 4096,
            json_minify: true,
            module_preload: true,
            preload: false,
            prefetch: false,
            module_preload_polyfill: false,
            font_subsetting: false,
            svg_sprite: false,
            env_inline: true,
            preload_strategy: "lazy".to_string(),
            verify_output: false,
            type_check: false,
            incremental_output: true,
            wasm_simd: "auto".to_string(),
            parallel: None,
            target: None,
            scope_hoist: true,
            experimental_decorators: false,
            emit_decorator_metadata: false,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema, Default)]
#[serde(rename_all = "lowercase")]
pub enum BuildMode {
    #[default]
    Development,
    Production,
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, JsonSchema, Default, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum Framework {
    /// PledgeStack. Selecting it in config only sets the React JSX defaults;
    /// the PledgeStack adapter itself runs only with `--framework
    /// pledgestack` or `--policy` (CONTRACT §2).
    #[serde(alias = "pledgestack")]
    Pledge,
    React,
    Vue,
    Svelte,
    Solid,
    Next,
    TanStack,
    Astro,
    /// No framework adapter (default, ROADMAP goal 13): React JSX defaults,
    /// plain bundler output.
    #[default]
    #[serde(alias = "none")]
    Auto,
}

/// Build target configuration for multi-platform output
#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
#[serde(untagged)]
pub enum TargetConfig {
    /// Single target (default: browser)
    Single(Target),
    /// Multiple targets for multi-platform builds
    Multiple(Vec<Target>),
}

impl Default for TargetConfig {
    fn default() -> Self {
        TargetConfig::Single(Target::Browser)
    }
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, JsonSchema, Default, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum Target {
    #[default]
    Browser,
    Node,
    Worker,
    Edge,
}

fn default_target() -> TargetConfig {
    TargetConfig::default()
}

#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
pub struct PathAlias {
    pub from: String,
    pub to: String,
}

/// Nested resolve configuration (matches pledge.json format)
#[derive(Debug, Clone, Default, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase", default)]
pub struct ResolveConfig {
    /// Path aliases as a map (e.g., { "@": "./src" })
    pub alias: std::collections::HashMap<String, String>,
    /// File extensions to resolve
    pub extensions: Vec<String>,
    /// Conditions for package.json exports resolution
    pub conditions: Vec<String>,
}

/// Nested optimization configuration (matches pledge.json format)
#[derive(Debug, Clone, Default, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase", default)]
pub struct OptimizeConfig {
    /// Minify JavaScript and CSS (default: true in production)
    pub minify: Option<bool>,
    /// Drop modules and exports nothing uses (default: true in production)
    pub tree_shake: Option<bool>,
    /// Split the output into vendor, shared and `import()` chunks (default:
    /// true in production). `false` writes one file per entry, plus one for
    /// what several entries share. Contract builds always split.
    pub split_chunks: Option<bool>,
    /// Keep `Function.prototype.name` and class `name` through mangling
    /// (default: false, like esbuild's `keepNames`). Turn on when code reads
    /// `fn.name` / `constructor.name` (registries keyed by class name,
    /// display names, error messages); costs some bytes.
    pub keep_names: Option<bool>,
}

#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase", default)]
pub struct CacheConfig {
    /// Enable filesystem cache (default: true)
    pub enabled: bool,
    /// Cache directory (default: "node_modules/.pledge-cache")
    pub dir: PathBuf,
    /// Remote cache configuration (optional, for CI/team cache sharing)
    #[serde(default)]
    pub remote: RemoteCacheSettings,
    /// Oldest cache pack format accepted (default and minimum: 2). A cache
    /// directory holding older packs is refused with an error instead of
    /// being silently rebuilt; run `pledge cache clear` to remove them.
    #[serde(default = "default_min_cache_format")]
    pub min_format_version: u32,
}

fn default_min_cache_format() -> u32 {
    pledgepack_cache::CACHE_FORMAT_FLOOR
}

/// Settings for remote cache (S3/GCS/HTTP)
#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema, Default)]
#[serde(rename_all = "camelCase")]
pub struct RemoteCacheSettings {
    /// Enable remote cache (default: false)
    pub enabled: bool,
    /// Backend: "http", "s3", "gcs"
    pub backend: String,
    /// Endpoint URL
    pub endpoint: String,
    /// Bucket name (for S3/GCS)
    pub bucket: Option<String>,
    /// Region (for S3)
    pub region: Option<String>,
    /// Namespace prefix for cache keys
    pub namespace: Option<String>,
    /// Extra trusted Ed25519 public keys (hex) allowed to sign remote entries
    #[serde(default)]
    pub trusted_keys: Vec<String>,
    /// Explicitly allow non-HTTPS endpoints (insecure, dev only)
    #[serde(default)]
    pub allow_insecure_http: bool,
    /// Explicitly accept unsigned/unauthenticated remote entries (INSECURE —
    /// a compromised cache endpoint can inject code into your builds)
    #[serde(default)]
    pub allow_unsigned: bool,
    /// PEM files of the only CAs trusted for an HTTPS endpoint (replaces the
    /// built-in roots; http backend only)
    #[serde(default)]
    pub trusted_certs: Vec<String>,
    /// `sha256/<base64>` SubjectPublicKeyInfo pins; some certificate in the
    /// endpoint's chain must match one (http backend only)
    #[serde(default)]
    pub spki_pins: Vec<String>,
    /// Largest remote entry accepted, in bytes (default 64 MiB)
    #[serde(default)]
    pub max_entry_bytes: Option<u64>,
    /// Lifetime of signed entries and the oldest accepted, in seconds
    /// (default 7 days)
    #[serde(default)]
    pub entry_ttl_secs: Option<u64>,
}

/// `base` must be a clean URL path or absolute http(s) URL (SECURITY-100
/// #69, ROADMAP goal 74): it is written into `<script src>`, `<link href>`
/// and the runtime's chunk URLs, so quotes, angle brackets, whitespace,
/// backslashes and `javascript:`-style schemes are refused.
pub fn validate_base(base: &str) -> anyhow::Result<()> {
    let bad = base
        .chars()
        .find(|c| c.is_whitespace() || c.is_control() || "\"'<>`\\{}|^".contains(*c));
    if let Some(c) = bad {
        anyhow::bail!(
            "base `{}` contains the character {:?}",
            base.escape_debug(),
            c
        );
    }
    let ok_shape = base.is_empty()
        || base.starts_with('/') && !base.starts_with("//")
        || base.starts_with("./")
        || base.starts_with("https://")
        || base.starts_with("http://");
    if !ok_shape {
        anyhow::bail!(
            "base `{base}` must start with `/`, `./`, `https://` or `http://` \
             (protocol-relative `//` is not allowed)"
        );
    }
    if base.split('/').any(|seg| seg == "..") {
        anyhow::bail!("base `{base}` may not contain `..` segments");
    }
    Ok(())
}

impl Default for CacheConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            dir: PathBuf::from("node_modules/.pledge-cache"),
            remote: RemoteCacheSettings::default(),
            min_format_version: default_min_cache_format(),
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase", default)]
pub struct DevServerConfig {
    /// Port (default: 3000)
    #[serde(default = "default_dev_port")]
    pub port: u16,
    /// Set when nobody chose the port: the next free one will do.
    #[serde(skip)]
    #[schemars(skip)]
    pub any_port: bool,
    /// Host (default: "localhost")
    #[serde(default = "default_dev_host")]
    pub host: String,
    /// Enable HMR (default: true)
    #[serde(default = "default_true")]
    pub hmr: bool,
    /// Open browser on start (default: false)
    #[serde(default)]
    pub open: bool,
    /// HTTPS support (default: false)
    #[serde(default)]
    pub https: bool,
    /// Public directory for static assets (default: "public")
    #[serde(default = "default_public_dir")]
    pub public_dir: String,
    /// Middleware functions to apply to the dev server (JS source code)
    #[serde(default)]
    pub middleware: Vec<String>,
    /// Unix domain socket path to listen on instead of TCP host:port
    /// (Unix platforms only, default: none)
    #[serde(default)]
    pub unix_socket: Option<String>,
    /// CORS policy (default: same-origin). Previously the dev server sent
    /// `Access-Control-Allow-Origin: *` unconditionally on every route,
    /// including the raw-filesystem `/@fs/*` handler — any webpage open in
    /// the same browser could read project files cross-origin. See
    /// PR-100 goal 16.
    #[serde(default)]
    pub cors: DevServerCors,
    /// Access token required (as `?token=` or an `X-Pledge-Token` header) to
    /// reach any dev-server route. If unset and `host` is bound to a
    /// non-loopback address, one is auto-generated and printed at startup —
    /// mirroring how e.g. Jupyter protects LAN-exposed sessions. Set to an
    /// empty string to explicitly disable (loopback binds never require a
    /// token regardless of this setting). See goal 18.
    #[serde(default)]
    pub access_token: Option<String>,
    /// CONTRACT-V3 §6: set by `pledge dev` when the build policy is v2.
    /// Never read from a config file.
    #[serde(skip)]
    #[schemars(skip)]
    pub contract: Option<DevContract>,
}

/// Produces the current diagnostics v2 document (`pledge:diagnostics`).
pub type DiagnoseFn = std::sync::Arc<dyn Fn() -> serde_json::Value + Send + Sync>;

/// CONTRACT-V3 §6 dev-server behaviour, from a v2 build policy's `dev` block.
#[derive(Clone)]
pub struct DevContract {
    /// `Host` names (port ignored) the server answers, and `Origin` hosts
    /// allowed to open the HMR socket.
    pub allowed_hosts: Vec<String>,
    /// Rerun the policy checks on each change and push `pledge:diagnostics`.
    pub live_diagnostics: bool,
    /// Inject the React Refresh runtime and registration calls.
    pub fast_refresh: bool,
    /// Runs the policy checks (live diagnostics).
    pub diagnose: Option<DiagnoseFn>,
    /// The last diagnostics document pushed (sent to new HMR clients).
    pub last_diagnostics: std::sync::Arc<std::sync::Mutex<Option<serde_json::Value>>>,
}

impl std::fmt::Debug for DevContract {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("DevContract")
            .field("allowed_hosts", &self.allowed_hosts)
            .field("live_diagnostics", &self.live_diagnostics)
            .field("fast_refresh", &self.fast_refresh)
            .finish_non_exhaustive()
    }
}

/// CORS policy for the dev server. See [`DevServerConfig::cors`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema, Default)]
#[serde(rename_all = "kebab-case")]
pub enum DevServerCors {
    /// No `Access-Control-*` headers beyond the browser's own same-origin
    /// default. Safe default — nothing outside the dev server's own origin
    /// can read its responses.
    #[default]
    SameOrigin,
    /// Allow any origin to read any response (the previous, unconditional
    /// behavior). Opt in only if something outside the dev server's own
    /// origin genuinely needs to fetch it (e.g. a separately-hosted devtools
    /// page).
    Any,
}

fn default_dev_port() -> u16 {
    3000
}

fn default_dev_host() -> String {
    "localhost".to_string()
}

/// Whether `host` is a loopback-only address ("localhost", "127.0.0.1",
/// "::1", or any address `IpAddr::is_loopback()` agrees with) — i.e. only
/// reachable from this machine — vs. something that exposes the dev server
/// to the network (`0.0.0.0`, a LAN IP, a hostname). Used to decide whether
/// to warn (goal 17) and whether to require an access token (goal 18).
pub fn is_loopback_host(host: &str) -> bool {
    if host.eq_ignore_ascii_case("localhost") {
        return true;
    }
    host.parse::<std::net::IpAddr>()
        .map(|ip| ip.is_loopback())
        .unwrap_or(false)
}

fn default_public_dir() -> String {
    "public".to_string()
}

impl Default for DevServerConfig {
    fn default() -> Self {
        Self {
            port: 3000,
            any_port: false,
            host: "localhost".to_string(),
            hmr: true,
            open: false,
            https: false,
            public_dir: "public".to_string(),
            middleware: Vec::new(),
            unix_socket: None,
            cors: DevServerCors::default(),
            access_token: None,
            contract: None,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
pub struct ProxyConfig {
    /// Path prefix to match (e.g., "/api")
    pub path: String,
    /// Target URL to proxy to (e.g., "http://localhost:8080")
    pub target: String,
    /// Whether to rewrite the path (remove prefix)
    #[serde(default)]
    pub rewrite: bool,
    /// Additional headers to add to proxied requests
    #[serde(default)]
    pub headers: std::collections::HashMap<String, String>,
    /// Enable WebSocket proxying (default: false)
    #[serde(default)]
    pub ws: bool,
}

/// Image optimization configuration
#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase", default)]
pub struct ImageConfig {
    /// Enable image optimization (default: false)
    pub enabled: bool,
    /// Default quality (1-100, default: 80)
    pub quality: u32,
    /// Enable WebP conversion (default: true when enabled)
    pub webp: bool,
    /// Enable AVIF conversion (default: false)
    pub avif: bool,
    /// Max width in pixels (default: 1920)
    pub max_width: u32,
    /// Max height in pixels (default: 1080)
    pub max_height: u32,
    /// Responsive srcset widths (#79) — e.g., [400, 800, 1200]
    /// When set, auto-generates srcset with multiple resolutions
    pub responsive_widths: Vec<u32>,
}

impl Default for ImageConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            quality: 80,
            webp: true,
            avif: false,
            max_width: 1920,
            max_height: 1080,
            responsive_widths: Vec::new(),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema, Default)]
#[serde(rename_all = "lowercase")]
pub enum OutputFormat {
    #[default]
    Esm,
    Cjs,
    Iife,
}

/// Library mode configuration for building npm packages
#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct LibraryConfig {
    /// Entry point for the library
    pub entry: String,
    /// Output formats (esm, cjs, umd)
    pub formats: Vec<OutputFormat>,
    /// Global variable name for UMD/IIFE
    pub name: Option<String>,
    /// External dependencies (not bundled)
    pub external: Vec<String>,
    /// Generate TypeScript declaration files
    pub declarations: bool,
}

/// HTTPS configuration for dev server
#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct HttpsConfig {
    /// Path to SSL certificate file
    pub cert: PathBuf,
    /// Path to SSL key file
    pub key: PathBuf,
}

/// Watch mode configuration
#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase", default)]
pub struct WatchConfig {
    /// Enable watch mode
    pub enabled: bool,
    /// Debounce interval in milliseconds
    pub debounce_ms: u64,
}

impl Default for WatchConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            debounce_ms: 100,
        }
    }
}

/// Webhook configuration for build events (#105)
#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema, Default)]
#[serde(rename_all = "camelCase")]
pub struct WebhookConfig {
    /// Enable webhooks (default: false)
    #[serde(default)]
    pub enabled: bool,
    /// URL to POST build results to on completion
    #[serde(default)]
    pub on_build: Option<String>,
    /// URL to POST build errors to
    #[serde(default)]
    pub on_error: Option<String>,
    /// Additional headers to send
    #[serde(default)]
    pub headers: std::collections::HashMap<String, String>,
    /// Optional HMAC-SHA256 secret for signing webhook payloads
    #[serde(default)]
    pub secret: Option<String>,
}

/// i18n configuration for locale-aware bundling (#106)
#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct I18nConfig {
    /// Enable i18n-aware bundling (default: false)
    #[serde(default)]
    pub enabled: bool,
    /// Supported locales (e.g., ["en", "fr", "ja"])
    #[serde(default)]
    pub locales: Vec<String>,
    /// Default locale (default: "en")
    #[serde(default = "default_locale")]
    pub default_locale: String,
    /// Message file pattern (default: "./messages.${locale}.json")
    #[serde(default = "default_message_pattern")]
    pub message_pattern: String,
    /// Enable compile-time i18n key extraction from t('key') calls (#13)
    #[serde(default)]
    pub extract: bool,
}

impl Default for I18nConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            locales: Vec::new(),
            default_locale: default_locale(),
            message_pattern: default_message_pattern(),
            extract: false,
        }
    }
}

fn default_locale() -> String {
    "en".to_string()
}

fn default_message_pattern() -> String {
    "./messages.${locale}.json".to_string()
}

/// CSS configuration for RTL auto-generation (#107), dark mode (#67),
/// custom property optimization (#68), scoped CSS (#69)
#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct CssConfig {
    /// RTL CSS generation mode: "auto", "manual", "off" (default: "off")
    #[serde(default = "default_rtl_mode")]
    pub rtl: String,
    /// Dark mode generation strategy: "auto", "extract", "off" (default: "off")
    /// #67 — auto-generate dark mode variants from prefers-color-scheme
    #[serde(default = "default_dark_mode")]
    pub dark_mode: String,
    /// Optimize CSS custom properties: inline static vars, remove unused (default: true in production)
    /// #68 — detect and inline static custom properties, remove unused :root variables
    #[serde(default)]
    pub optimize_custom_properties: bool,
    /// Minify CSS custom property names in production (default: false)
    /// #68 — shortens --my-color to --a etc.
    #[serde(default)]
    pub minify_custom_property_names: bool,
    /// Scoped CSS strategy: "attribute", "modules", "off" (default: "off")
    /// #69 — data-v-xxxxx attribute-based scoping like Vue for React components
    #[serde(default = "default_scoped_css")]
    pub scoped: String,
    /// Remove selectors naming a class that appears nowhere in the build's
    /// JavaScript or HTML (default: false). Risky: class names assembled at
    /// runtime (`"btn-" + kind`) look unused and their rules are dropped.
    /// Turn on only when every class name is written out in full.
    #[serde(default)]
    pub remove_unused_selectors: bool,
    /// Directory (relative to the project root) of finished stylesheets that
    /// replace project CSS files: when it holds `app/globals.css`, that text is
    /// used for the project's `app/globals.css`. PledgeStack writes the real
    /// Tailwind compiler's output there (default: none)
    #[serde(default)]
    pub precompiled_dir: Option<String>,
}

impl CssConfig {
    /// The finished stylesheet for `path`, when `css.precompiledDir` holds one.
    pub fn precompiled(&self, root: &std::path::Path, path: &std::path::Path) -> Option<Vec<u8>> {
        let dir = self.precompiled_dir.as_deref().filter(|d| !d.is_empty())?;
        if !path
            .extension()
            .is_some_and(|e| e.eq_ignore_ascii_case("css"))
        {
            return None;
        }
        let strip = |p: &std::path::Path| crate::normalize_path(p);
        let canonical = |p: &std::path::Path| {
            std::fs::canonicalize(p)
                .map(|c| strip(&c))
                .unwrap_or_else(|_| strip(p))
        };
        let (root_c, file) = (canonical(root), canonical(path));
        let rel = file
            .strip_prefix(root_c.trim_end_matches('/'))?
            .strip_prefix('/')?;
        std::fs::read(root.join(dir).join(rel)).ok()
    }
}

impl Default for CssConfig {
    fn default() -> Self {
        Self {
            precompiled_dir: None,
            remove_unused_selectors: false,
            rtl: default_rtl_mode(),
            dark_mode: default_dark_mode(),
            optimize_custom_properties: false,
            minify_custom_property_names: false,
            scoped: default_scoped_css(),
        }
    }
}

fn default_rtl_mode() -> String {
    "off".to_string()
}

fn default_dark_mode() -> String {
    "off".to_string()
}

fn default_scoped_css() -> String {
    "off".to_string()
}

/// Accessibility linting configuration (#108)
#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct A11yConfig {
    /// Enable a11y linting during build (default: false)
    #[serde(default)]
    pub enabled: bool,
    /// Fail build on a11y errors (default: true)
    #[serde(default = "default_true")]
    pub fail_on_error: bool,
    /// Check for missing alt attributes on images
    #[serde(default = "default_true")]
    pub check_alt: bool,
    /// Check for ARIA labels on interactive elements
    #[serde(default = "default_true")]
    pub check_aria: bool,
    /// Check for sufficient color contrast
    #[serde(default)]
    pub check_contrast: bool,
}

impl Default for A11yConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            fail_on_error: true,
            check_alt: true,
            check_aria: true,
            check_contrast: false,
        }
    }
}

/// Build-time string encryption configuration (#109)
#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema, Default)]
#[serde(rename_all = "camelCase")]
pub struct EncryptConfig {
    /// Enable string encryption (default: false)
    #[serde(default)]
    pub enabled: bool,
    /// Keys to encrypt (from process.env or define)
    #[serde(default)]
    pub keys: Vec<String>,
    /// Encryption key (32-byte hex string). If not set, generated at build time.
    #[serde(default)]
    pub key: Option<String>,
}

/// Bundle size budget configuration (#102)
#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema, Default)]
#[serde(rename_all = "camelCase")]
pub struct BudgetConfig {
    /// Enable budget checking (default: false)
    #[serde(default)]
    pub enabled: bool,
    /// Maximum total bundle size in bytes (0 = no limit)
    #[serde(default)]
    pub max_bundle_size: usize,
    /// Maximum per-chunk size in bytes (0 = no limit)
    #[serde(default)]
    pub max_chunk_size: usize,
    /// Maximum number of chunks (0 = no limit)
    #[serde(default)]
    pub max_chunk_count: usize,
    /// Per-entry-point budgets (entry name → max bytes)
    #[serde(default)]
    pub entry_budgets: std::collections::HashMap<String, usize>,
}

impl Default for PledgeConfig {
    fn default() -> Self {
        let entry =
            Self::default_entry(&std::env::current_dir().unwrap_or_else(|_| PathBuf::from(".")))
                .unwrap_or_else(|| "src/index.tsx".to_string());
        Self {
            entry: vec![entry],
            out_dir: PathBuf::from(".pledge"),
            root: PathBuf::from("."),
            mode: BuildMode::Development,
            framework: Framework::Auto,
            alias: vec![],
            extensions: vec![
                ".tsx".to_string(),
                ".ts".to_string(),
                ".jsx".to_string(),
                ".js".to_string(),
                ".mjs".to_string(),
                ".json".to_string(),
                ".css".to_string(),
            ],
            cache: CacheConfig::default(),
            dev_server: DevServerConfig::default(),
            source_maps: true,
            source_maps_explicit: false,
            entry_explicit: false,
            resolve_alias: vec![],
            resolve: None,
            optimize: None,
            proxy: vec![],
            profile: false,
            output_format: OutputFormat::Esm,
            conditions: vec!["browser".to_string(), "import".to_string()],
            env_prefix: vec!["PLEDGE_".to_string()],
            env_dts: true,
            html_entry: None,
            compress_gzip: false,
            compress_brotli: false,
            image: ImageConfig::default(),
            edge_target: None,
            plugins: vec![],
            plugin_security: PluginSecurityConfig::default(),
            library: None,
            https: None,
            server_entry: None,
            node_polyfills: false,
            define: std::collections::HashMap::new(),
            watch: WatchConfig::default(),
            build: BuildConfig::default(),
            css_preprocessor: CssPreprocessorConfig::default(),
            templates: TemplateConfig::default(),
            languages: LanguageConfig::default(),
            target: TargetConfig::default(),
            test: TestConfig::default(),
            app_dir: None,
            webhooks: WebhookConfig::default(),
            i18n: I18nConfig::default(),
            css: CssConfig::default(),
            a11y: A11yConfig::default(),
            encrypt: EncryptConfig::default(),
            budgets: BudgetConfig::default(),
            sw: None,
            exports: None,
            presets: vec![],
            transform_pipeline: None,
            workspaces: None,
            security: None,
            base: default_base(),
            strict: false,
        }
    }
}

impl PledgeConfig {
    /// Get the normalized base path (always ends with /).
    /// e.g., "my-app" -> "/my-app/", "/" -> "/". A CDN address and `./`
    /// (assets next to the page) stay what they are.
    pub fn base_path(&self) -> String {
        let base = self.base.trim();
        if base.is_empty() || base == "/" {
            return "/".to_string();
        }
        let mut result = String::new();
        let elsewhere = ["./", "http://", "https://"];
        if !base.starts_with('/') && base != "." && !elsewhere.iter().any(|p| base.starts_with(p)) {
            result.push('/');
        }
        result.push_str(base);
        if !result.ends_with('/') {
            result.push('/');
        }
        result
    }

    /// Prefix an asset path with the base path.
    /// e.g., base="/my-app/", asset="js/index.js" -> "/my-app/js/index.js"
    /// e.g., base="/", asset="js/index.js" -> "/js/index.js"
    pub fn asset_url(&self, asset: &str) -> String {
        let base = self.base_path();
        let asset = asset.trim_start_matches('/');
        if base == "/" {
            format!("/{}", asset)
        } else {
            format!("{}{}", base, asset)
        }
    }

    /// Normalize config by merging nested `resolve` and `optimize` objects into flat fields.
    /// This allows both flat (top-level) and nested (pledge.json-style) config formats.
    pub fn normalize(&mut self) {
        if let Some(ref resolve) = self.resolve {
            if !resolve.alias.is_empty() && self.resolve_alias.is_empty() {
                self.resolve_alias = resolve
                    .alias
                    .iter()
                    .map(|(from, to)| PathAlias {
                        from: from.clone(),
                        to: to.clone(),
                    })
                    .collect();
                // `resolve.alias` is a HashMap: give the list a fixed order
                // (longest prefix first, so `@/a/b` wins over `@/a`). A random
                // order changed the reproducible config hash on every build.
                self.resolve_alias.sort_by(|a, b| {
                    b.from
                        .len()
                        .cmp(&a.from.len())
                        .then_with(|| a.from.cmp(&b.from))
                });
            }
            if !resolve.extensions.is_empty() && self.extensions.is_empty() {
                self.extensions = resolve.extensions.clone();
            }
            if !resolve.conditions.is_empty() && self.conditions.len() <= 2 {
                self.conditions = resolve.conditions.clone();
            }
        }
        // `optimize.splitChunks: false` also keeps `import()` in one file.
        if let Some(ref opt) = self.optimize
            && opt.split_chunks == Some(false)
        {
            self.build.inline_dynamic_imports = true;
        }
        self.apply_security_preset();
    }

    /// Whether the strict preset is in force — from config OR from
    /// `PLEDGE_SECURITY_PRESET=strict` (the PledgeStack passthrough env:
    /// `security: "strict"` in pledge.config propagates to every spawned
    /// pledgepack process). The env var can only RAISE a deployment to
    /// strict, never lower a file-configured strict back to standard.
    pub fn is_security_strict(&self) -> bool {
        let file_strict = self
            .security
            .as_ref()
            .is_some_and(|s| s.preset.eq_ignore_ascii_case("strict"));
        let env_strict =
            std::env::var("PLEDGE_SECURITY_PRESET").is_ok_and(|v| v.eq_ignore_ascii_case("strict"));
        file_strict || env_strict
    }

    /// Apply `security: { preset: "strict" }` — tighten the derived
    /// configuration to the hardened set. Per-field settings may only be
    /// stricter than the preset, never weaker; known-dangerous combinations
    /// are rejected loudly rather than silently overridden.
    fn apply_security_preset(&mut self) {
        if !self.is_security_strict() {
            return;
        }
        let sec = self.security.get_or_insert_with(SecurityConfig::default);
        sec.sri = true;
        sec.secret_scan = true;
        if sec.csp == "off" {
            sec.csp = "auto".to_string();
        }
        // Source maps must not ship `sourcesContent` — it embeds every
        // original source file verbatim.
        if self.build.source_map_mode != "nosources" {
            tracing::warn!(
                "security preset 'strict': sourceMapMode '{}' → 'nosources' \
                 (sourcesContent leaks original sources)",
                self.build.source_map_mode
            );
            self.build.source_map_mode = "nosources".to_string();
        }
        if !self.plugin_security.require_signed {
            tracing::warn!(
                "security preset 'strict': pluginSecurity.requireSigned forced to true — \
                 unsigned plugins are refused"
            );
            self.plugin_security.require_signed = true;
        }
        if self.env_prefix.is_empty() || self.env_prefix.iter().any(|p| p.is_empty()) {
            tracing::warn!(
                "security preset 'strict': env_prefix is empty — ALL environment \
                 variables would be bundled; restricting to [\"PLEDGE_\"]"
            );
            self.env_prefix = vec!["PLEDGE_".to_string()];
        }
    }

    /// SECURITY-100 goal 98: under `security.preset = "strict"` the remote
    /// cache's insecure escape hatches are refused outright — they exist
    /// for dev/debugging and must not be reachable in a strict deployment.
    /// Called at build start; a violation is a hard error, not a warning.
    /// SECURITY-100 #98 (decision: explicit acknowledgement, not "ignore"):
    /// under `strict`, unsigned plugins are refused and the plugin
    /// capability allowlist may only widen to a high-risk capability that is
    /// also listed in `plugin_security.acknowledge_capabilities`.
    pub fn validate_strict_plugin_policy(&self) -> anyhow::Result<()> {
        if !self.is_security_strict() {
            return Ok(());
        }
        let p = &self.plugin_security;
        if !p.require_signed {
            anyhow::bail!(
                "security preset 'strict': plugin_security.require_signed = false is refused — \
                 unsigned plugins run inside the build"
            );
        }
        let unacknowledged: Vec<&str> = p
            .allow_capabilities
            .iter()
            .filter(|c| crate::plugin_system::PluginCapability::parse(c).is_high_risk())
            .filter(|c| !p.acknowledge_capabilities.contains(c))
            .map(String::as_str)
            .collect();
        if !unacknowledged.is_empty() {
            anyhow::bail!(
                "security preset 'strict': plugin_security.allow_capabilities grants high-risk \
                 {} without acknowledgement — list them in \
                 plugin_security.acknowledge_capabilities to confirm",
                unacknowledged.join(", ")
            );
        }
        Ok(())
    }

    pub fn validate_strict_remote_policy(&self) -> anyhow::Result<()> {
        self.validate_strict_plugin_policy()?;
        if !self.is_security_strict() || !self.cache.remote.enabled {
            return Ok(());
        }
        let r = &self.cache.remote;
        if r.allow_unsigned {
            anyhow::bail!(
                "security preset 'strict': remoteCache.allowUnsigned is refused — \
                 unsigned cache entries let a compromised endpoint inject code \
                 into your build. Sign entries (PLEDGE_CACHE_SIGN_KEY) instead."
            );
        }
        if r.allow_insecure_http {
            anyhow::bail!(
                "security preset 'strict': remoteCache.allowInsecureHttp is refused — \
                 cache entries over plain HTTP can be rewritten on the wire."
            );
        }
        if r.endpoint.starts_with("http://") {
            anyhow::bail!(
                "security preset 'strict': remoteCache.endpoint '{}' is plain HTTP — \
                 use an https:// endpoint.",
                r.endpoint
            );
        }
        Ok(())
    }

    /// The entry of a project that names none, by convention.
    pub fn default_entry(root: &Path) -> Option<String> {
        [
            "app/entry",
            "src/app/entry",
            "src/index",
            "src/main",
            "index",
            "main",
        ]
        .iter()
        .flat_map(|stem| ["tsx", "ts", "jsx", "js"].map(|ext| format!("{stem}.{ext}")))
        .find(|entry| root.join(entry).is_file())
    }

    /// The project's page: `html_entry`, else `index.html` in the base folder
    /// (`app/`, `src/app/`, `src/`), else the one in the root.
    pub fn html_page(&self) -> Option<PathBuf> {
        if let Some(entry) = &self.html_entry {
            return Some(self.root.join(entry)).filter(|p| p.is_file());
        }
        self.resolve_base_dir()
            .into_iter()
            .map(|base| self.root.join(base).join("index.html"))
            .chain([self.root.join("index.html")])
            .find(|p| p.is_file())
    }

    /// Resolve the app directory for file-based routing.
    /// If `app_dir` is explicitly set, use that.
    /// Otherwise auto-detect in priority order:
    ///   1. app/ at project root (Next.js convention)
    ///   2. src/app/ inside src
    pub fn resolve_app_dir(&self) -> Option<String> {
        if let Some(dir) = &self.app_dir {
            return Some(dir.clone());
        }
        let root_app = self.root.join("app");
        let src_app = self.root.join("src").join("app");
        if root_app.is_dir() {
            Some("app".to_string())
        } else if src_app.is_dir() {
            Some("src/app".to_string())
        } else {
            None
        }
    }

    /// Resolve the source directory for non-app projects.
    /// Returns the base directory containing components/, lib/, etc.
    /// Priority: src/ if it exists, otherwise project root.
    pub fn resolve_src_dir(&self) -> String {
        if self.root.join("src").is_dir() {
            "src".to_string()
        } else {
            ".".to_string()
        }
    }

    /// Detect the project structure convention.
    /// Returns the base directory for index.html and module resolution.
    /// Priority: app/ → src/app/ → src/ → root
    pub fn resolve_base_dir(&self) -> Option<String> {
        let root_app = self.root.join("app");
        let src_app = self.root.join("src").join("app");
        let src_dir = self.root.join("src");

        if root_app.is_dir() {
            Some("app".to_string())
        } else if src_app.is_dir() {
            Some("src/app".to_string())
        } else if src_dir.is_dir() {
            Some("src".to_string())
        } else {
            None
        }
    }

    /// Load config from pledge.config.ts, pledge.config.js, pledge.config.json, pledge.json, or defaults
    /// Supports TypeScript config files by extracting the JSON-like config object.
    pub fn load(root: &Path) -> anyhow::Result<Self> {
        Ok(Self::load_checked(root)?.0)
    }

    /// The supported config files (ROADMAP goal 30): one config object,
    /// described by one schema (`.pp-schema.json`, types in `index.d.ts`),
    /// written either as JSON (`pledge.json`, what PledgeStack generates) or
    /// as that same object literal in `pledge.config.ts`.
    pub const CONFIG_FILES: [&'static str; 2] = ["pledge.config.ts", "pledge.json"];

    /// Older config file names that still load, with a deprecation warning,
    /// and what `pledge migrate` renames each to (ROADMAP goals 30, 197).
    pub const LEGACY_CONFIG_FILES: [(&'static str, &'static str); 4] = [
        ("pledge.config.js", "pledge.config.ts"),
        ("pledge.config.mjs", "pledge.config.ts"),
        ("pledge.config.json", "pledge.json"),
        (".pledge.json", "pledge.json"),
    ];

    /// Every network endpoint a build may contact, all declared in config
    /// (ROADMAP goal 40). Empty for an offline build.
    pub fn network_inputs(&self) -> Vec<String> {
        if self.build.offline {
            return Vec::new();
        }
        let mut out = Vec::new();
        if self.cache.enabled && self.cache.remote.enabled {
            out.push(format!("remote cache {}", self.cache.remote.endpoint));
        }
        if self.webhooks.enabled {
            for url in [&self.webhooks.on_build, &self.webhooks.on_error]
                .into_iter()
                .flatten()
            {
                out.push(format!("webhook {url}"));
            }
        }
        out
    }

    /// The deprecation warning for a legacy config file name, if `path` is one.
    pub fn legacy_config_warning(path: &Path) -> Option<String> {
        let name = path.file_name()?.to_string_lossy().into_owned();
        Self::LEGACY_CONFIG_FILES
            .iter()
            .find(|(old, _)| *old == name)
            .map(|(old, new)| {
                format!(
                    "{old} is deprecated: the supported config files are pledge.config.ts and \
                     pledge.json. Rename it to {new} (`pledge migrate` does this)"
                )
            })
    }

    /// The config file [`load`](Self::load) would read for `root`, if any.
    pub fn find_config_file(root: &Path) -> Option<PathBuf> {
        [
            "pledge.config.ts",
            "pledge.config.js",
            "pledge.config.mjs",
            "pledge.json",
            "pledge.config.json",
            ".pledge.json",
        ]
        .iter()
        .map(|f| root.join(f))
        .find(|p| p.exists())
    }

    /// [`load`](Self::load) plus config-file diagnostics: unknown / misspelled
    /// keys (with did-you-mean suggestions computed against the generated JSON
    /// schema). The returned issues are advisory; callers decide whether they
    /// are warnings or (under `strict`) errors.
    pub fn load_checked(
        root: &Path,
    ) -> anyhow::Result<(Self, Vec<crate::config_validate::ValidationError>)> {
        match Self::find_config_file(root) {
            Some(path) => Self::load_file_checked(&path),
            None => {
                let mut config = Self::default();
                config.dev_server.any_port = true;
                Ok((config, Vec::new()))
            }
        }
    }

    /// Load one explicit config file (`.ts`/`.js`/`.mjs`/`.cjs` or JSON) and
    /// report unknown keys.
    pub fn load_file_checked(
        path: &Path,
    ) -> anyhow::Result<(Self, Vec<crate::config_validate::ValidationError>)> {
        let content = std::fs::read_to_string(path).map_err(|e| match e.kind() {
            std::io::ErrorKind::NotFound => {
                anyhow::anyhow!("Config file not found: {}", crate::display_path(path))
            }
            _ => anyhow::anyhow!("Cannot read {}: {e}", crate::display_path(path)),
        })?;
        let is_json = path.extension().is_some_and(|e| e == "json")
            || path
                .file_name()
                .is_some_and(|n| n.to_string_lossy().ends_with(".pledge.json"));
        let content = content.trim_start_matches('\u{feff}').to_string();
        let shown = path.file_name().map_or_else(
            || crate::display_path(path),
            |n| n.to_string_lossy().into_owned(),
        );
        let config = if is_json {
            // Comments and trailing commas are welcome, as in tsconfig.json.
            let value: serde_json::Value = json5::from_str(&content).map_err(|e| {
                anyhow::anyhow!("Failed to parse {shown}: {}", e.to_string().trim())
            })?;
            Self::from_config_value(value, &shown)?
        } else {
            Self::from_config_module(&content, &shown)?
        };
        let raw = Self::raw_config_value(&content, path).map(with_source_map_names);
        let issues = raw
            .as_ref()
            .map(crate::config_validate::find_unknown_fields)
            .unwrap_or_default();
        if let Some(v) = raw.as_ref() {
            Self::validate_raw_input(v).map_err(|e| anyhow::anyhow!("{}: {e}", path.display()))?;
        }
        let mut config = config;
        config.source_maps_explicit = raw.as_ref().is_some_and(|v| {
            ["sourceMaps", "source_maps"]
                .iter()
                .any(|k| v.get(k).is_some())
        });
        config.entry_explicit = raw.as_ref().is_some_and(|v| v.get("entry").is_some());
        config.dev_server.any_port = raw.as_ref().is_some_and(|v| {
            ["devServer", "dev_server"]
                .iter()
                .all(|k| v.get(k).is_none_or(|d| d.get("port").is_none()))
        });
        config.apply_security_preset();
        Ok((config, issues))
    }

    /// Input checks on the raw config object (SECURITY-100 #65, #66;
    /// ROADMAP goal 73): no `__proto__`/`constructor`/`prototype` key at
    /// any depth (they poison JS-side deep merges of the same object), and
    /// every `define` value is JSON text — the documented contract — so a
    /// define can never inject a statement into emitted code.
    pub fn validate_raw_input(raw: &serde_json::Value) -> anyhow::Result<()> {
        if let Some(at) = crate::policy::find_prototype_key(raw, "") {
            anyhow::bail!("prototype key `{at}` is not allowed in config");
        }
        // Removed keys (ROADMAP goals 26, 197): an error, never silently
        // ignored; `pledge migrate` removes them.
        for (key, version, what) in crate::migrate::RETIRED_KEYS {
            if raw.get(*key).is_some() {
                anyhow::bail!(
                    "`{key}` was removed in pledgepack {version}: {what} is no longer built in. \
                     Remove the key (`pledge migrate` does this for JSON configs)"
                );
            }
        }
        if let Some(define) = raw.get("define").and_then(|d| d.as_object()) {
            for (k, v) in define {
                let ok = match v {
                    serde_json::Value::String(s) => {
                        serde_json::from_str::<serde_json::Value>(s).is_ok()
                    }
                    serde_json::Value::Object(_) | serde_json::Value::Array(_) => false,
                    _ => true,
                };
                if !ok {
                    anyhow::bail!(
                        "define.{k} must be a JSON value written as a string \
                         (e.g. '\"production\"', 'true', '42'), got {v}"
                    );
                }
            }
        }
        // SECURITY-100 #64: service-worker URL patterns run in the browser's
        // backtracking regex engine; only linear-time-safe ones are accepted.
        if let Some(rules) = raw
            .get("sw")
            .and_then(|s| s.get("caching"))
            .and_then(|c| c.as_array())
        {
            for (i, rule) in rules.iter().enumerate() {
                let pattern = rule.get("pattern").and_then(|p| p.as_str()).unwrap_or("");
                if let Err(e) = crate::service_worker::safe_pattern_source(pattern) {
                    anyhow::bail!("sw.caching[{i}].pattern `{pattern}`: {e}");
                }
                let strategy = rule.get("strategy").and_then(|p| p.as_str()).unwrap_or("");
                if !matches!(
                    strategy,
                    "cache-first"
                        | "network-first"
                        | "stale-while-revalidate"
                        | "network-only"
                        | "cache-only"
                ) {
                    anyhow::bail!(
                        "sw.caching[{i}].strategy `{strategy}` is not one of cache-first, \
                         network-first, stale-while-revalidate, network-only, cache-only"
                    );
                }
            }
        }
        // SECURITY-100 #68: locale names and the message pattern become
        // file paths and import strings.
        if let Some(i18n) = raw.get("i18n")
            && let Ok(cfg) = serde_json::from_value::<I18nConfig>(i18n.clone())
            && (cfg.enabled || i18n.get("locales").is_some())
        {
            crate::i18n::validate_i18n_config(&cfg).map_err(|e| anyhow::anyhow!("i18n: {e}"))?;
        }
        // Goal 148: image optimization is an optional feature.
        #[cfg(not(feature = "images"))]
        if raw
            .get("image")
            .and_then(|i| i.get("enabled"))
            .and_then(|v| v.as_bool())
            == Some(true)
        {
            anyhow::bail!(
                "image.enabled: image optimization is not built into this pledgepack binary \
                 (an optional feature since 0.5.0). Install a build with it \
                 (`cargo install --git \
         https://github.com/pledgeandgrow/pledgepack pledgepack-cli --features images`), or remove `image.enabled`"
            );
        }
        // SECURITY-100 #69: `base` is interpolated into emitted HTML and URLs.
        if let Some(base) = raw.get("base").and_then(|b| b.as_str()) {
            validate_base(base)?;
        }
        Ok(())
    }

    /// The config file's top-level object as a raw JSON value (nothing dropped
    /// by deserialization), or `None` when it cannot be read statically.
    pub fn raw_config_value(content: &str, path: &Path) -> Option<serde_json::Value> {
        let is_json = path.extension().is_some_and(|e| e == "json");
        if is_json {
            return json5::from_str(content).ok();
        }
        let name = path
            .file_name()
            .map(|n| n.to_string_lossy().to_string())
            .unwrap_or_else(|| "pledge.config.ts".to_string());
        crate::js_config::eval_config_module(content, &name).ok()
    }

    /// The config a value describes, or an error that names the setting that
    /// does not fit.
    fn from_config_value(value: serde_json::Value, file: &str) -> anyhow::Result<Self> {
        let value = with_source_map_names(value);
        let failure = |v: &serde_json::Value| {
            serde_json::from_value::<PledgeConfig>(v.clone())
                .err()
                .map(|e| e.to_string())
        };
        let Some(why) = failure(&value) else {
            return Ok(serde_json::from_value(value)?);
        };
        // Follow the one member that fails the same way on its own.
        let mut path: Vec<String> = Vec::new();
        let mut at = &value;
        while let Some(map) = at.as_object() {
            let found = map.iter().find(|(key, inner)| {
                let mut alone = serde_json::json!({ key.as_str(): inner });
                for outer in path.iter().rev() {
                    alone = serde_json::json!({ outer.as_str(): alone });
                }
                failure(&alone).as_deref() == Some(why.as_str())
            });
            let Some((key, inner)) = found else { break };
            path.push(key.clone());
            at = inner;
        }
        if path.is_empty() {
            anyhow::bail!("Failed to parse {file}: {why}");
        }
        anyhow::bail!("Failed to parse {file}: `{}`: {why}", path.join("."))
    }

    /// The config a `pledge.config.ts`/`.js` exports. The file is read, never
    /// run.
    fn from_config_module(content: &str, file: &str) -> anyhow::Result<Self> {
        let value = match crate::js_config::eval_config_module(content, file) {
            Ok(value) => value,
            // A bare object, or an export this does not know.
            Err(e) => {
                return Self::parse_ts_config(content)
                    .map_err(|_| anyhow::anyhow!("Failed to parse {file}: {e}"));
            }
        };
        if let Some((at, text)) = crate::js_config::find_dynamic(&value, "") {
            anyhow::bail!(
                "Failed to parse {file}: `{at}` is `{text}`. pledgepack reads this file without \
                 running it, so the value must be written out here"
            );
        }
        Self::from_config_value(value, file)
    }

    /// Parse a TypeScript/JS config file by extracting the config object.
    /// Handles `export default defineConfig({...})`, `export default {...}`, `module.exports = {...}`.
    pub fn parse_ts_config(content: &str) -> anyhow::Result<Self> {
        // Try to extract the config object from common patterns:
        // 1. export default defineConfig({...})
        // 2. export default {...}
        // 3. module.exports = {...}
        let trimmed = content.trim();

        // Find the first '{' after 'defineConfig' or 'export default' or 'module.exports'
        let config_start = if let Some(pos) = trimmed.find("defineConfig") {
            // Find the opening brace after defineConfig
            trimmed[pos..].find('{').map(|p| pos + p)
        } else if let Some(pos) = trimmed.find("export default") {
            trimmed[pos..].find('{').map(|p| pos + p)
        } else if let Some(pos) = trimmed.find("module.exports") {
            trimmed[pos..].find('{').map(|p| pos + p)
        } else {
            trimmed.find('{')
        };

        let start = config_start.ok_or_else(|| {
            anyhow::anyhow!("Could not find config object in pledge.config.ts/js")
        })?;

        // Find matching closing brace (account for nested braces)
        let mut depth = 0i32;
        let mut end = start;
        let bytes = trimmed.as_bytes();
        let mut in_string = false;
        let mut string_char = b' ';
        let mut escaped = false;
        // Comments are skipped: a quote or brace in one (`// this process's
        // memory`, as in PledgeStack's default template) is not syntax.
        let mut in_line_comment = false;
        let mut in_block_comment = false;
        let mut block_open = 0usize;

        for (i, &b) in bytes.iter().enumerate().skip(start) {
            if in_line_comment {
                if b == b'\n' {
                    in_line_comment = false;
                }
                continue;
            }
            if in_block_comment {
                if b == b'/' && i >= block_open + 3 && bytes[i - 1] == b'*' {
                    in_block_comment = false;
                }
                continue;
            }
            if escaped {
                escaped = false;
                continue;
            }
            if b == b'\\' {
                escaped = true;
                continue;
            }
            if !in_string && b == b'/' {
                match bytes.get(i + 1) {
                    Some(b'/') => {
                        in_line_comment = true;
                        continue;
                    }
                    Some(b'*') => {
                        in_block_comment = true;
                        block_open = i;
                        continue;
                    }
                    _ => {}
                }
            }
            if in_string {
                if b == string_char {
                    in_string = false;
                }
                continue;
            }
            if b == b'"' || b == b'\'' || b == b'`' {
                in_string = true;
                string_char = b;
                continue;
            }
            if b == b'{' {
                depth += 1;
            } else if b == b'}' {
                depth -= 1;
                if depth == 0 {
                    end = i + 1;
                    break;
                }
            }
        }

        let json_str = &trimmed[start..end];

        // Convert TS/JS object syntax to valid JSON:
        // - Remove trailing commas
        // - Convert unquoted keys to quoted keys
        // - Remove JS comments
        let json_str = Self::js_object_to_json(json_str);

        let config: PledgeConfig = serde_json::from_str(&json_str)
            .map_err(|e| anyhow::anyhow!("Failed to parse pledge.config.ts/js: {}", e))?;

        Ok(config)
    }

    /// Convert JavaScript/TypeScript object literal syntax to valid JSON.
    ///
    /// Uses the `json5` crate, which natively handles JS/TS object literal
    /// syntax that standard JSON does not allow:
    ///   - `//` and `/* */` comments
    ///   - Trailing commas
    ///   - Unquoted object keys
    ///   - Single-quoted strings
    ///
    /// The input is parsed into a `serde_json::Value` and re-serialized as
    /// canonical JSON so the downstream `serde_json::from_str` deserializer
    /// receives strict JSON.
    fn js_object_to_json(input: &str) -> String {
        match json5::from_str::<serde_json::Value>(input) {
            Ok(value) => value.to_string(),
            Err(e) => {
                tracing::warn!("Failed to parse config object as JSON5: {}", e);
                // Fall back to the raw input — serde_json::from_str will then
                // produce a precise error pointing at the offending syntax.
                input.to_string()
            }
        }
    }
}

// PR-100 goal 91: `strip_comments_string_aware` and
// `convert_quotes_string_aware` were removed from here — both were
// hand-written JS-comment/quote normalizers superseded by the `json5` crate
// (see `js_object_to_json` above) and had zero remaining call sites.

// ─── Feature 113: Service worker caching config ───────────────────────

/// Service worker caching configuration (#113)
#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct SwCachingConfig {
    /// Per-route caching rules
    #[serde(default)]
    pub caching: Vec<SwCacheRule>,
    /// Cache name prefix (default: "pledge-sw")
    #[serde(default = "default_sw_cache_name")]
    pub cache_name: String,
    /// Offline fallback page
    #[serde(default)]
    pub offline_fallback: Option<String>,
}

/// A single service worker caching rule
#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
pub struct SwCacheRule {
    /// URL pattern to match (e.g., "/api/*")
    #[serde(default)]
    pub pattern: String,
    /// Caching strategy: "cache-first", "network-first", "stale-while-revalidate"
    #[serde(default)]
    pub strategy: String,
}

fn default_sw_cache_name() -> String {
    "pledge-sw".to_string()
}

impl Default for SwCachingConfig {
    fn default() -> Self {
        Self {
            caching: vec![],
            cache_name: default_sw_cache_name(),
            offline_fallback: None,
        }
    }
}

// ─── Feature 119: Conditional exports config ──────────────────────────

/// Conditional exports resolution configuration (#119)
#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema, Default)]
#[serde(rename_all = "camelCase")]
pub struct ExportsConfig {
    /// Additional conditions for package.json exports resolution
    /// e.g., ["production", "browser"] to prefer production/browser entry points
    #[serde(default)]
    pub conditions: Vec<String>,
}

// ─── Feature 94: Plugin preset config ────────────────────────────────

/// Plugin preset definition (#94)
/// A preset bundles plugins and config defaults for a specific ecosystem
#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct PluginPreset {
    /// Preset name (e.g., "react", "tailwind", "solid")
    pub name: String,
    /// Plugins to apply (paths or package names)
    #[serde(default)]
    pub plugins: Vec<String>,
    /// Config defaults to merge
    #[serde(default)]
    pub config_defaults: serde_json::Value,
    /// Description
    #[serde(default)]
    pub description: String,
}

// ─── Feature 97: Custom transformer pipeline config ──────────────────

/// Custom transformer pipeline configuration (#97)
/// Allows inserting custom transform steps at any point in the pipeline
#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema, Default)]
#[serde(rename_all = "camelCase")]
pub struct TransformPipelineConfig {
    /// Ordered list of transform steps
    /// Built-in steps: "oxc", "minify", "tree-shake"
    /// Custom steps: plugin name or path to WASM/JS transformer
    #[serde(default)]
    pub pipeline: Vec<String>,
    /// Whether to replace the default pipeline entirely (true) or insert into it (false)
    #[serde(default)]
    pub replace_default: bool,
}

// ─── Feature 98-100: Workspace configuration ─────────────────────────

/// Workspace configuration for monorepo support (#98, #99, #100)
#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct WorkspaceConfig {
    /// Enable workspace-aware resolution (default: true when workspaces is set)
    #[serde(default = "default_true")]
    pub enabled: bool,
    /// Custom workspace root path (default: auto-detect from package.json)
    #[serde(default)]
    pub root: Option<PathBuf>,
    /// Enable cross-package HMR (#99) — propagate HMR across workspace packages
    #[serde(default = "default_true")]
    pub cross_package_hmr: bool,
    /// Share build cache at workspace root (#100)
    /// Cache directory will be placed at workspace root .pledge/ instead of per-package
    #[serde(default = "default_true")]
    pub shared_cache: bool,
}

impl Default for WorkspaceConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            root: None,
            cross_package_hmr: true,
            shared_cache: true,
        }
    }
}

// ─── Feature 81-82: Security config ──────────────────────────────────

/// Security configuration for SRI (#81) and CSP (#82)
#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct SecurityConfig {
    /// Generate Subresource Integrity hashes for script/link tags.
    /// Default: on (ROADMAP goal 37) — set `sri: false` to opt out.
    #[serde(default = "default_true")]
    pub sri: bool,
    /// SRI hash algorithm: `sha256`, `sha384` (default) or `sha512`. A build
    /// policy's `sri` field overrides it (CONTRACT §5).
    #[serde(default = "default_sri_algorithm")]
    pub sri_algorithm: String,
    /// Content Security Policy generation mode: "auto", "strict-dynamic",
    /// "off" (default: "off").
    /// #82 — auto-generate CSP headers from build output, writes _headers file.
    /// "strict-dynamic" (ROADMAP-2 goal 177) replaces the page's script tags
    /// with one hashed bootstrap and emits `'strict-dynamic'`, so the policy
    /// does not list every file.
    #[serde(default = "default_csp_mode")]
    pub csp: String,
    /// Scan emitted client bundles for embedded secrets (private keys,
    /// provider tokens, non-public `.env` values, high-entropy literals).
    /// Default: on — recognized credentials fail the build, entropy-only
    /// findings warn. Set `secretScan: false` to disable.
    #[serde(default = "default_secret_scan")]
    pub secret_scan: bool,
    /// Emit `Cross-Origin-Embedder-Policy: require-corp` + tighten COOP to
    /// `same-origin` in the generated `_headers` (default: false). Enables
    /// cross-origin isolation — required for SharedArrayBuffer — but breaks
    /// embedding third-party resources that don't send CORP themselves.
    #[serde(default)]
    pub coep: bool,
    /// Add `require-trusted-types-for 'script'` to the generated CSP so
    /// browsers refuse raw-string assignments into script sinks
    /// (innerHTML/eval). Requires the app to route DOM writes through a
    /// Trusted Types policy.
    #[serde(default)]
    pub trusted_types: bool,
    /// CSP violation-report endpoint emitted as `report-uri` (e.g.
    /// `/__pledge_csp_report` in dev, or an external collector URL).
    #[serde(default)]
    pub report_uri: Option<String>,
    /// Org-specific credential regexes merged into the secret scanner's
    /// hard-finding tier (SECURITY-100 goal 18) — e.g. an internal token
    /// prefix like `"corp_[a-z0-9]{32}"`.
    #[serde(default)]
    pub secret_patterns: Vec<String>,
    /// Security preset: "standard" (default) or "strict". Under "strict":
    /// SRI is injected, CSP is generated (header file + <meta>), secret
    /// scanning's entropy tier fails the build instead of warning, source
    /// maps ship without `sourcesContent`, signed plugins are mandatory,
    /// emitted HTML may not carry inline `on*=` event handlers, and the
    /// env prefix cannot be empty. Explicit per-field settings may
    /// tighten further but cannot loosen the preset.
    #[serde(default = "default_security_preset")]
    pub preset: String,
}

impl Default for SecurityConfig {
    fn default() -> Self {
        Self {
            sri: true,
            sri_algorithm: default_sri_algorithm(),
            csp: default_csp_mode(),
            secret_scan: true,
            coep: false,
            trusted_types: false,
            report_uri: None,
            secret_patterns: Vec::new(),
            preset: default_security_preset(),
        }
    }
}

fn default_sri_algorithm() -> String {
    "sha384".to_string()
}

fn default_security_preset() -> String {
    "standard".to_string()
}

fn default_secret_scan() -> bool {
    true
}

fn default_csp_mode() -> String {
    "off".to_string()
}

/// Plugin trust policy (`plugin_security` / `pluginSecurity` in config).
///
/// Defaults to **signed plugins required**: every plugin in `plugins` must
/// carry a `<path>.sig.json` sidecar whose Ed25519 signature verifies
/// against one of `trusted_keys` and whose declared capabilities pass the
/// `CapabilityAuditor` policy. Set `require_signed = false` to opt out
/// entirely (unsigned plugins load, no capability audit — documented as
/// insecure, useful for local plugin development).
#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase", default)]
pub struct PluginSecurityConfig {
    /// Require a valid `.sig.json` sidecar from a trusted signer on every
    /// plugin (default: true — unsigned plugins are refused).
    #[serde(default = "default_require_signed", alias = "requireSigned")]
    pub require_signed: bool,

    /// Trusted signer identities → hex-encoded Ed25519 public keys. A
    /// signature only verifies if its `(identity, public_key)` pair is
    /// listed here — with no trusted keys configured and
    /// `require_signed` on, every plugin is refused.
    #[serde(default, alias = "trustedKeys")]
    pub trusted_keys: std::collections::HashMap<String, String>,

    /// Extra capabilities to approve beyond the default policy
    /// (e.g. "fs:write", "network", or custom strings).
    #[serde(default, alias = "allowCapabilities")]
    pub allow_capabilities: Vec<String>,

    /// Extra capabilities to deny beyond the default policy.
    #[serde(default, alias = "denyCapabilities")]
    pub deny_capabilities: Vec<String>,

    /// Under `security.preset = "strict"`, every high-risk entry of
    /// `allow_capabilities` (`fs:write`, `network`, `process:spawn`) must
    /// also be listed here: widening the plugin allowlist is an explicit,
    /// reviewable acknowledgement, never a side effect (SECURITY-100 #98).
    #[serde(default, alias = "acknowledgeCapabilities")]
    pub acknowledge_capabilities: Vec<String>,
}

impl Default for PluginSecurityConfig {
    fn default() -> Self {
        Self {
            require_signed: true,
            trusted_keys: std::collections::HashMap::new(),
            allow_capabilities: Vec::new(),
            deny_capabilities: Vec::new(),
            acknowledge_capabilities: Vec::new(),
        }
    }
}

fn default_require_signed() -> bool {
    true
}

impl PluginSecurityConfig {
    /// Build the verifier + auditor a plugin host should enforce. Returns
    /// `None` for both when `require_signed` is off — the explicit opt-out
    /// disables the whole trust check, exactly like passing no verifier.
    pub fn policy(
        &self,
    ) -> (
        Option<crate::plugin_system::PluginSigningVerifier>,
        Option<crate::plugin_system::CapabilityAuditor>,
    ) {
        if !self.require_signed {
            return (None, None);
        }
        let mut verifier = crate::plugin_system::PluginSigningVerifier::new();
        for (identity, key) in &self.trusted_keys {
            verifier.trust_key(identity, key);
        }
        // SECURITY-100 goal 37: the keyring revocation list is consulted on
        // every verify — a revoked key fails even if still in trusted_keys.
        if let Some(path) = crate::plugin_registry::revocation_list_path()
            && path.is_file()
            && let Ok(n) = verifier.load_revocations(&path)
            && n > 0
        {
            tracing::info!(
                "plugin security: {n} revoked signer key(s) loaded from {}",
                path.display()
            );
        }
        let mut auditor = crate::plugin_system::CapabilityAuditor::new();
        for cap in &self.allow_capabilities {
            auditor.approve(crate::plugin_system::PluginCapability::parse(cap));
        }
        for cap in &self.deny_capabilities {
            auditor.deny(crate::plugin_system::PluginCapability::parse(cap));
        }
        (Some(verifier), Some(auditor))
    }
}

#[cfg(test)]
mod base_path_tests {
    use super::*;

    #[test]
    fn test_base_path_default() {
        let config = PledgeConfig::default();
        assert_eq!(config.base_path(), "/");
    }

    #[test]
    #[allow(clippy::field_reassign_with_default)]
    fn test_base_path_on_a_cdn_or_next_to_the_page() {
        let mut config = PledgeConfig {
            base: "https://cdn.test/app".into(),
            ..Default::default()
        };
        assert_eq!(config.asset_url("a.js"), "https://cdn.test/app/a.js");
        config.base = "./".into();
        assert_eq!(config.asset_url("/a.js"), "./a.js");
    }

    #[test]
    fn test_base_path_normalized() {
        let mut config = PledgeConfig::default();
        config.base = "my-app".to_string();
        assert_eq!(config.base_path(), "/my-app/");

        config.base = "/my-app".to_string();
        assert_eq!(config.base_path(), "/my-app/");

        config.base = "/my-app/".to_string();
        assert_eq!(config.base_path(), "/my-app/");

        config.base = "".to_string();
        assert_eq!(config.base_path(), "/");
    }

    #[test]
    fn test_asset_url_root() {
        let config = PledgeConfig::default();
        assert_eq!(config.asset_url("js/index.js"), "/js/index.js");
        assert_eq!(config.asset_url("/js/index.js"), "/js/index.js");
    }

    #[test]
    fn test_asset_url_subpath() {
        let config = PledgeConfig {
            base: "/my-app/".to_string(),
            ..Default::default()
        };
        assert_eq!(config.asset_url("js/index.js"), "/my-app/js/index.js");
        assert_eq!(config.asset_url("/js/index.js"), "/my-app/js/index.js");
    }

    #[test]
    fn strict_preset_refuses_insecure_remote_cache() {
        // goal 98: the insecure escape hatches must not be reachable under
        // security.preset = "strict".
        let mut config = PledgeConfig {
            security: Some(SecurityConfig {
                preset: "strict".to_string(),
                ..Default::default()
            }),
            ..Default::default()
        };
        config.cache.remote.enabled = true;
        config.cache.remote.endpoint = "https://cache.example.com".into();

        // Clean strict config passes.
        assert!(config.validate_strict_remote_policy().is_ok());

        config.cache.remote.allow_unsigned = true;
        assert!(config.validate_strict_remote_policy().is_err());
        config.cache.remote.allow_unsigned = false;

        config.cache.remote.allow_insecure_http = true;
        assert!(config.validate_strict_remote_policy().is_err());
        config.cache.remote.allow_insecure_http = false;

        config.cache.remote.endpoint = "http://cache.example.com".into();
        assert!(config.validate_strict_remote_policy().is_err());

        // Standard preset tolerates the same insecure settings.
        config.security = Some(SecurityConfig::default());
        assert!(config.validate_strict_remote_policy().is_ok());
    }

    /// ROADMAP goal 97 / SECURITY-100 #98: under strict, widening the plugin
    /// capability allowlist to a high-risk capability needs an explicit
    /// acknowledgement, and unsigned plugins are refused.
    #[test]
    fn strict_requires_acknowledging_high_risk_plugin_capabilities() {
        let mut config = PledgeConfig::default();
        config.plugin_security.allow_capabilities = vec!["network".into(), "cache".into()];
        config.validate_strict_plugin_policy().unwrap(); // not strict: allowed
        config.security = Some(SecurityConfig {
            preset: "strict".to_string(),
            ..Default::default()
        });
        assert!(config.is_security_strict());
        let e = config
            .validate_strict_plugin_policy()
            .unwrap_err()
            .to_string();
        assert!(
            e.contains("network") && e.contains("acknowledge_capabilities"),
            "{e}"
        );
        assert!(
            !e.contains("cache"),
            "low-risk capabilities need no ack: {e}"
        );
        config.plugin_security.acknowledge_capabilities = vec!["network".into()];
        config.validate_strict_plugin_policy().unwrap();
        config.plugin_security.require_signed = false;
        assert!(config.validate_strict_plugin_policy().is_err());
        // The build-start check runs it too.
        assert!(config.validate_strict_remote_policy().is_err());
    }
}

#[cfg(test)]
mod raw_input_tests {
    #[test]
    fn quotes_and_braces_in_comments_do_not_end_the_config_object() {
        // PledgeStack's default template: an apostrophe and backticks in
        // comments used to open a "string" that swallowed the closing brace,
        // so every command in that app failed with "EOF while parsing".
        let src = r#"import { defineConfig } from 'pledgestack';

export default defineConfig({
  outDir: 'out',
  // Rate limits live in this process's memory. Use `redis` with } several
  /* instances ' " } */ entry: ['src/a.ts'], /*/ still a comment */
  define: { URL: '"http://x"' },
});
"#;
        let cfg = super::PledgeConfig::parse_ts_config(src).unwrap();
        assert_eq!(cfg.out_dir, std::path::PathBuf::from("out"));
        assert_eq!(cfg.entry, vec!["src/a.ts".to_string()]);
    }

    #[test]
    fn json_and_ts_configs_load_the_same_object() {
        // ROADMAP goal 30: pledge.json and pledge.config.ts carry one object.
        let body = r#"{"entry":["src/main.ts"],"outDir":"dist","define":{"__X__":"1"},"resolve":{"alias":{"@":"./src"}},"build":{"dynamicImportGlobs":["src/l/*.json"]}}"#;
        let json = tempfile::tempdir().unwrap();
        std::fs::write(json.path().join("pledge.json"), body).unwrap();
        let ts = tempfile::tempdir().unwrap();
        std::fs::write(
            ts.path().join("pledge.config.ts"),
            format!("import {{ defineConfig }} from 'pledgepack';\nexport default defineConfig({body});\n"),
        )
        .unwrap();
        let a = serde_json::to_value(PledgeConfig::load(json.path()).unwrap()).unwrap();
        let b = serde_json::to_value(PledgeConfig::load(ts.path()).unwrap()).unwrap();
        assert_eq!(a, b);
        assert!(
            PledgeConfig::legacy_config_warning(std::path::Path::new("x/.pledge.json")).is_some()
        );
        assert!(
            PledgeConfig::legacy_config_warning(std::path::Path::new("x/pledge.json")).is_none()
        );
    }

    use super::PledgeConfig;

    /// SECURITY-100 #65/#66, ROADMAP goal 73.
    #[test]
    fn config_rejects_prototype_keys_and_non_json_defines() {
        let ok = serde_json::json!({"define": {"__APP__": "\"x\"", "N": "42", "B": true}});
        PledgeConfig::validate_raw_input(&ok).unwrap();
        for bad in [
            serde_json::json!({"define": {"X": "alert(1); 1"}}),
            serde_json::json!({"define": {"X": "process.exit()"}}),
            serde_json::json!({"alias": {"__proto__": {"polluted": true}}}),
            serde_json::json!({"security": {"constructor": {}}}),
            serde_json::json!({"plugins": [{"prototype": 1}]}),
        ] {
            assert!(PledgeConfig::validate_raw_input(&bad).is_err(), "{bad}");
        }
    }

    /// ROADMAP goals 72, 74 / SECURITY-100 #64, #69: unsafe service-worker
    /// patterns, unknown strategies and hostile `base` values are refused at
    /// config load.
    #[test]
    fn config_rejects_unsafe_sw_patterns_and_hostile_base() {
        use serde_json::json;
        let sw = |pattern: &str, strategy: &str| json!({ "sw": { "caching": [ { "pattern": pattern, "strategy": strategy } ] } });
        PledgeConfig::validate_raw_input(&sw("glob:/api/**", "network-first")).unwrap();
        PledgeConfig::validate_raw_input(&sw(r"\.css$", "cache-first")).unwrap();
        let e = PledgeConfig::validate_raw_input(&sw("(a+)+$", "cache-first")).unwrap_err();
        assert!(e.to_string().contains("sw.caching[0].pattern"), "{e}");
        let e = PledgeConfig::validate_raw_input(&sw("/x", "cache-maybe")).unwrap_err();
        assert!(e.to_string().contains("strategy"), "{e}");

        for ok in ["/", "/app/", "./", "", "https://cdn.example.com/assets/"] {
            PledgeConfig::validate_raw_input(&json!({ "base": ok })).unwrap();
        }
        for bad in [
            "/x\"><script>alert(1)</script>",
            "/a b/",
            "javascript:alert(1)",
            "//evil.example/",
            "/a/../../b",
            "/a\\b",
            "/`x`",
        ] {
            assert!(
                PledgeConfig::validate_raw_input(&json!({ "base": bad })).is_err(),
                "{bad} accepted"
            );
        }
    }
}

#[cfg(test)]
mod precompiled_css_tests {
    use super::*;

    #[test]
    fn a_finished_stylesheet_replaces_only_its_own_project_file() {
        let t = tempfile::tempdir().unwrap();
        let root = t.path();
        for d in ["app", ".cache/tw/app"] {
            std::fs::create_dir_all(root.join(d)).unwrap();
        }
        std::fs::write(root.join("app/globals.css"), "raw").unwrap();
        std::fs::write(root.join("app/other.css"), "raw").unwrap();
        std::fs::write(root.join("app/page.ts"), "raw").unwrap();
        std::fs::write(root.join(".cache/tw/app/globals.css"), "done").unwrap();
        std::fs::write(root.join(".cache/tw/app/page.ts"), "done").unwrap();
        let mut css = CssConfig::default();
        let get = |css: &CssConfig, p: &str| css.precompiled(root, &root.join(p));
        assert_eq!(get(&css, "app/globals.css"), None);
        css.precompiled_dir = Some(".cache/tw".into());
        assert_eq!(get(&css, "app/globals.css"), Some(b"done".to_vec()));
        assert_eq!(get(&css, "app/../app/globals.css"), Some(b"done".to_vec()));
        assert_eq!(get(&css, "app/other.css"), None);
        assert_eq!(get(&css, "app/page.ts"), None, "stylesheets only");
        assert_eq!(css.precompiled(root, Path::new("/elsewhere/a.css")), None);
    }
}
