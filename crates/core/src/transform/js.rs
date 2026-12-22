// JavaScript/TypeScript/JSX transforms via Oxc

use super::TransformOutput;
use super::env;
use super::utils;
use crate::config::{Framework, PledgeConfig, Target, TargetConfig};
use crate::module::ModuleKind;
use anyhow::Result;
use oxc::allocator::Allocator;
use oxc::codegen::{Codegen, CodegenOptions};
use oxc::parser::{Parser, ParserReturn};
use oxc::span::SourceType;
use oxc::transformer::{EnvOptions, JsxRuntime, TransformOptions, Transformer};
use regex::Regex;
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, OnceLock};
use tracing::warn;

/// Per-project-root settings read from tsconfig.json and browserslist sources,
/// cached so the files are only read once per project root instead of once
/// per transformed module.
#[derive(Clone, Default)]
struct RootSettings {
    /// Browserslist-derived JS target query (`.browserslistrc` / package.json
    /// "browserslist"), if configured.
    browserslist_target: Option<String>,
    /// tsconfig `compilerOptions.experimentalDecorators`.
    legacy_decorators: bool,
    /// tsconfig `compilerOptions.emitDecoratorMetadata`.
    emit_decorator_metadata: bool,
    /// tsconfig `compilerOptions.jsxImportSource` (`pledgestack/html` in a
    /// `render: 'html'` app).
    jsx_import_source: Option<String>,
}

static ROOT_SETTINGS: OnceLock<Mutex<HashMap<PathBuf, RootSettings>>> = OnceLock::new();

/// Get cached project-root settings, loading them on first access.
fn root_settings(root: &Path) -> RootSettings {
    let cache = ROOT_SETTINGS.get_or_init(|| Mutex::new(HashMap::new()));
    if let Some(settings) = cache.lock().ok().and_then(|m| m.get(root).cloned()) {
        return settings;
    }

    let settings = load_root_settings(root);
    if let Ok(mut map) = cache.lock() {
        map.insert(root.to_path_buf(), settings.clone());
    }
    settings
}

/// Read tsconfig.json decorator flags and browserslist targets for a project root.
fn load_root_settings(root: &Path) -> RootSettings {
    let mut settings = RootSettings::default();

    // tsconfig.json: `experimentalDecorators` / `emitDecoratorMetadata`.
    // Parsed as JSON5 since tsconfig allows comments and trailing commas.
    if let Ok(content) = std::fs::read_to_string(root.join("tsconfig.json"))
        && let Ok(json) = json5::from_str::<serde_json::Value>(&content)
        && let Some(opts) = json.get("compilerOptions")
    {
        settings.legacy_decorators = opts
            .get("experimentalDecorators")
            .and_then(|v| v.as_bool())
            .unwrap_or(false);
        settings.emit_decorator_metadata = opts
            .get("emitDecoratorMetadata")
            .and_then(|v| v.as_bool())
            .unwrap_or(false);
        settings.jsx_import_source = opts
            .get("jsxImportSource")
            .and_then(|v| v.as_str())
            .map(str::trim)
            .filter(|s| is_package_specifier(s))
            .map(str::to_string);
    }

    // Browserslist: reuse the same discovery used for CSS targets.
    let browserslist = crate::postcss::BrowserslistConfig::from_root(root);
    if browserslist.is_configured() {
        // Multiple queries are OR'ed in browserslist semantics, same as a
        // comma-separated query string.
        settings.browserslist_target = Some(browserslist.targets.join(","));
    }

    settings
}

/// The JS syntax target a transform lowers to: `build.target`, else the
/// project's browserslist for browser builds. Part of the transform cache
/// key (a target change must not reuse lowered output).
pub fn effective_js_target(config: &PledgeConfig) -> Option<String> {
    if let Some(t) = config.build.target.as_ref() {
        return Some(t.clone());
    }
    if targets_browser(&config.target) {
        return root_settings(&config.root).browserslist_target;
    }
    // Node builds lower to the oldest version package.json `engines.node`
    // allows (goal 120), as PledgeStack server builds already do.
    if matches!(config.target, TargetConfig::Single(Target::Node)) {
        return crate::client_v3::node_target_from_engines(&config.root);
    }
    None
}

/// Whether the build produces browser output (browserslist targets apply).
fn targets_browser(target: &TargetConfig) -> bool {
    match target {
        TargetConfig::Single(t) => *t == Target::Browser,
        TargetConfig::Multiple(ts) => ts.contains(&Target::Browser),
    }
}

/// Transform JavaScript/TypeScript/JSX using Oxc
/// The files a template-string `import()` in `source` expands to (goal
/// 161), as importer-relative specifiers, for dependency discovery. Empty
/// when there are none or the template is refused (the transform reports
/// that error).
pub fn template_import_specifiers(
    source: &str,
    file_path: &str,
    config: &PledgeConfig,
) -> Vec<String> {
    if !source.contains("import(`") && !source.contains("import (`") {
        return Vec::new();
    }
    let rewritten = pre_pass(source, file_path, |program, src| {
        super::dynamic_import_vars::apply(
            program,
            src,
            file_path,
            &config.root,
            &config.build.dynamic_import_globs,
        )
    });
    match rewritten {
        Ok(Some(code)) => detect_dynamic_imports(&code),
        _ => Vec::new(),
    }
}

/// Inputs a module's transform reads besides its own source: the CSS of
/// `with { type: 'css' }` imports and the files a template `import()`
/// expands to (goals 160, 161). Returned as the rewritten source (empty
/// when there is nothing to rewrite), so the module's cache key changes
/// when any of them does.
pub fn derived_inputs(source: &str, file_path: &str, config: &PledgeConfig) -> Vec<u8> {
    // Goal 129: a stylesheet's output includes the files it `@import`s.
    if file_path.ends_with(".css") {
        if !source.contains("@import") {
            return Vec::new();
        }
        let (_, read) = crate::postcss::bundle_css_imports(source, file_path, &config.root);
        let mut out = Vec::new();
        for p in read {
            out.extend_from_slice(p.to_string_lossy().as_bytes());
            out.push(0);
            out.extend_from_slice(&std::fs::read(&p).unwrap_or_default());
            out.push(0);
        }
        return out;
    }
    if !source.contains("with") && !source.contains("import(`") && !source.contains("import (`") {
        return Vec::new();
    }
    let attrs = pre_pass(source, file_path, |program, src| {
        super::import_attrs::apply(program, src, file_path, &config.root)
    })
    .ok()
    .flatten();
    let src = attrs.as_deref().unwrap_or(source);
    let dynamic = pre_pass(src, file_path, |program, s| {
        super::dynamic_import_vars::apply(
            program,
            s,
            file_path,
            &config.root,
            &config.build.dynamic_import_globs,
        )
    })
    .ok()
    .flatten();
    match (attrs.is_some(), dynamic) {
        (_, Some(d)) => d.into_bytes(),
        (true, None) => src.as_bytes().to_vec(),
        (false, None) => Vec::new(),
    }
}

/// Parse `source` and run a source-rewriting pass over it. A source that
/// does not parse is left alone: the main parse reports its errors.
fn pre_pass(
    source: &str,
    file_path: &str,
    pass: impl FnOnce(&oxc::ast::ast::Program, &str) -> Result<Option<String>>,
) -> Result<Option<String>> {
    let alloc = Allocator::default();
    let st = SourceType::from_path(Path::new(file_path)).unwrap_or_else(|_| SourceType::mjs());
    let ret = Parser::new(&alloc, source, st).parse();
    if ret.panicked || !ret.diagnostics.is_empty() {
        return Ok(None);
    }
    pass(&ret.program, source)
}

pub(super) fn transform_js(
    source: &str,
    kind: ModuleKind,
    file_path: &str,
    is_production: bool,
    config: &PledgeConfig,
) -> Result<TransformOutput> {
    // ROADMAP-2 goal 160: check import attributes and replace
    // `with { type: 'css' }` imports before the real parse.
    // Goal 161: template-string `import()` limited to declared globs.
    let rewritten = pre_pass(source, file_path, |program, src| {
        if src.contains("with") {
            super::import_attrs::apply(program, src, file_path, &config.root)
        } else {
            Ok(None)
        }
    })?;
    let source = rewritten.as_deref().unwrap_or(source);
    let rewritten = pre_pass(source, file_path, |program, src| {
        if src.contains("import(`") || src.contains("import (`") {
            super::dynamic_import_vars::apply(
                program,
                src,
                file_path,
                &config.root,
                &config.build.dynamic_import_globs,
            )
        } else {
            Ok(None)
        }
    })?;
    let source = rewritten.as_deref().unwrap_or(source);
    // CSS-in-JS extraction rewrites the *source* before the real parse so
    // TS stripping, env inlining and Fast Refresh still run on its result.
    let css_in_js = crate::css_in_js::extract_css_in_js(source, file_path);
    let source = css_in_js.as_ref().map_or(source, |e| e.code.as_str());
    let extracted_css = css_in_js
        .as_ref()
        .filter(|e| !e.css.is_empty())
        .map(|e| e.css.clone());
    let allocator = Allocator::default();
    let path = Path::new(file_path);

    let source_type = SourceType::from_path(path).unwrap_or_else(|_| match kind {
        ModuleKind::Tsx => SourceType::tsx(),
        ModuleKind::TypeScript => SourceType::ts(),
        ModuleKind::Jsx => SourceType::jsx(),
        _ => SourceType::mjs(),
    });

    let ParserReturn {
        mut program,
        diagnostics: parser_errors,
        panicked,
        ..
    } = Parser::new(&allocator, source, source_type).parse();

    if panicked || !parser_errors.is_empty() {
        // Rendered as a clean `error: msg` + `--> file:line:col` + code frame;
        // no `warn!` here - the failure is reported once by the caller.
        let rendered =
            crate::diagnostics::from_oxc(file_path, source, &config.root, &parser_errors);
        if rendered.0.is_empty() {
            anyhow::bail!(
                "error: could not parse {}",
                crate::diagnostics::display_file(file_path, &config.root)
            );
        }
        return Err(rendered.into());
    }

    let mut options = TransformOptions::default();
    options.typescript.only_remove_type_imports = false;

    let settings = root_settings(&config.root);

    // Configure the JS compilation target for syntax lowering.
    // `build.target` accepts esbuild-style targets ("es2020", "chrome90",
    // "node18", "esnext") or a browserslist query. When unset, the project's
    // browserslist config is used for browser builds.
    // The minifier gets the same engines: without them it re-introduces
    // syntax the transformer just lowered (`a ?? b`, `a ||= b`; goals
    // 120, 128).
    let mut engine_targets: Option<oxc::transformer::EngineTargets> = None;
    if let Some(target) = effective_js_target(config).as_deref() {
        match oxc::transformer::EngineTargets::from_target(target)
            .or_else(|_| oxc::transformer::EngineTargets::try_from_query(target))
        {
            Ok(targets) => {
                options.env = EnvOptions::from(targets.clone());
                engine_targets = Some(targets);
            }
            Err(err) => warn!("Ignoring invalid JS target {:?}: {}", target, err),
        }
    }

    // Enable TypeScript legacy ("experimental") decorators when configured via
    // `build.experimental_decorators` or detected from tsconfig.json
    // (`compilerOptions.experimentalDecorators`).
    if config.build.experimental_decorators || settings.legacy_decorators {
        options.decorator.legacy = true;
        options.decorator.emit_decorator_metadata =
            config.build.emit_decorator_metadata || settings.emit_decorator_metadata;
    }

    options.jsx.runtime = JsxRuntime::Automatic;
    options.jsx.development = !is_production;
    options.jsx.import_source = Some(jsx_import_source_for(config, file_path, source));

    let semantic_result = oxc::semantic::SemanticBuilder::new()
        .with_check_syntax_error(false)
        .build(&program);

    let scoping = semantic_result.semantic.into_scoping();
    let transformer = Transformer::new(&allocator, path, &options);
    let transform_result = transformer.build_with_scoping(scoping, &mut program);

    if transform_result.diagnostics.has_errors() {
        let errs: Vec<_> = transform_result.diagnostics.errors().cloned().collect();
        return Err(crate::diagnostics::from_oxc(file_path, source, &config.root, &errs).into());
    }
    for diag in &transform_result.diagnostics {
        warn!("Transform diagnostic in {}: {}", file_path, diag.message);
    }

    // Inline `process.env.NODE_ENV` as an AST-level string literal before
    // minification, so the minifier's own constant folding + dead-code
    // elimination can strip branches it makes unreachable (see
    // `env::inline_node_env`'s doc comment for why this has to happen here
    // rather than as a post-minify text pass).
    if config.build.env_inline {
        env::inline_node_env(
            &mut program,
            oxc::ast::AstBuilder::new(&allocator),
            is_production,
        );
    }

    // Client builds: private env names never ship (SECURITY-100 #70).
    let server_target = matches!(
        config.target,
        crate::config::TargetConfig::Single(crate::config::Target::Node)
    );
    if !server_target && (source.contains("process.env") || source.contains("import.meta.env")) {
        let mode = if is_production {
            crate::config::BuildMode::Production
        } else {
            crate::config::BuildMode::Development
        };
        let vars = crate::env::EnvVars::load_shared(&config.root, mode, &config.env_prefix);
        let public = vars.get_with_prefixes(&config.env_prefix);
        let builtins = env::meta_env_builtins(&vars);
        env::fold_private_env_reads(
            &mut program,
            oxc::ast::AstBuilder::new(&allocator),
            &config.env_prefix,
            &public,
            &builtins,
        );
    }

    // The mangler renames symbols in the returned scoping, not in the AST:
    // codegen must be given it, or every binding keeps its original name.
    // (Before 0.5.1 the return value was dropped and nothing was mangled.)
    let mut mangled: Option<oxc::minifier::MinifierReturn> = None;
    // `optimize.minify: false` keeps production output readable (and is how
    // the mangling suite builds its unmangled reference, goal 131).
    let minify = is_production
        && config
            .optimize
            .as_ref()
            .and_then(|o| o.minify)
            .unwrap_or(true);
    if minify {
        // Every bundled module is wrapped in a `__pp.def(key, function(module,
        // exports, require){…})` factory, so its top-level bindings are
        // function locals and safe to rename. oxc only mangles top level for
        // ES modules / CommonJS by default; prebuilt `.js` files such as
        // React's `cjs/*.production.js` parse as scripts and kept every
        // top-level name (≈480 kB vendor chunk). Exported names are only
        // protected when the file parses as a module, so a file with ESM
        // syntax that did not parse as one keeps the default. Workers are
        // standalone scripts and keep the default too.
        let has_esm = program.body.iter().any(|s| s.is_module_declaration());
        let mangle_top_level =
            kind != ModuleKind::Worker && (program.source_type.is_module() || !has_esm);
        // ROADMAP-2 goal 131: mangled output behaves like unmangled output
        // except for `Function.prototype.name` / a class's `name`, which
        // follow the mangled binding unless `optimize.keepNames` is on (the
        // esbuild/terser default; `keepNames` costs bytes on every build).
        let keep_names = config
            .optimize
            .as_ref()
            .and_then(|o| o.keep_names)
            .unwrap_or(false);
        let minifier = oxc::minifier::Minifier::new(oxc::minifier::MinifierOptions {
            mangle: Some(oxc::minifier::MangleOptions {
                top_level: Some(mangle_top_level),
                keep_names: if keep_names {
                    oxc::minifier::MangleOptionsKeepNames::all_true()
                } else {
                    oxc::minifier::MangleOptionsKeepNames::all_false()
                },
                ..Default::default()
            }),
            compress: Some(oxc::minifier::CompressOptions {
                keep_names: if keep_names {
                    oxc::minifier::CompressOptionsKeepNames::all_true()
                } else {
                    oxc::minifier::CompressOptionsKeepNames::all_false()
                },
                target: engine_targets.clone().unwrap_or_default(),
                ..Default::default()
            }),
        });
        mangled = Some(minifier.minify(&allocator, &mut program));
    }

    let (scoping, private_mappings) = match mangled {
        Some(ret) => (ret.scoping, ret.class_private_mappings),
        None => (None, None),
    };
    let codegen_result = Codegen::new()
        .with_options(CodegenOptions {
            minify,
            comments: if is_production && config.build.strip_legal_comments {
                // `/** @license */` is also a jsdoc comment.
                oxc::codegen::CommentOptions {
                    legal: oxc::codegen::LegalComment::None,
                    jsdoc: false,
                    ..Default::default()
                }
            } else {
                oxc::codegen::CommentOptions::default()
            },
            source_map_path: config
                .source_maps
                .then(|| Path::new(file_path).to_path_buf()),
            ..CodegenOptions::default()
        })
        .with_scoping(scoping)
        .with_private_member_mappings(private_mappings)
        .build(&program);

    let dynamic_imports = detect_dynamic_imports(source);

    let is_worker = file_path.contains(".worker.")
        || file_path.contains("?worker")
        || file_path.contains("?sharedworker")
        || source.contains("new Worker(new URL(")
        || source.contains("new SharedWorker(new URL(");

    let mut code = env::replace_env_vars(&codegen_result.code, config);

    if config.build.env_inline {
        code = env::inline_process_env(&code, is_production, &config.env_prefix);
    }

    code = env::expand_import_meta_glob(&code, file_path, config);

    if !config.define.is_empty() {
        code = env::apply_define(&code, &config.define);
    }

    if !is_production
        && matches!(
            config.framework,
            Framework::React
                | Framework::Next
                | Framework::TanStack
                | Framework::Pledge
                | Framework::Auto
        )
        && is_react_component(source, file_path)
        // Fast Refresh is a browser runtime: Node (dev SSR) modules skip it.
        && targets_browser(&config.target)
    {
        code = inject_fast_refresh(&code, file_path);
    }

    if source.contains("new Worker(new URL(")
        || source.contains("new SharedWorker(new URL(")
        || source.contains("?worker")
        || source.contains("?sharedworker")
    {
        code = utils::transform_worker_imports(&code, file_path, &config.root);
    }

    let source_map = if config.source_maps {
        let mode = &config.build.source_map_mode;
        let oxc_map = codegen_result.map.as_ref().map(|m| m.to_json_string());

        match mode.as_str() {
            "hidden" | "nosources" => {
                if let Some(ref map_json) = oxc_map {
                    Some(utils::apply_source_map_mode(map_json, mode))
                } else {
                    Some(utils::generate_source_map_mode(
                        file_path,
                        source,
                        &codegen_result.code,
                        mode,
                    ))
                }
            }
            "inline" => {
                let map = oxc_map.unwrap_or_else(|| {
                    utils::generate_source_map(file_path, source, &codegen_result.code)
                });
                use base64::Engine;
                let b64 = base64::engine::general_purpose::STANDARD.encode(map.as_bytes());
                code.push_str(&format!(
                    "\n//# sourceMappingURL=data:application/json;base64,{}",
                    b64
                ));
                None
            }
            _ => {
                let map = if let Some(map_json) = oxc_map {
                    map_json
                } else {
                    utils::generate_source_map(file_path, source, &codegen_result.code)
                };
                let file_name = Path::new(file_path)
                    .file_name()
                    .and_then(|n| n.to_str())
                    .unwrap_or("unknown");
                let map_name = file_name
                    .replace(".tsx", ".js")
                    .replace(".ts", ".js")
                    .replace(".jsx", ".js")
                    + ".map";
                code.push_str(&format!("\n//# sourceMappingURL={}", map_name));
                Some(map)
            }
        }
    } else {
        None
    };

    Ok(TransformOutput {
        code,
        source_map,
        css_modules: None,
        is_css: false,
        extracted_css,
        is_worker,
        dynamic_imports,
        content_hash: None,
    })
}

/// Regexes used to detect React components, compiled once on first use.
static RE_COMPONENT_PATTERNS: OnceLock<Vec<Regex>> = OnceLock::new();

fn component_patterns() -> &'static [Regex] {
    RE_COMPONENT_PATTERNS.get_or_init(|| {
        vec![
            // Uppercase function declarations: `function App(`
            Regex::new(r"function\s+([A-Z]\w*)\s*\(").unwrap(),
            // Arrow function components: `const App = (...) =>` (optionally typed)
            Regex::new(r"const\s+([A-Z]\w*)\s*=\s*(\([^)]*\)\s*=>|\([^)]*\)\s*:\s*\w+\s*=>)")
                .unwrap(),
            // `export default function ComponentName` with uppercase name
            Regex::new(r"export\s+default\s+function\s+([A-Z]\w*)").unwrap(),
        ]
    })
}

/// Check if a source file is a React component.
/// Detects common React component patterns while avoiding false positives on
/// files that merely contain `<` and `=>` but aren't actual components.
fn is_react_component(source: &str, _file_path: &str) -> bool {
    // Must contain some JSX-like syntax to be a component candidate.
    if !source.contains('<') {
        return false;
    }

    if component_patterns().iter().any(|re| re.is_match(source)) {
        return true;
    }

    // React.memo / React.forwardRef wrappers
    if source.contains("React.memo(") || source.contains("React.forwardRef(") {
        return true;
    }

    // `export default ()` or `export default (props` arrow function components
    if source.contains("export default ()") || source.contains("export default (props") {
        return true;
    }

    false
}

/// Inject React Fast Refresh runtime code for HMR state preservation
fn inject_fast_refresh(code: &str, file_path: &str) -> String {
    let component_name = Path::new(file_path)
        .file_stem()
        .and_then(|s| s.to_str())
        .unwrap_or("Component");

    let component_id = extract_component_name(code).unwrap_or(component_name.to_string());

    format!(
        r#"{}

// React Fast Refresh — injected by Pledge
if (import.meta.hot) {{
  import.meta.hot.accept(() => {{
    if (typeof window !== 'undefined' && window.__pledge_fast_refresh) {{
      window.__pledge_fast_refresh('{}', () => import(import.meta.url));
    }}
  }});
  // Register for Fast Refresh
  if (typeof window !== 'undefined') {{
    window.__pledge_fast_refresh = window.__pledge_fast_refresh || ((name, reload) => {{
      console.log('[pledge] Fast Refresh:', name);
      reload();
    }});
  }}
}}
"#,
        code, component_id
    )
}

/// Extract the main component function name from source
fn extract_component_name(code: &str) -> Option<String> {
    for line in code.lines() {
        let trimmed = line.trim();

        // Strip `export` / `export default` prefixes so exported and plain
        // declarations are handled uniformly.
        let decl = trimmed
            .strip_prefix("export default ")
            .or_else(|| trimmed.strip_prefix("export "))
            .unwrap_or(trimmed);

        if let Some(after_fn) = decl
            .strip_prefix("function ")
            .or_else(|| decl.strip_prefix("async function "))
            && let Some(paren) = after_fn.find('(')
        {
            let name = after_fn[..paren].trim();
            if !name.is_empty() && name.chars().next().is_some_and(char::is_uppercase) {
                return Some(name.to_string());
            }
        }

        if let Some(rest) = decl.strip_prefix("const ") {
            // Take the identifier following `const` (stops at `=`, `:`, whitespace).
            let rest = rest.trim_start();
            let end = rest
                .find(|c: char| !(c.is_alphanumeric() || c == '_' || c == '$'))
                .unwrap_or(rest.len());
            let name = &rest[..end];
            if name.chars().next().is_some_and(char::is_uppercase) {
                return Some(name.to_string());
            }
        }
    }
    None
}

/// Detect dynamic import() specifiers from a pre-parsed Oxc AST Program.
/// This is used by the AstPool and task_transform modules to extract
/// dynamic imports from cached ASTs without re-parsing.
/// The framework's JSX runtime package, used when neither the file nor
/// tsconfig names one.
pub fn jsx_import_source(config: &PledgeConfig) -> &'static str {
    match config.framework {
        Framework::Solid => "solid-js",
        Framework::Vue => "vue",
        _ => "react",
    }
}

/// tsconfig's `compilerOptions.jsxImportSource`, if set. Part of the
/// transform cache keys: changing it changes every JSX module's output.
pub fn tsconfig_jsx_import_source(config: &PledgeConfig) -> Option<String> {
    root_settings(&config.root).jsx_import_source
}

/// The package one file's automatic JSX runtime is imported from, as in
/// pledgejs's Vite adapter and `pledge dev`: the file's own
/// `@jsxImportSource` pragma; else the framework default for a sprout
/// (`*.sprout.tsx`/`.jsx`, which renders with React in the browser); else
/// tsconfig's `jsxImportSource` (`pledgestack/html` in a `render: 'html'`
/// app); else the framework default.
pub fn jsx_import_source_for(config: &PledgeConfig, file: &str, source: &str) -> String {
    if let Some(pragma) = jsx_import_source_pragma(source) {
        return pragma.to_string();
    }
    let name = file.rsplit(['/', '\\']).next().unwrap_or(file);
    let is_sprout = name.ends_with(".sprout.tsx") || name.ends_with(".sprout.jsx");
    match tsconfig_jsx_import_source(config) {
        Some(from_tsconfig) if !is_sprout => from_tsconfig,
        _ => jsx_import_source(config).to_string(),
    }
}

/// The package named by a `@jsxImportSource <pkg>` pragma comment.
fn jsx_import_source_pragma(source: &str) -> Option<&str> {
    let at = source.find("@jsxImportSource")?;
    let rest = &source[at + "@jsxImportSource".len()..];
    let pkg = rest
        .split_whitespace()
        .next()?
        .trim_end_matches("*/")
        .trim_end_matches('*');
    is_package_specifier(pkg).then_some(pkg)
}

/// A bare package specifier (`react`, `pledgestack/html`, `@scope/pkg`):
/// never a path, URL or anything with quotes or spaces.
fn is_package_specifier(s: &str) -> bool {
    !s.is_empty()
        && !s.starts_with(['.', '/'])
        && !s.contains("..")
        && !s.contains(':')
        && s.chars()
            .all(|c| c.is_ascii_alphanumeric() || "@/-_.".contains(c))
}

/// The import the JSX transform adds to a module (`react/jsx-runtime`, or
/// `react/jsx-dev-runtime` in development), when it adds one.
///
/// Dependency scans read a module's *source*, where this import does not
/// exist: without it the runtime never enters the graph and the browser
/// fails with "cannot find module: react/jsx-runtime". `transformed` is the
/// transform output when known: the import is reported only if it is there.
/// Without it (discovery, before transforming) any JSX/TSX file that could
/// contain JSX counts.
pub fn jsx_runtime_import(
    kind: ModuleKind,
    path: &str,
    source: &str,
    transformed: Option<&str>,
    config: &PledgeConfig,
    is_production: bool,
) -> Option<String> {
    if !kind.is_jsx() || !source.contains('<') {
        return None;
    }
    let file = if is_production {
        "jsx-runtime"
    } else {
        "jsx-dev-runtime"
    };
    let spec = format!("{}/{file}", jsx_import_source_for(config, path, source));
    match transformed {
        Some(code) if !code.contains(spec.as_str()) => None,
        _ => Some(spec),
    }
}

pub fn detect_dynamic_imports_from_program(program: &oxc::ast::ast::Program) -> Vec<String> {
    use oxc::ast_visit::Visit;

    struct ImportCollector {
        imports: Vec<String>,
    }

    impl Visit<'_> for ImportCollector {
        fn visit_import_expression(&mut self, expr: &oxc::ast::ast::ImportExpression) {
            if let oxc::ast::ast::Expression::StringLiteral(lit) = &expr.source {
                let spec = &lit.value;
                if spec.starts_with("./") || spec.starts_with("../") {
                    self.imports.push(spec.to_string());
                }
            }
        }
    }

    let mut collector = ImportCollector {
        imports: Vec::new(),
    };
    collector.visit_program(program);
    collector.imports
}

/// Detect dynamic import() specifiers for code splitting.
/// Uses Oxc AST parsing to find ImportExpression nodes accurately.
/// Falls back to string-based detection if parsing fails.
fn detect_dynamic_imports(source: &str) -> Vec<String> {
    if let Some(imports) = detect_dynamic_imports_ast(source) {
        return imports;
    }

    let mut imports = Vec::new();
    let mut search_pos = 0;

    while let Some(pos) = source[search_pos..].find("import(") {
        let abs_pos = search_pos + pos;
        let after = &source[abs_pos + 7..];

        if let Some(quote_pos) = after.find(['"', '\'']) {
            let quote_char = after.as_bytes()[quote_pos] as char;
            let spec_start = quote_pos + 1;
            let spec_rest = &after[spec_start..];
            if let Some(end) = spec_rest.find(quote_char) {
                let specifier = &spec_rest[..end];
                if specifier.starts_with("./") || specifier.starts_with("../") {
                    imports.push(specifier.to_string());
                }
            }
        }

        search_pos = abs_pos + 7;
    }

    imports
}

/// AST-based dynamic import detection using Oxc
fn detect_dynamic_imports_ast(source: &str) -> Option<Vec<String>> {
    use oxc::ast_visit::Visit;

    let allocator = Allocator::default();
    let ParserReturn {
        program, panicked, ..
    } = Parser::new(&allocator, source, SourceType::mjs()).parse();

    if panicked {
        return None;
    }

    struct ImportCollector {
        imports: Vec<String>,
    }

    impl Visit<'_> for ImportCollector {
        fn visit_import_expression(&mut self, expr: &oxc::ast::ast::ImportExpression) {
            if let oxc::ast::ast::Expression::StringLiteral(lit) = &expr.source {
                let spec = &lit.value;
                if spec.starts_with("./") || spec.starts_with("../") {
                    self.imports.push(spec.to_string());
                }
            }
        }
    }

    let mut collector = ImportCollector {
        imports: Vec::new(),
    };
    collector.visit_program(&program);
    Some(collector.imports)
}

#[cfg(test)]
mod tests {
    use crate::config::PledgeConfig;
    use crate::module::ModuleKind;

    #[test]
    fn css_in_js_extraction_keeps_ts_stripping() {
        // BUGS-2026-12-17 pledgepack #21: extraction used to replace the
        // Oxc output with the rewritten raw source, keeping TS types.
        let src = "import styled from 'styled-components';\n\
                   const n: number = 1;\n\
                   export const Box = styled.div`color: red;`;\n\
                   export function f(x: string): string { return x + n; }\n";
        let out = super::transform_js(
            src,
            ModuleKind::Tsx,
            "/app/src/Box.tsx",
            true,
            &PledgeConfig::default(),
        )
        .unwrap();
        assert!(!out.code.contains(": number"), "{}", out.code);
        assert!(!out.code.contains(": string"), "{}", out.code);
        let css = out.extracted_css.expect("extracted css");
        assert!(css.contains("color: red"), "{css}");
    }

    /// A `render: 'html'` app (tsconfig `jsxImportSource:
    /// "pledgestack/html"`) compiles its pages for the HTML renderer and its
    /// sprouts for React, in production builds as in `pledge dev`.
    #[test]
    fn jsx_import_source_follows_tsconfig_with_sprouts_on_react() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(
            dir.path().join("tsconfig.json"),
            r#"{ "compilerOptions": { "jsx": "react-jsx", "jsxImportSource": "pledgestack/html" } }"#,
        )
        .unwrap();
        let config = PledgeConfig {
            root: dir.path().to_path_buf(),
            ..PledgeConfig::default()
        };
        let page = "export default () => <h1>Hi</h1>;";
        let for_file = |file: &str, src: &str| super::jsx_import_source_for(&config, file, src);
        assert_eq!(for_file("/app/app/page.tsx", page), "pledgestack/html");
        assert_eq!(for_file("/app/app/Share.sprout.tsx", page), "react");
        assert_eq!(for_file(r"C:\app\app\Share.sprout.jsx", page), "react");
        // A file's own pragma wins over both.
        let pragma = "/** @jsxImportSource react */\nexport default () => <b/>;";
        assert_eq!(for_file("/app/app/page.tsx", pragma), "react");

        let out =
            super::transform_js(page, ModuleKind::Tsx, "/app/app/page.tsx", true, &config).unwrap();
        assert!(
            out.code.contains("pledgestack/html/jsx-runtime"),
            "{}",
            out.code
        );
        let out = super::transform_js(
            page,
            ModuleKind::Tsx,
            "/app/app/S.sprout.tsx",
            true,
            &config,
        )
        .unwrap();
        assert!(out.code.contains("react/jsx-runtime"), "{}", out.code);

        // The dependency scan names the runtime the transform imports.
        let scan = |file: &str| {
            super::jsx_runtime_import(ModuleKind::Tsx, file, page, None, &config, true)
        };
        assert_eq!(
            scan("/app/app/page.tsx").as_deref(),
            Some("pledgestack/html/jsx-runtime")
        );
        assert_eq!(
            scan("/app/app/S.sprout.tsx").as_deref(),
            Some("react/jsx-runtime")
        );
    }

    /// Without tsconfig `jsxImportSource`, and for values that are not a
    /// package name, the framework default (React) is kept.
    #[test]
    fn jsx_import_source_defaults_to_react_and_ignores_unsafe_values() {
        let dir = tempfile::tempdir().unwrap();
        let config = PledgeConfig {
            root: dir.path().to_path_buf(),
            ..PledgeConfig::default()
        };
        assert_eq!(
            super::jsx_import_source_for(&config, "/a/page.tsx", "<a/>"),
            "react"
        );
        for bad in ["../evil", "./local", "/abs", "https://x.test/y", "a b"] {
            assert!(!super::is_package_specifier(bad), "{bad}");
        }
        let src = "/** @jsxImportSource ../evil */ <a/>";
        assert_eq!(
            super::jsx_import_source_for(&config, "/a/page.tsx", src),
            "react"
        );
    }
}
