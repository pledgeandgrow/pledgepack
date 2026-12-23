// CSS transforms: Lightning CSS, CSS Modules, PostCSS/Tailwind, Sass

use super::TransformOutput;
use crate::config::PledgeConfig;
use anyhow::Result;

/// Transform CSS using Lightning CSS
/// - Minification (production)
/// - Nesting transpilation
/// - Autoprefixing (browser targets)
/// - CSS Modules (if file is *.module.css)
pub(super) fn transform_css(
    source: &str,
    file_path: &str,
    is_production: bool,
    config: &PledgeConfig,
) -> Result<TransformOutput> {
    // `import css from './x.css?inline'`: the compiled text as a string.
    if let Some(file) = file_path.strip_suffix("?inline") {
        let compiled = transform_css(source, file, is_production, config)?;
        let css = match compiled.css_modules.as_deref() {
            Some(map) => scope_css_module_classes(&compiled.code, map),
            None => compiled.code,
        };
        return Ok(TransformOutput {
            code: format!("export default {};", serde_json::to_string(&css)?),
            source_map: None,
            css_modules: None,
            is_css: false,
            extracted_css: None,
            is_worker: false,
            dynamic_imports: Vec::new(),
            content_hash: None,
        });
    }
    let mut stack = vec![file_path.to_string()];
    compile(source, file_path, is_production, config, &mut stack, false)
}

/// Compile one stylesheet. `composing` holds the files of a `composes` chain
/// being followed; `always_scoped` treats the file as a CSS Module whatever
/// its name.
fn compile(
    source: &str,
    file_path: &str,
    is_production: bool,
    config: &PledgeConfig,
    composing: &mut Vec<String>,
    always_scoped: bool,
) -> Result<TransformOutput> {
    use lightningcss::css_modules::{Config, Pattern, Segment};
    use lightningcss::stylesheet::{ParserOptions, PrinterOptions, StyleSheet};

    let is_css_module = always_scoped || is_css_module(file_path);
    let minified = config.optimize.as_ref().and_then(|o| o.minify) != Some(false);

    let tw_v4 = crate::tailwind_v4::TailwindV4Theme::from_css(source);
    if source.contains("@import \"tailwindcss\"") || source.contains("@import 'tailwindcss'") {
        tracing::warn!(
            "{file_path}: PledgePack only generates Tailwind classes for the colors, spacing and \
             breakpoints of your own @theme, not Tailwind's utilities (flex, p-4, ...). PledgeStack \
             runs the real Tailwind compiler; elsewhere, compile the file with the Tailwind CLI and \
             set css.precompiledDir."
        );
    }
    // Tailwind's own `@import`s stay for its plugin.
    let inlined = crate::postcss::inline_css_imports(
        source,
        file_path,
        &config.root,
        &crate::postcss::stylesheet_resolver(config),
    );
    if let Some(e) = inlined.error {
        let file = e.file.to_string_lossy();
        let own = (*file != *file_path).then(|| std::fs::read_to_string(&e.file).ok());
        let text = own.flatten().unwrap_or_else(|| source.to_string());
        let at = crate::css_urls::import_rules(&text)
            .into_iter()
            .find(|r| r.specifier == e.specifier)
            .and_then(|r| Some(r.span.start + text[r.span].find(&e.specifier)?));
        return Err(crate::diagnostics::diagnostic_at(
            &crate::diagnostics::display_file(&file, &config.root),
            &text,
            at.unwrap_or(0),
            e.specifier.len(),
            e.message,
            None,
        )
        .into());
    }
    let processed_source = if tw_v4.is_v4 {
        crate::tailwind_v4::process_tailwind_v4(&inlined.css, &config.root)
    } else if let Some(pc) = crate::postcss::PostCssConfig::from_file(&config.root) {
        crate::postcss::process_css(&inlined.css, file_path, &pc, &config.root, is_production)
    } else {
        process_postcss(&inlined.css, file_path)
    };

    // Resolve browser targets from browserslist (package.json or .browserslistrc),
    // falling back to modern-browser defaults. Targets drive autoprefixing and
    // lowering of modern CSS features (e.g. nesting) at print time — note that
    // ParserOptions has no `targets` field in lightningcss; targets are applied
    // via MinifyOptions and PrinterOptions instead.
    let browsers = crate::postcss::BrowserslistConfig::from_root(&config.root);
    let targets = lightningcss::targets::Targets {
        browsers: Some(browsers.browser_targets()),
        ..Default::default()
    };

    let parser_options = ParserOptions {
        filename: file_path.to_string(),
        css_modules: is_css_module.then(|| Config {
            pattern: Pattern {
                segments: [
                    Segment::Literal("_".into()),
                    Segment::Local,
                    Segment::Literal(scope_suffix(file_path, &config.root).into()),
                ]
                .into_iter()
                .collect(),
            },
            dashed_idents: false,
            // Names other stylesheets refer to keep working.
            grid: false,
            container: false,
            custom_idents: false,
            ..Default::default()
        }),
        ..Default::default()
    };
    let mut stylesheet = StyleSheet::parse(&processed_source, parser_options).map_err(|e| {
        crate::diagnostics::css_error(
            file_path,
            &processed_source,
            &config.root,
            &e.kind.to_string(),
            e.loc.as_ref().map(|l| (l.line, l.column)),
        )
    })?;

    if is_production {
        stylesheet
            .minify(lightningcss::stylesheet::MinifyOptions {
                targets,
                ..Default::default()
            })
            .map_err(|e| anyhow::anyhow!("CSS minify error in {}: {}", file_path, e))?;
    }

    let printer_options = PrinterOptions {
        minify: is_production && minified,
        targets,
        ..Default::default()
    };

    let result = stylesheet
        .to_css(printer_options)
        .map_err(|e| anyhow::anyhow!("CSS serialize error in {}: {}", file_path, e))?;

    let css_code = if !is_production {
        // Dev mode: minify isn't run, so explicitly transpile native `&` nesting
        // (targets above already lower it at print time; this is a safety net)
        // and polyfill container queries.
        let polyfilled = crate::css_features::polyfill_container_queries(&result.code);
        crate::css_advanced::polyfill_nesting(&polyfilled)
    } else {
        result.code
    };

    let (css_code, css_modules) = match result.exports.filter(|_| is_css_module) {
        Some(exports) => {
            let scoped = finish_scoping(
                css_code,
                exports,
                file_path,
                is_production,
                config,
                composing,
            )?;
            // Before this file's own rules, which come last and win.
            (scoped.composed + &scoped.css, Some(scoped.classes))
        }
        None => (css_code, is_css_module.then(Vec::new)),
    };

    let css_code = if config.css.dark_mode != "off" {
        crate::css_advanced::generate_dark_mode_css(&css_code, &config.css.dark_mode)
    } else {
        css_code
    };

    let css_code = if is_production && config.css.optimize_custom_properties {
        crate::css_advanced::optimize_custom_properties(
            &css_code,
            config.css.minify_custom_property_names,
        )
    } else {
        css_code
    };

    let css_code = if config.css.scoped == "attribute" {
        let scope_hash = crate::css_advanced::generate_scope_hash(file_path);
        crate::css_advanced::scope_css_with_attribute(&css_code, &scope_hash)
    } else {
        css_code
    };

    let source_map = if config.source_maps {
        Some(crate::css_features::generate_css_source_map(
            file_path, source, &css_code,
        ))
    } else {
        None
    };

    Ok(TransformOutput {
        code: css_code,
        source_map,
        css_modules,
        is_css: true,
        extracted_css: None,
        is_worker: false,
        dynamic_imports: Vec::new(),
        content_hash: None,
    })
}

/// A CSS Module: its compiled text, class map and the text of the modules
/// it composes from.
struct Scoped {
    css: String,
    classes: Vec<(String, String)>,
    composed: String,
}

/// `_btn_1a2b3c`. The suffix comes from the file's place in the project, so
/// it is the same on every machine.
fn scope_suffix(file_path: &str, root: &std::path::Path) -> String {
    let file = crate::normalize_path(std::path::Path::new(file_path));
    let root = crate::normalize_path(root);
    let canonical = root.trim_end_matches('/');
    let rel = file.strip_prefix(canonical).unwrap_or(&file);
    let hash = blake3::hash(rel.trim_start_matches('/').as_bytes());
    format!("_{}", &hash.to_hex()[..6])
}

/// A class as written, as scoped, and what it composes: a class of the same
/// file (`true`) or a name to add as it is.
type ScopedClass = (String, String, Vec<(bool, String)>);

/// Names as Lightning CSS scoped them, with `composes` followed into other
/// files.
fn finish_scoping(
    mut css: String,
    exports: lightningcss::css_modules::CssModuleExports,
    file_path: &str,
    is_production: bool,
    config: &PledgeConfig,
    stack: &mut Vec<String>,
) -> Result<Scoped> {
    use lightningcss::css_modules::CssModuleReference as Ref;
    let file = std::path::Path::new(file_path);
    let mut exports: Vec<_> = exports.into_iter().collect();
    exports.sort_by(|a, b| a.0.cmp(&b.0));
    let mut classes: Vec<ScopedClass> = Vec::new();
    let mut composed = String::new();
    let mut others: std::collections::HashMap<String, Scoped> = Default::default();
    for (name, export) in exports {
        // `animation: spin` where `@keyframes spin` is in a global file.
        if export.is_referenced
            && ["keyframes ", ".", "#"]
                .iter()
                .all(|p| !css.contains(&format!("{p}{}", export.name)))
        {
            css = css.replace(&export.name, &name);
            continue;
        }
        let mut names = Vec::new();
        for reference in export.composes {
            match reference {
                Ref::Local { name } => names.push((true, name)),
                Ref::Global { name } => names.push((false, name)),
                Ref::Dependency {
                    name: wanted,
                    specifier,
                } => {
                    if !others.contains_key(&specifier) {
                        let other =
                            compile_composed(&specifier, file, is_production, config, stack)?;
                        composed.push_str(&other.css);
                        composed.push('\n');
                        others.insert(specifier.clone(), other);
                    }
                    let found = others[&specifier]
                        .classes
                        .iter()
                        .find(|(n, _)| *n == wanted)
                        .map(|(_, scoped)| scoped.clone());
                    let found = found.ok_or_else(|| {
                        anyhow::anyhow!(
                            "{}: `.{name}` composes `{wanted}` from \"{specifier}\", which has no class `{wanted}`",
                            crate::diagnostics::display_file(file_path, &config.root)
                        )
                    })?;
                    names.push((false, found));
                }
            }
        }
        classes.push((name, export.name, names));
    }
    // A class of this file brings along what it composes itself.
    fn collect(at: usize, classes: &[ScopedClass], out: &mut Vec<String>) {
        let (_, scoped, composed) = &classes[at];
        if out.contains(scoped) {
            return;
        }
        out.push(scoped.clone());
        for (local, name) in composed {
            match classes.iter().position(|(_, scoped, _)| scoped == name) {
                Some(next) if *local => collect(next, classes, out),
                _ if out.contains(name) => {}
                _ => out.push(name.clone()),
            }
        }
    }
    let classes = (0..classes.len())
        .map(|i| {
            let mut names = Vec::new();
            collect(i, &classes, &mut names);
            (classes[i].0.clone(), names.join(" "))
        })
        .collect();
    Ok(Scoped {
        css,
        classes,
        composed,
    })
}

/// The file `composes: … from "specifier"` names.
fn composed_file(
    specifier: &str,
    from: &std::path::Path,
    root: &std::path::Path,
) -> std::path::PathBuf {
    match specifier.strip_prefix('/') {
        Some(rest) => root.join(rest),
        None => super::env::lexical_normalize(
            &from
                .parent()
                .unwrap_or(std::path::Path::new("."))
                .join(specifier),
        ),
    }
}

fn compile_composed(
    specifier: &str,
    from: &std::path::Path,
    is_production: bool,
    config: &PledgeConfig,
    stack: &mut Vec<String>,
) -> Result<Scoped> {
    let file = composed_file(specifier, from, &config.root);
    let shown = crate::diagnostics::display_file(&from.to_string_lossy(), &config.root);
    let path = file.to_string_lossy().into_owned();
    if stack.contains(&path) {
        anyhow::bail!("{shown}: `composes` from \"{specifier}\" goes round in a circle");
    }
    let source = std::fs::read_to_string(&file).map_err(|e| {
        anyhow::anyhow!("{shown}: cannot read \"{specifier}\" to compose from: {e}")
    })?;
    stack.push(path.clone());
    let out = compile(&source, &path, is_production, config, stack, true)?;
    stack.pop();
    let (to, from) = (from.parent(), file.parent());
    let place = |css: String| match (from, to) {
        (Some(f), Some(t)) => crate::css_urls::rebase(&css, f, t),
        _ => css,
    };
    Ok(Scoped {
        css: place(out.code),
        classes: out.css_modules.unwrap_or_default(),
        composed: String::new(), // already in front of `css`
    })
}

/// Every other file the output of a stylesheet depends on.
pub fn stylesheet_inputs(
    source: &str,
    file_path: &str,
    config: &PledgeConfig,
) -> Vec<std::path::PathBuf> {
    let mut found = Vec::new();
    stylesheet_inputs_into(source, file_path, config, &mut found);
    found
}

fn stylesheet_inputs_into(
    source: &str,
    file_path: &str,
    config: &PledgeConfig,
    found: &mut Vec<std::path::PathBuf>,
) {
    #[cfg(feature = "sass")]
    if file_path.ends_with(".scss") || file_path.ends_with(".sass") {
        if ["@use", "@import", "@forward"]
            .iter()
            .any(|k| source.contains(k))
        {
            let (_, read) = compile_sass(source, file_path, false, config);
            found.extend(read);
        }
        return;
    }
    if source.contains("@import") {
        let resolve = crate::postcss::stylesheet_resolver(config);
        let inlined = crate::postcss::inline_css_imports(source, file_path, &config.root, &resolve);
        found.extend(inlined.read);
    }
    if is_css_module(file_path) && source.contains("composes") {
        static FROM: std::sync::OnceLock<regex::Regex> = std::sync::OnceLock::new();
        let from = FROM.get_or_init(|| {
            regex::Regex::new(r#"composes\s*:[^;}]*\bfrom\s+["']([^"']+)["']"#).unwrap()
        });
        for found_at in from.captures_iter(source) {
            let specifier = found_at[1].to_string();
            let file = composed_file(&specifier, std::path::Path::new(file_path), &config.root);
            if !found.contains(&file)
                && let Ok(source) = std::fs::read_to_string(&file)
            {
                found.push(file.clone());
                stylesheet_inputs_into(&source, &file.to_string_lossy(), config, found);
            }
        }
    }
}

fn is_css_module(file_path: &str) -> bool {
    [".module.css", ".module.scss", ".module.sass"]
        .iter()
        .any(|e| file_path.ends_with(e))
}

/// Rewrite the class selectors of a CSS Module to their scoped names
/// (production emit; BUGS-2026-12-17 pledgepack #23). Whole identifiers are
/// looked up in `map`, so `.btn` never rewrites the prefix of `.btn-primary`.
/// Strings, `url(...)` and numbers (`1.5em`, `.5em`) are left alone.
pub fn scope_css_module_classes(css: &str, map: &[(String, String)]) -> String {
    // Compiled modules are scoped already; a `.btn` left in one is global.
    let lookup: std::collections::HashMap<&str, &str> = map
        .iter()
        .map(|(o, s)| (o.as_str(), s.split(' ').next().unwrap_or(s)))
        .filter(|(_, s)| !css.contains(s))
        .collect();
    if lookup.is_empty() {
        return css.to_string();
    }
    let bytes = css.as_bytes();
    let mut out = String::with_capacity(css.len() + map.len() * 8);
    let mut i = 0;
    let mut copied = 0;
    while i < bytes.len() {
        match bytes[i] {
            q @ (b'"' | b'\'') => {
                i += 1;
                while i < bytes.len() && bytes[i] != q {
                    i += if bytes[i] == b'\\' { 2 } else { 1 };
                }
                i += 1;
            }
            b'u' if css[i..].starts_with("url(") => {
                i += css[i..].find(')').map_or(bytes.len() - i, |p| p + 1);
            }
            b'.' if i == 0 || !bytes[i - 1].is_ascii_digit() => {
                let start = i + 1;
                let mut end = start;
                while end < bytes.len() {
                    let c = bytes[end];
                    if c == b'\\' && end + 1 < bytes.len() {
                        end += 2;
                    } else if c.is_ascii_alphanumeric() || c == b'-' || c == b'_' || c >= 0x80 {
                        end += 1;
                    } else {
                        break;
                    }
                }
                let name = css.get(start..end).unwrap_or("");
                let numeric = name
                    .trim_start_matches('-')
                    .starts_with(|c: char| c.is_ascii_digit());
                if !numeric && let Some(scoped) = lookup.get(name) {
                    out.push_str(&css[copied..start]);
                    out.push_str(scoped);
                    copied = end;
                }
                i = end.max(i + 1);
            }
            _ => i += 1,
        }
    }
    out.push_str(&css[copied.min(css.len())..]);
    out
}

/// Module body (bundle runtime `exports` form) for a CSS Module: the class
/// map as the default export plus one named export per class.
pub fn css_module_js_body(map: &[(String, String)]) -> String {
    let mut obj = serde_json::Map::new();
    for (original, scoped) in map {
        obj.insert(original.clone(), serde_json::Value::String(scoped.clone()));
    }
    format!(
        "Object.defineProperty(exports,\"__esModule\",{{value:!0}});\nvar __m={};\nexports.default=__m;\nfor(var __k in __m)if(__k!==\"default\")exports[__k]=__m[__k];\n",
        serde_json::Value::Object(obj)
    )
}

/// Process CSS through a PostCSS-like pipeline
/// Supports Tailwind directives (@tailwind base/components/utilities)
/// and basic PostCSS plugins (autoprefixer is handled by Lightning CSS)
fn process_postcss(source: &str, _file_path: &str) -> String {
    let mut css = source.to_string();

    if css.contains("@tailwind") {
        css = process_tailwind_directives(&css);
    }

    if css.contains("@apply") {
        css = process_tailwind_apply(&css);
    }

    css
}

/// Replace @tailwind directives with generated utility CSS
fn process_tailwind_directives(css: &str) -> String {
    let mut result = css.to_string();

    result = result.replace("@tailwind base;", TAILWIND_BASE);
    result = result.replace("@tailwind base", TAILWIND_BASE);

    result = result.replace("@tailwind components;", TAILWIND_COMPONENTS);
    result = result.replace("@tailwind components", TAILWIND_COMPONENTS);

    result = result.replace("@tailwind utilities;", TAILWIND_UTILITIES);
    result = result.replace("@tailwind utilities", TAILWIND_UTILITIES);

    result
}

/// Process @apply directives (simplified — expands common utilities)
fn process_tailwind_apply(css: &str) -> String {
    let mut result = css.to_string();

    let utilities = [
        ("flex", "display: flex;"),
        ("inline-flex", "display: inline-flex;"),
        ("block", "display: block;"),
        ("inline-block", "display: inline-block;"),
        ("hidden", "display: none;"),
        ("grid", "display: grid;"),
        ("items-center", "align-items: center;"),
        ("items-start", "align-items: flex-start;"),
        ("items-end", "align-items: flex-end;"),
        ("justify-center", "justify-content: center;"),
        ("justify-between", "justify-content: space-between;"),
        ("justify-start", "justify-content: flex-start;"),
        ("justify-end", "justify-content: flex-end;"),
        ("flex-col", "flex-direction: column;"),
        ("flex-row", "flex-direction: row;"),
        ("flex-wrap", "flex-wrap: wrap;"),
        ("flex-1", "flex: 1 1 0%;"),
        ("flex-auto", "flex: 1 1 auto;"),
        ("flex-none", "flex: none;"),
        ("w-full", "width: 100%;"),
        ("w-auto", "width: auto;"),
        ("h-full", "height: 100%;"),
        ("h-auto", "height: auto;"),
        ("text-center", "text-align: center;"),
        ("text-left", "text-align: left;"),
        ("text-right", "text-align: right;"),
        ("font-bold", "font-weight: 700;"),
        ("font-semibold", "font-weight: 600;"),
        ("font-medium", "font-weight: 500;"),
        ("font-normal", "font-weight: 400;"),
        ("font-light", "font-weight: 300;"),
        ("rounded", "border-radius: 0.25rem;"),
        ("rounded-md", "border-radius: 0.375rem;"),
        ("rounded-lg", "border-radius: 0.5rem;"),
        ("rounded-xl", "border-radius: 0.75rem;"),
        ("rounded-full", "border-radius: 9999px;"),
        ("p-0", "padding: 0;"),
        ("p-1", "padding: 0.25rem;"),
        ("p-2", "padding: 0.5rem;"),
        ("p-3", "padding: 0.75rem;"),
        ("p-4", "padding: 1rem;"),
        ("p-6", "padding: 1.5rem;"),
        ("p-8", "padding: 2rem;"),
        ("m-0", "margin: 0;"),
        ("m-1", "margin: 0.25rem;"),
        ("m-2", "margin: 0.5rem;"),
        ("m-4", "margin: 1rem;"),
        ("m-auto", "margin: auto;"),
        ("mx-auto", "margin-left: auto; margin-right: auto;"),
        ("gap-1", "gap: 0.25rem;"),
        ("gap-2", "gap: 0.5rem;"),
        ("gap-4", "gap: 1rem;"),
        ("gap-6", "gap: 1.5rem;"),
        ("bg-white", "background-color: #fff;"),
        ("bg-black", "background-color: #000;"),
        ("bg-transparent", "background-color: transparent;"),
        ("text-white", "color: #fff;"),
        ("text-black", "color: #000;"),
        ("overflow-hidden", "overflow: hidden;"),
        ("overflow-auto", "overflow: auto;"),
        ("overflow-scroll", "overflow: scroll;"),
        ("cursor-pointer", "cursor: pointer;"),
        ("cursor-default", "cursor: default;"),
        ("relative", "position: relative;"),
        ("absolute", "position: absolute;"),
        ("fixed", "position: fixed;"),
        ("sticky", "position: sticky;"),
        ("top-0", "top: 0;"),
        ("bottom-0", "bottom: 0;"),
        ("left-0", "left: 0;"),
        ("right-0", "right: 0;"),
        ("z-0", "z-index: 0;"),
        ("z-10", "z-index: 10;"),
        ("z-50", "z-index: 50;"),
        ("shadow", "box-shadow: 0 1px 3px rgba(0,0,0,0.1);"),
        ("shadow-md", "box-shadow: 0 4px 6px rgba(0,0,0,0.1);"),
        ("shadow-lg", "box-shadow: 0 10px 15px rgba(0,0,0,0.1);"),
        ("transition", "transition: all 0.15s ease;"),
        ("transition-all", "transition: all 0.15s ease;"),
        ("duration-200", "transition-duration: 200ms;"),
        ("duration-300", "transition-duration: 300ms;"),
    ];

    for (name, props) in &utilities {
        let pattern = format!("@apply {};", name);
        let replacement = format!("/* @apply {} */ {}", name, props);
        result = result.replace(&pattern, &replacement);
    }

    while let Some(start) = result.find("@apply ") {
        let after = &result[start + 7..];
        if let Some(semi) = after.find(';') {
            let utilities_str = &after[..semi];
            let mut expanded = String::new();
            for util in utilities_str.split_whitespace() {
                let found = utilities.iter().find(|(n, _)| *n == util);
                if let Some((_, props)) = found {
                    expanded.push_str(props);
                    expanded.push(' ');
                }
            }
            if !expanded.is_empty() {
                result.replace_range(start..start + 7 + semi + 1, expanded.trim());
            } else {
                result.replace_range(start..start + 7 + semi + 1, "");
            }
        } else {
            break;
        }
    }

    result
}

/// Tailwind base reset CSS
const TAILWIND_BASE: &str = r#"
*, ::before, ::after { box-sizing: border-box; border: 0 solid; }
html { -webkit-text-size-adjust: 100%; line-height: 1.5; }
body { margin: 0; font-family: inherit; }
hr { border-top-width: 1px; }
h1, h2, h3, h4, h5, h6 { font-size: inherit; font-weight: inherit; }
a { color: inherit; text-decoration: inherit; }
b, strong { font-weight: bolder; }
code, kbd, samp, pre { font-family: monospace; }
img, svg, video, canvas, audio, iframe, embed, object { display: block; vertical-align: middle; }
button, input, optgroup, select, textarea { font-family: inherit; font-size: 100%; margin: 0; }
button, select { text-transform: none; }
button, [type="button"], [type="reset"], [type="submit"] { -webkit-appearance: button; }
table { border-collapse: collapse; }
"#;

/// Tailwind component classes
const TAILWIND_COMPONENTS: &str = r#"
.container { width: 100%; margin-left: auto; margin-right: auto; }
@media (min-width: 640px) { .container { max-width: 640px; } }
@media (min-width: 768px) { .container { max-width: 768px; } }
@media (min-width: 1024px) { .container { max-width: 1024px; } }
@media (min-width: 1280px) { .container { max-width: 1280px; } }
@media (min-width: 1536px) { .container { max-width: 1536px; } }
"#;

/// Tailwind utility classes (subset)
const TAILWIND_UTILITIES: &str = r#"
.flex { display: flex; }
.inline-flex { display: inline-flex; }
.block { display: block; }
.inline-block { display: inline-block; }
.hidden { display: none; }
.grid { display: grid; }
.items-center { align-items: center; }
.items-start { align-items: flex-start; }
.items-end { align-items: flex-end; }
.justify-center { justify-content: center; }
.justify-between { justify-content: space-between; }
.justify-start { justify-content: flex-start; }
.justify-end { justify-content: flex-end; }
.flex-col { flex-direction: column; }
.flex-row { flex-direction: row; }
.flex-wrap { flex-wrap: wrap; }
.flex-1 { flex: 1 1 0%; }
.w-full { width: 100%; }
.w-auto { width: auto; }
.h-full { height: 100%; }
.h-auto { height: auto; }
.text-center { text-align: center; }
.text-left { text-align: left; }
.text-right { text-align: right; }
.font-bold { font-weight: 700; }
.font-semibold { font-weight: 600; }
.font-medium { font-weight: 500; }
.font-normal { font-weight: 400; }
.rounded { border-radius: 0.25rem; }
.rounded-md { border-radius: 0.375rem; }
.rounded-lg { border-radius: 0.5rem; }
.rounded-xl { border-radius: 0.75rem; }
.rounded-full { border-radius: 9999px; }
.p-0 { padding: 0; }
.p-1 { padding: 0.25rem; }
.p-2 { padding: 0.5rem; }
.p-3 { padding: 0.75rem; }
.p-4 { padding: 1rem; }
.p-6 { padding: 1.5rem; }
.p-8 { padding: 2rem; }
.m-0 { margin: 0; }
.m-4 { margin: 1rem; }
.m-auto { margin: auto; }
.mx-auto { margin-left: auto; margin-right: auto; }
.gap-2 { gap: 0.5rem; }
.gap-4 { gap: 1rem; }
.gap-6 { gap: 1.5rem; }
.bg-white { background-color: #fff; }
.bg-black { background-color: #000; }
.text-white { color: #fff; }
.text-black { color: #000; }
.overflow-hidden { overflow: hidden; }
.overflow-auto { overflow: auto; }
.relative { position: relative; }
.absolute { position: absolute; }
.fixed { position: fixed; }
.sticky { position: sticky; }
.top-0 { top: 0; }
.bottom-0 { bottom: 0; }
.left-0 { left: 0; }
.right-0 { right: 0; }
.z-10 { z-index: 10; }
.z-50 { z-index: 50; }
.shadow { box-shadow: 0 1px 3px rgba(0,0,0,0.1); }
.shadow-md { box-shadow: 0 4px 6px rgba(0,0,0,0.1); }
.shadow-lg { box-shadow: 0 10px 15px rgba(0,0,0,0.1); }
.transition { transition: all 0.15s ease; }
.cursor-pointer { cursor: pointer; }
"#;

pub(super) fn transform_sass(
    source: &str,
    file_path: &str,
    is_production: bool,
    config: &PledgeConfig,
) -> Result<TransformOutput> {
    #[cfg(not(feature = "sass"))]
    {
        let _ = (source, is_production, config);
        anyhow::bail!(
            "{file_path}: Sass is not built into this pledgepack binary (an optional feature \
             since 0.5.0). Install a build with it: `cargo install --git \
         https://github.com/pledgeandgrow/pledgepack pledgepack-cli --features sass`"
        );
    }
    #[cfg(feature = "sass")]
    transform_sass_with_grass(source, file_path, is_production, config)
}

/// Compile Sass and list the files it loads, relative to the stylesheet, the
/// project and the packages around it.
#[cfg(feature = "sass")]
fn compile_sass(
    source: &str,
    file_path: &str,
    is_production: bool,
    config: &PledgeConfig,
) -> (Result<String>, Vec<std::path::PathBuf>) {
    use grass::{Fs, Options, OutputStyle};
    use std::path::{Path, PathBuf};

    /// Reads files and remembers which.
    #[derive(Debug)]
    struct Recorder(std::sync::Mutex<Vec<PathBuf>>);
    impl Recorder {
        /// `~pkg/x`, webpack's spelling of a package path.
        fn real(path: &Path) -> PathBuf {
            path.components()
                .map(|c| {
                    let c = c.as_os_str();
                    match c.to_str().and_then(|s| s.strip_prefix('~')) {
                        Some(rest) if !rest.is_empty() && !rest.contains('~') => rest.into(),
                        _ => c.to_os_string(),
                    }
                })
                .collect()
        }
        fn find(&self, path: &Path, is: fn(&Path) -> bool) -> Option<PathBuf> {
            if is(path) {
                return Some(path.to_path_buf());
            }
            Some(Self::real(path)).filter(|p| is(p))
        }
    }
    impl Fs for Recorder {
        fn is_dir(&self, path: &Path) -> bool {
            self.find(path, Path::is_dir).is_some()
        }
        fn is_file(&self, path: &Path) -> bool {
            self.find(path, Path::is_file).is_some()
        }
        fn read(&self, path: &Path) -> std::io::Result<Vec<u8>> {
            let path = self
                .find(path, Path::is_file)
                .unwrap_or_else(|| path.to_path_buf());
            if let Ok(mut seen) = self.0.lock()
                && !seen.contains(&path)
            {
                seen.push(path.clone());
            }
            std::fs::read(path)
        }
    }

    let recorder = Recorder(Default::default());
    let dir = Path::new(file_path).parent().unwrap_or(&config.root);
    let mut options = Options::default()
        .style(if is_production {
            OutputStyle::Compressed
        } else {
            OutputStyle::Expanded
        })
        .input_syntax(if file_path.ends_with(".sass") {
            grass::InputSyntax::Sass
        } else {
            grass::InputSyntax::Scss
        })
        .fs(&recorder)
        .load_path(dir);
    for folder in dir.ancestors() {
        let packages = folder.join("node_modules");
        if packages.is_dir() {
            options = options.load_path(packages);
        }
    }
    options = options.load_path(&config.root);
    let css = grass::from_string(source, &options).map_err(|e| {
        anyhow::anyhow!(
            "Sass compilation error in {}: {}",
            crate::diagnostics::display_file(file_path, &config.root),
            e
        )
    });
    (css, recorder.0.into_inner().unwrap_or_default())
}

#[cfg(feature = "sass")]
fn transform_sass_with_grass(
    source: &str,
    file_path: &str,
    is_production: bool,
    config: &PledgeConfig,
) -> Result<TransformOutput> {
    let css = compile_sass(source, file_path, is_production, config).0?;
    // Prefixes, nesting, CSS Modules and the rest are those of plain CSS.
    let mut out = transform_css(&css, file_path, is_production, config)?;
    if config.source_maps && out.is_css {
        out.source_map = Some(crate::css_features::generate_css_source_map(
            file_path, source, &out.code,
        ));
    }
    Ok(out)
}

#[cfg(test)]
mod css_modules_tests {
    use super::*;
    use crate::config::PledgeConfig;

    fn project(files: &[(&str, &str)]) -> (tempfile::TempDir, PledgeConfig) {
        let t = tempfile::tempdir().unwrap();
        let root = t.path().canonicalize().unwrap();
        for (f, text) in files {
            let f = root.join(f);
            std::fs::create_dir_all(f.parent().unwrap()).unwrap();
            std::fs::write(f, text).unwrap();
        }
        let config = PledgeConfig {
            root,
            ..Default::default()
        };
        (t, config)
    }

    fn run(
        config: &PledgeConfig,
        file: &str,
    ) -> (String, std::collections::BTreeMap<String, String>) {
        let path = config.root.join(file);
        let source = std::fs::read_to_string(&path).unwrap();
        let out = transform_css(&source, path.to_str().unwrap(), true, config).unwrap();
        let map = out.css_modules.unwrap();
        // What the emitters do with it changes nothing more.
        assert_eq!(scope_css_module_classes(&out.code, &map), out.code);
        (out.code, map.into_iter().collect())
    }

    #[test]
    fn every_kind_of_selector_is_scoped() {
        let (_t, config) = project(&[(
            "a.module.css",
            ".one.two:not(.three) > li.four { x: y }\n:global(.one) .five { a: b }\n.md\\:w { c: d }\n@media print { .six { background: url(./x.png) } }\n@keyframes in { from { opacity: 0 } }\n.six { animation: in 1s, spin 2s; content: \".one\" }",
        )]);
        let (css, map) = run(&config, "a.module.css");
        for name in ["one", "two", "three", "four", "five", "six", "in", "md:w"] {
            assert!(map.contains_key(name), "{name}: {map:?}");
        }
        assert!(!map.contains_key("spin"), "{map:?}");
        assert!(
            css.contains(&format!(
                ".{}.{}:not(.{})",
                map["one"], map["two"], map["three"]
            )),
            "{css}"
        );
        assert!(css.contains(&format!("li.{}", map["four"])), "{css}");
        assert!(css.contains(&format!(".one .{}", map["five"])), "{css}");
        assert!(css.contains(&format!("@keyframes {}", map["in"])), "{css}");
        assert!(css.contains("spin") && !css.contains("_spin"), "{css}");
        assert!(css.contains("\".one\""), "{css}");
    }

    #[test]
    fn composes_adds_the_other_classes_and_their_rules() {
        let (_t, config) = project(&[
            (
                "a.module.css",
                ".base { color: red }\n.btn { composes: base; composes: big from './ui/b.module.css'; composes: g from global; margin: 0 }",
            ),
            (
                "ui/b.module.css",
                ".huge { font-size: 9px }\n.big { composes: huge; background: url(./i.png) }",
            ),
            (
                "bad.module.css",
                ".x { composes: nope from './ui/b.module.css' }",
            ),
            (
                "loop.module.css",
                ".x { composes: y from './loop2.module.css' }",
            ),
            (
                "loop2.module.css",
                ".y { composes: x from './loop.module.css' }",
            ),
        ]);
        let (css, map) = run(&config, "a.module.css");
        let (_, other) = run(&config, "ui/b.module.css");
        assert_eq!(
            map["btn"].split(' ').collect::<Vec<_>>().len(),
            5,
            "{map:?}"
        );
        assert!(
            map["btn"].contains(&map["base"]) && map["btn"].contains(&other["big"]),
            "{map:?}"
        );
        assert!(map["btn"].ends_with(" g"), "{map:?}");
        assert!(
            css.contains("ui/i.png") && !css.contains("composes"),
            "{css}"
        );
        assert!(
            css.find("font-size").unwrap() < css.find("margin").unwrap(),
            "{css}"
        );
        let failure = |file: &str| {
            let path = config.root.join(file);
            let source = std::fs::read_to_string(&path).unwrap();
            transform_css(&source, path.to_str().unwrap(), true, &config)
                .err()
                .unwrap()
                .to_string()
        };
        // Through a class of the same file.
        std::fs::write(
            config.root.join("deep.module.css"),
            ".top { composes: mid }\n.mid { composes: low; composes: big from './ui/b.module.css' }\n.low { x: y }",
        )
        .unwrap();
        let (_, deep) = run(&config, "deep.module.css");
        for name in [&deep["mid"], &deep["low"], &other["big"]] {
            assert!(deep["top"].contains(name.as_str()), "{deep:?}");
        }
        assert!(failure("bad.module.css").contains("has no class `nope`"));
        assert!(failure("loop.module.css").contains("circle"));
        // An edit of the composed file must not leave a stale result.
        let source = std::fs::read_to_string(config.root.join("a.module.css")).unwrap();
        let inputs = stylesheet_inputs(
            &source,
            config.root.join("a.module.css").to_str().unwrap(),
            &config,
        );
        assert_eq!(inputs.len(), 1, "{inputs:?}");
    }

    #[test]
    fn class_names_do_not_depend_on_the_folder() {
        let one = project(&[("s/a.module.css", ".a { x: y }")]);
        let two = project(&[
            ("s/a.module.css", ".a { x: y }"),
            ("s/b.module.css", ".a { x: y }"),
        ]);
        assert_eq!(run(&one.1, "s/a.module.css"), run(&two.1, "s/a.module.css"));
        assert_ne!(run(&two.1, "s/a.module.css"), run(&two.1, "s/b.module.css"));
    }

    #[test]
    fn a_missing_import_is_an_error_with_its_place() {
        let (_t, config) = project(&[]);
        let file = config.root.join("a.css");
        let e = transform_css(
            "a { b: c }\n@import './nope.css';",
            file.to_str().unwrap(),
            true,
            &config,
        )
        .err()
        .unwrap()
        .to_string();
        assert!(e.contains("nope.css") && e.contains("a.css:2:"), "{e}");
    }

    #[cfg(feature = "sass")]
    #[test]
    fn sass_loads_files_and_gets_the_css_treatment() {
        let (_t, config) = project(&[
            (
                "src/a.module.scss",
                "@use './vars' as v;\n@import '~kit/theme';\n.a { color: v.$c; .b & { user-select: none } }",
            ),
            ("src/_vars.scss", "$c: rgb(1, 2, 3);"),
            ("node_modules/kit/_theme.scss", ".kit { x: y }"),
        ]);
        let path = config.root.join("src/a.module.scss");
        let path = path.to_str().unwrap();
        let source = std::fs::read_to_string(path).unwrap();
        let out = transform_sass(&source, path, true, &config).unwrap();
        let map = out.css_modules.unwrap();
        assert_eq!(map.len(), 3, "{map:?}");
        assert!(
            out.code.contains("#010203") && out.code.contains(&map[0].1),
            "{}",
            out.code
        );
        assert_eq!(stylesheet_inputs(&source, path, &config).len(), 2);
    }
}
