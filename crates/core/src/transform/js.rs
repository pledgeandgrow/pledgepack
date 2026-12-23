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

    // tsconfig.json and what it extends.
    let options = pledgepack_resolver::compiler_options(root);
    let flag = |name: &str| options.get(name).and_then(|v| v.as_bool()) == Some(true);
    settings.legacy_decorators = flag("experimentalDecorators");
    settings.emit_decorator_metadata = flag("emitDecoratorMetadata");
    settings.jsx_import_source = options
        .get("jsxImportSource")
        .and_then(|v| v.as_str())
        .map(str::trim)
        .filter(|s| is_package_specifier(s))
        .map(str::to_string);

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

/// The first decorator and the first `accessor` field, if the file has one.
fn unsupported_class_syntax(
    program: &oxc::ast::ast::Program,
) -> (Option<oxc::span::Span>, Option<oxc::span::Span>) {
    #[derive(Default)]
    struct Find(Option<oxc::span::Span>, Option<oxc::span::Span>);
    impl<'a> oxc::ast_visit::Visit<'a> for Find {
        fn visit_decorator(&mut self, it: &oxc::ast::ast::Decorator<'a>) {
            self.0.get_or_insert(it.span);
        }
        fn visit_accessor_property(&mut self, it: &oxc::ast::ast::AccessorProperty<'a>) {
            self.1.get_or_insert(it.span);
            oxc::ast_visit::walk::walk_accessor_property(self, it);
        }
    }
    let mut find = Find::default();
    oxc::ast_visit::Visit::visit_program(&mut find, program);
    (find.0, find.1)
}

/// Whether tsconfig turns on legacy decorators, and their metadata: part of
/// the transform cache key.
pub fn tsconfig_decorators(config: &PledgeConfig) -> (bool, bool) {
    let settings = root_settings(&config.root);
    (settings.legacy_decorators, settings.emit_decorator_metadata)
}

/// Whether `source` may hold an `import()` put together at run time: one
/// whose argument is not just a string.
fn has_computed_import(source: &str) -> bool {
    if !source.contains('`') && !source.contains('+') {
        return false;
    }
    source.match_indices("import").any(|(at, word)| {
        let Some(argument) = source[at + word.len()..].trim_start().strip_prefix('(') else {
            return false;
        };
        let argument = argument.trim_start();
        let Some(quote) = argument.chars().next().filter(|c| matches!(c, '"' | '\'')) else {
            return true;
        };
        let after = argument[1..].split_once(quote).map(|(_, after)| after);
        !after.is_some_and(|a| a.trim_start().starts_with([')', ',']))
    })
}

/// Whether `source` may hold import attributes: `with {`, not every file
/// that has the word in a comment.
fn may_have_attributes(source: &str) -> bool {
    source.match_indices("with").any(|(at, word)| {
        source[at + word.len()..]
            .trim_start()
            .starts_with(['{', '/'])
            && !source[..at].ends_with(|c: char| c.is_alphanumeric() || c == '_' || c == '$')
    })
}

/// The files a template-string `import()` (goal 161) or `import.meta.glob`
/// in `source` expands to, as importer-relative specifiers, for dependency
/// discovery. Empty when there are none or the call is refused (the
/// transform reports that error).
pub fn template_import_specifiers(
    source: &str,
    file_path: &str,
    config: &PledgeConfig,
) -> Vec<String> {
    let mut specifiers = Vec::new();
    if let Ok(Some(code)) = expand_file_references(source, file_path, config) {
        specifiers.extend(crate::import_scan::dependencies(
            &code,
            Path::new(file_path),
            ModuleKind::from_path(Path::new(file_path)),
        ));
    }
    if let Ok(Some(code)) = expand_computed_imports(source, file_path, config) {
        let _ = pre_pass(&code, file_path, |program, _| {
            specifiers.extend(detect_dynamic_imports_from_program(program));
            Ok(None)
        });
    }
    specifiers
}

/// Inputs a module's transform reads besides its own source: the CSS of
/// `with { type: 'css' }` imports and the files a template `import()`
/// expands to (goals 160, 161). Returned as the rewritten source (empty
/// when there is nothing to rewrite), so the module's cache key changes
/// when any of them does.
pub fn derived_inputs(source: &str, file_path: &str, config: &PledgeConfig) -> Vec<u8> {
    // Goal 129: a stylesheet's output includes the files it `@import`s,
    // loads with Sass or composes classes from.
    if [".css", ".scss", ".sass"]
        .iter()
        .any(|e| file_path.ends_with(e))
    {
        let mut out = Vec::new();
        for p in super::css::stylesheet_inputs(source, file_path, config) {
            out.extend_from_slice(crate::normalize_path(&p).as_bytes());
            out.push(0);
            out.extend_from_slice(&std::fs::read(&p).unwrap_or_default());
            out.push(0);
        }
        return out;
    }
    if let Ok(Some(code)) = expand_file_references(source, file_path, config) {
        // A file added to the folder changes the map.
        let mut out = derived_inputs(&code, file_path, config);
        out.extend_from_slice(code.as_bytes());
        return out;
    }
    let attrs = expand_attributes(source, file_path, config).ok().flatten();
    let src = attrs.as_deref().unwrap_or(source);
    let dynamic = expand_computed_imports(src, file_path, config)
        .ok()
        .flatten();
    match (attrs.is_some(), dynamic) {
        (_, Some(d)) => d.into_bytes(),
        (true, None) => src.as_bytes().to_vec(),
        (false, None) => Vec::new(),
    }
}

/// ROADMAP-2 goal 160: check import attributes, and replace
/// `with { type: 'css' }` imports.
fn expand_attributes(
    source: &str,
    file_path: &str,
    config: &PledgeConfig,
) -> Result<Option<String>> {
    if !may_have_attributes(source) {
        return Ok(None);
    }
    pre_pass(source, file_path, |program, src| {
        super::import_attrs::apply(program, src, file_path, &config.root)
    })
}

/// Goal 161: template-string `import()` limited to declared globs.
fn expand_computed_imports(
    source: &str,
    file_path: &str,
    config: &PledgeConfig,
) -> Result<Option<String>> {
    if !has_computed_import(source) {
        return Ok(None);
    }
    pre_pass(source, file_path, |program, src| {
        super::dynamic_import_vars::apply(
            program,
            src,
            file_path,
            &config.root,
            &config.build.dynamic_import_globs,
        )
    })
}

/// Files named without an `import`: `import.meta.glob(…)` and
/// `new URL('./file', import.meta.url)` become imports of them.
fn expand_file_references(
    source: &str,
    file_path: &str,
    config: &PledgeConfig,
) -> Result<Option<String>> {
    let globs = if super::glob::is_used(source) {
        pre_pass(source, file_path, |program, src| {
            super::glob::apply(program, src, file_path, config)
        })?
    } else {
        None
    };
    let src = globs.as_deref().unwrap_or(source);
    if !super::asset_refs::is_used(src) {
        return Ok(globs);
    }
    let files = pre_pass(src, file_path, |program, src| {
        Ok(super::asset_refs::apply(program, src, file_path))
    })?;
    Ok(files.or(globs))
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
    let rewritten = expand_attributes(source, file_path, config)?;
    let source = rewritten.as_deref().unwrap_or(source);
    let rewritten = expand_computed_imports(source, file_path, config)?;
    let source = rewritten.as_deref().unwrap_or(source);
    let rewritten = expand_file_references(source, file_path, config)?;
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

    let dynamic_imports = detect_dynamic_imports_from_program(&program);

    // `#!/usr/bin/env node` belongs to a file that is run, not to a bundle.
    program.hashbang = None;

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

    // No engine runs decorators or `accessor` fields, and the standard ones
    // are not lowered here: say so instead of shipping a syntax error.
    let refuse = |what: &'static str, help: &'static str, span: oxc::span::Span| {
        let error = oxc::diagnostics::OxcDiagnostic::error(what)
            .with_label(span)
            .with_help(help);
        anyhow::Error::from(crate::diagnostics::from_oxc(
            file_path,
            source,
            &config.root,
            [&error],
        ))
    };
    let (decorator, accessor) = if source.contains('@') || source.contains("accessor") {
        unsupported_class_syntax(&program)
    } else {
        (None, None)
    };
    if let Some(span) = accessor {
        return Err(refuse(
            "`accessor` fields run in no browser yet",
            "Write a getter and a setter instead",
            span,
        ));
    }
    // Enable TypeScript legacy ("experimental") decorators when configured via
    // `build.experimental_decorators` or detected from tsconfig.json
    // (`compilerOptions.experimentalDecorators`).
    if config.build.experimental_decorators || settings.legacy_decorators {
        options.decorator.legacy = true;
        options.decorator.emit_decorator_metadata =
            config.build.emit_decorator_metadata || settings.emit_decorator_metadata;
    } else if let Some(span) = decorator {
        return Err(refuse(
            "Decorators are not enabled",
            "Set `\"experimentalDecorators\": true` under compilerOptions in tsconfig.json",
            span,
        ));
    }

    options.jsx.runtime = JsxRuntime::Automatic;
    options.jsx.development = !is_production;
    options.jsx.import_source = Some(jsx_import_source_for(config, file_path, source));

    let semantic_result = oxc::semantic::SemanticBuilder::new()
        .with_check_syntax_error(false)
        // Without the members' values a string enum gets the wrong object.
        .with_enum_eval(true)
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

    // Before the minifier runs, so it can drop the branches that a known
    // value rules out. `define` first: it may name `process.env.NODE_ENV`.
    if let Some(constants) = env::Constants::for_source(source, config, is_production) {
        env::inline_constants(
            &mut program,
            &allocator,
            &transform_result.scoping,
            &constants,
        );
    }
    if config.build.env_inline {
        env::inline_node_env(
            &mut program,
            oxc::ast::AstBuilder::new(&allocator),
            is_production,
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
    let strip_legal = is_production && config.build.strip_legal_comments;
    let codegen_result = Codegen::new()
        .with_options(CodegenOptions {
            minify,
            comments: oxc::codegen::CommentOptions {
                // Notes to other developers are not for visitors to download.
                normal: !minify,
                // `/** @license */` is also a jsdoc comment.
                jsdoc: !minify && !strip_legal,
                legal: if strip_legal {
                    oxc::codegen::LegalComment::None
                } else {
                    oxc::codegen::LegalComment::default()
                },
                // `#__PURE__` and friends have done their work by now.
                annotation: !minify,
            },
            source_map_path: config
                .source_maps
                .then(|| Path::new(file_path).to_path_buf()),
            ..CodegenOptions::default()
        })
        .with_scoping(scoping)
        .with_private_member_mappings(private_mappings)
        .build(&program);

    let is_worker = file_path.contains(".worker.")
        || file_path.contains("?worker")
        || file_path.contains("?sharedworker")
        || source.contains("new Worker(new URL(")
        || source.contains("new SharedWorker(new URL(");

    let mut code = codegen_result.code.clone();

    if source.contains("new Worker(new URL(")
        || source.contains("new SharedWorker(new URL(")
        || source.contains("?worker")
        || source.contains("?sharedworker")
    {
        // The dev server serves the project at `/`.
        let base = match is_production {
            true => config.base_path(),
            false => "/".to_string(),
        };
        code = utils::transform_worker_imports(&code, file_path, &config.root, &base);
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
            use oxc::ast::ast::Expression;
            match &expr.source {
                Expression::StringLiteral(lit) => self.imports.push(lit.value.to_string()),
                // import(`./part.js`)
                Expression::TemplateLiteral(t) if t.expressions.is_empty() => {
                    let text = t.quasis.first().and_then(|q| q.value.cooked.as_ref());
                    self.imports.extend(text.map(|s| s.to_string()));
                }
                _ => {}
            }
        }
    }

    let mut collector = ImportCollector {
        imports: Vec::new(),
    };
    collector.visit_program(program);
    collector.imports
}

#[cfg(test)]
mod tests {
    use crate::config::PledgeConfig;
    use crate::module::ModuleKind;

    #[test]
    fn extra_parses_are_for_files_that_need_them() {
        for computed in [
            "import(`./a/${x}.js`)",
            "import('./a/' + x)",
            "import (\n './a/' + x)",
            "import(/* + */ x)",
        ] {
            assert!(super::has_computed_import(computed), "{computed}");
        }
        for plain in [
            "import('./a.js'); 1 + 1",
            "import a from 'a'; const b = `x`;",
            "import( \"./a\" , { with: {} }); `x`",
        ] {
            assert!(!super::has_computed_import(plain), "{plain}");
        }
        assert!(super::may_have_attributes(
            "import a from 'a' with{type:'json'}"
        ));
        assert!(!super::may_have_attributes(
            "// works with x\nstartsWith({})"
        ));
        // Found in the tree, so not in a comment or a type.
        let source = "// import('./no.js')\nconst f = (x: string) => import('./yes.js');\nf('a');";
        let out = super::transform_js(
            source,
            ModuleKind::TypeScript,
            "/app/a.ts",
            false,
            &PledgeConfig::default(),
        )
        .unwrap();
        assert_eq!(out.dynamic_imports, ["./yes.js"]);
    }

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
