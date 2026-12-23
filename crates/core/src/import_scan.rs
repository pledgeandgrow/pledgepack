//! What a module imports, read from its syntax tree.
//!
//! The dev server, the dependency pre-bundler and the production graph walk
//! each used to search the source text for `from "`, `import(` and
//! `require(`. Text search takes code samples in template strings, comments
//! and JSX text for imports, and misses `import/* c */x from "y"`,
//! `"./\u0061"` and anything split over lines in an unusual way. This module
//! is the one scanner all of them share.

use crate::module::ModuleKind;
use oxc::allocator::Allocator;
use oxc::ast::ast::*;
use oxc::ast_visit::{Visit, walk};
use oxc::parser::Parser;
use oxc::span::{SourceType, Span};
use std::path::Path;

/// How a module names a dependency.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ImportKind {
    /// `import … from "x"`, `import "x"`.
    Static,
    /// `export … from "x"`.
    ReExport,
    /// `import("x")` with a literal argument.
    Dynamic,
    /// `require("x")` with a literal argument.
    Require,
    /// `new Worker(new URL("x", …))` / `new SharedWorker(…)`.
    Worker,
}

/// One dependency a module names.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ImportRef {
    /// The specifier as the program sees it (escapes decoded).
    pub specifier: String,
    /// Byte range of the string literal in the source, quotes included.
    pub start: usize,
    pub end: usize,
    pub kind: ImportKind,
    /// The program may do without this dependency: a `require` inside a `try`
    /// block, or one that calls a parameter named `require` (UMD wrappers
    /// pass the real one, others something else). Bundlers leave such a call
    /// alone when nothing provides it.
    pub optional: bool,
}

/// The source type [`crate::transform`] parses `file` with.
fn source_type(file: &Path, kind: ModuleKind) -> SourceType {
    SourceType::from_path(file).unwrap_or_else(|_| match kind {
        ModuleKind::Tsx => SourceType::tsx(),
        ModuleKind::TypeScript => SourceType::ts(),
        ModuleKind::Jsx => SourceType::jsx(),
        _ => SourceType::mjs(),
    })
}

/// The imports of `source`, in source order. Type-only imports and exports
/// are left out: they are gone once the file is compiled. `None` when the
/// file does not parse, so the caller can let the transform report why.
pub fn scan(source: &str, file: &Path, kind: ModuleKind) -> Option<Vec<ImportRef>> {
    // Nothing to find: skip the parse (most generated data modules).
    if !source.contains("import")
        && !source.contains("require")
        && !source.contains("export")
        && !source.contains("Worker")
    {
        return Some(Vec::new());
    }
    let allocator = Allocator::default();
    let ret = Parser::new(&allocator, source, source_type(file, kind)).parse();
    if ret.panicked {
        return None;
    }
    let mut v = Scanner::default();
    v.visit_program(&ret.program);
    v.found.sort_by_key(|i| i.start);
    Some(v.found)
}

#[derive(Default)]
struct Scanner {
    found: Vec<ImportRef>,
    /// Nesting depth of `try` blocks (not their handlers).
    in_try: usize,
    /// Nesting depth of functions with a parameter named `require`.
    own_require: usize,
}

impl Scanner {
    fn push(&mut self, specifier: String, span: Span, kind: ImportKind) {
        self.found.push(ImportRef {
            specifier,
            start: span.start as usize,
            end: span.end as usize,
            kind,
            optional: kind == ImportKind::Require && self.in_try + self.own_require > 0,
        });
    }
}

fn takes_require(params: &FormalParameters<'_>) -> bool {
    params.items.iter().any(|p| {
        p.pattern
            .get_binding_identifiers()
            .iter()
            .any(|b| b.name == "require")
    })
}

/// The value of a string literal or a template without `${…}`.
fn literal(e: &Expression<'_>) -> Option<(String, Span)> {
    match e {
        Expression::StringLiteral(s) => Some((s.value.to_string(), s.span)),
        Expression::TemplateLiteral(t) if t.expressions.is_empty() => {
            let text = t.quasis.first()?.value.cooked.as_ref()?.to_string();
            Some((text, t.span))
        }
        Expression::ParenthesizedExpression(p) => literal(&p.expression),
        _ => None,
    }
}

impl<'a> Visit<'a> for Scanner {
    fn visit_import_declaration(&mut self, it: &ImportDeclaration<'a>) {
        // `import { type A, type B } from "x"` compiles to nothing, like
        // `import type`; `import {} from "x"` still runs the module.
        let types_only = it.import_kind.is_type()
            || it.specifiers.as_ref().is_some_and(|list| {
                !list.is_empty()
                    && list.iter().all(|s| {
                        matches!(s, ImportDeclarationSpecifier::ImportSpecifier(s) if s.import_kind.is_type())
                    })
            });
        if !types_only {
            self.push(
                it.source.value.to_string(),
                it.source.span,
                ImportKind::Static,
            );
        }
    }

    fn visit_export_all_declaration(&mut self, it: &ExportAllDeclaration<'a>) {
        if !it.export_kind.is_type() {
            self.push(
                it.source.value.to_string(),
                it.source.span,
                ImportKind::ReExport,
            );
        }
    }

    fn visit_export_named_declaration(&mut self, it: &ExportNamedDeclaration<'a>) {
        if let Some(source) = &it.source {
            let types_only = it.export_kind.is_type()
                || (!it.specifiers.is_empty()
                    && it.specifiers.iter().all(|s| s.export_kind.is_type()));
            if !types_only {
                self.push(source.value.to_string(), source.span, ImportKind::ReExport);
            }
        }
        walk::walk_export_named_declaration(self, it);
    }

    fn visit_ts_import_equals_declaration(&mut self, it: &TSImportEqualsDeclaration<'a>) {
        // `import x = require("x")`
        if !it.import_kind.is_type()
            && let TSModuleReference::ExternalModuleReference(r) = &it.module_reference
        {
            self.push(
                r.expression.value.to_string(),
                r.expression.span,
                ImportKind::Require,
            );
        }
    }

    fn visit_import_expression(&mut self, it: &ImportExpression<'a>) {
        if let Some((spec, span)) = literal(&it.source) {
            self.push(spec, span, ImportKind::Dynamic);
        }
        walk::walk_import_expression(self, it);
    }

    fn visit_call_expression(&mut self, it: &CallExpression<'a>) {
        if matches!(&it.callee, Expression::Identifier(id) if id.name == "require")
            && let Some((spec, span)) = it
                .arguments
                .first()
                .and_then(|a| a.as_expression())
                .and_then(literal)
            && !spec.is_empty()
        {
            self.push(spec, span, ImportKind::Require);
        }
        walk::walk_call_expression(self, it);
    }

    fn visit_new_expression(&mut self, it: &NewExpression<'a>) {
        if matches!(&it.callee, Expression::Identifier(id) if id.name == "Worker" || id.name == "SharedWorker")
            && let Some(Expression::NewExpression(url)) =
                it.arguments.first().and_then(|a| a.as_expression())
            && matches!(&url.callee, Expression::Identifier(id) if id.name == "URL")
            && let Some((spec, span)) = url
                .arguments
                .first()
                .and_then(|a| a.as_expression())
                .and_then(literal)
        {
            self.push(spec, span, ImportKind::Worker);
        }
        walk::walk_new_expression(self, it);
    }

    fn visit_function(&mut self, it: &Function<'a>, flags: oxc::semantic::ScopeFlags) {
        let own = usize::from(takes_require(&it.params));
        self.own_require += own;
        walk::walk_function(self, it, flags);
        self.own_require -= own;
    }

    fn visit_arrow_function_expression(&mut self, it: &ArrowFunctionExpression<'a>) {
        let own = usize::from(takes_require(&it.params));
        self.own_require += own;
        walk::walk_arrow_function_expression(self, it);
        self.own_require -= own;
    }

    fn visit_try_statement(&mut self, it: &TryStatement<'a>) {
        self.in_try += 1;
        self.visit_block_statement(&it.block);
        self.in_try -= 1;
        if let Some(h) = &it.handler {
            self.visit_catch_clause(h);
        }
        if let Some(f) = &it.finalizer {
            self.visit_block_statement(f);
        }
    }
}

/// Replace specifiers in `source`: `rewrite` gets each import and returns the
/// text to put in its place, or `None` to keep it. Quotes are added here.
/// `None` when the file does not parse.
pub fn rewrite(
    source: &str,
    file: &Path,
    kind: ModuleKind,
    mut rewrite: impl FnMut(&ImportRef) -> Option<String>,
) -> Option<String> {
    let found = scan(source, file, kind)?;
    let mut out = String::with_capacity(source.len() + found.len() * 16);
    let mut at = 0;
    for import in &found {
        if let Some(new) = rewrite(import) {
            out.push_str(&source[at..import.start]);
            let quote = source.as_bytes()[import.start];
            if quote == b'\'' && !new.contains(['\'', '\\', '\n', '\r']) {
                out.push_str(&format!("'{new}'"));
            } else {
                out.push_str(&crate::bundle::js_str_pub(&new));
            }
            at = import.end;
        }
    }
    out.push_str(&source[at..]);
    Some(out)
}

/// A specifier that names a package (or an alias) rather than a file or a
/// URL: not `./x`, `/x`, `https://x`, `data:…` or `node:fs`.
pub fn is_bare(specifier: &str) -> bool {
    !specifier.is_empty() && !specifier.starts_with(['.', '/', '\\']) && !has_scheme(specifier)
}

/// `https:`, `data:`, `node:`, `C:` …: a scheme before any `/`.
fn has_scheme(specifier: &str) -> bool {
    specifier.split_once(':').is_some_and(|(scheme, _)| {
        scheme
            .chars()
            .next()
            .is_some_and(|c| c.is_ascii_alphabetic())
            && scheme
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || matches!(c, '+' | '-' | '.'))
    })
}

/// The dependency specifiers of a module, in the order the build walks them:
/// imports and `import()`, then `require`, then workers (marked `?worker`).
/// MDX and files that do not parse fall back to a text search; the transform
/// reports the syntax error.
pub fn dependencies(source: &str, file: &Path, kind: ModuleKind) -> Vec<String> {
    let script = is_script(kind);
    if !script && kind != ModuleKind::Mdx {
        return Vec::new();
    }
    if script && let Some(found) = scan(source, file, kind) {
        let (mut imports, mut requires, mut workers) = (Vec::new(), Vec::new(), Vec::new());
        for i in found {
            match i.kind {
                ImportKind::Require => requires.push(i.specifier),
                ImportKind::Worker => workers.push(format!("{}?worker", i.specifier)),
                _ => imports.push(i.specifier),
            }
        }
        imports.append(&mut requires);
        imports.append(&mut workers);
        return imports;
    }
    let (_, offsets) = pledgepack_native_sys::summarize_module(source.as_bytes());
    let mut deps: Vec<String> = offsets
        .into_iter()
        .filter_map(|o| crate::engine::extract_module_specifier(source, o))
        .collect();
    deps.extend(crate::task_transform::scan_require_specifiers(source));
    deps.extend(
        crate::task_transform::scan_worker_specifiers(source)
            .into_iter()
            .map(|s| format!("{s}?worker")),
    );
    deps
}

/// What to do about `specifier`, which `importer` names and nothing provides.
pub fn missing_help(specifier: &str, importer: &Path, root: &Path) -> Option<String> {
    if specifier.starts_with("./") || specifier.starts_with("../") {
        let target = importer.parent()?.join(specifier);
        if target.is_dir() {
            return Some(format!("{specifier} is a directory without an index file"));
        }
        let name = specifier.rsplit('/').next()?;
        let near = nearest_file(target.parent()?, name)?;
        let dir = &specifier[..specifier.len() - name.len()];
        return Some(format!("did you mean \"{dir}{near}\"?"));
    }
    if let Some(name) = specifier.strip_prefix("node:") {
        return Some(format!(
            "{name} is part of Node.js and does not exist in a browser: import it only in server code"
        ));
    }
    if !is_bare(specifier) || specifier.starts_with('#') {
        return None;
    }
    if specifier.starts_with("@/") || specifier.starts_with("~/") {
        let prefix = &specifier[..1];
        return Some(format!(
            "\"{prefix}/\" is not an alias here: add {{ \"from\": \"{prefix}\", \"to\": \"./src\" }} \
             to resolveAlias, or \"{prefix}/*\" to compilerOptions.paths in tsconfig.json"
        ));
    }
    let package = crate::client_v3::bare_package_name(specifier)?;
    let installed = importer
        .ancestors()
        .chain(root.ancestors())
        .map(|dir| dir.join("node_modules").join(&package))
        .find(|dir| dir.join("package.json").is_file());
    if installed.is_some() {
        let sub = specifier[package.len()..].trim_start_matches('/');
        return Some(if sub.is_empty() {
            format!("{package} is installed, but its package.json names no entry file that exists")
        } else {
            format!("{package} is installed, but it has no \"{sub}\" to import")
        });
    }
    let own: Vec<String> = std::fs::read_to_string(root.join("package.json"))
        .ok()
        .and_then(|t| serde_json::from_str::<serde_json::Value>(&t).ok())
        .map(|pkg| {
            ["dependencies", "devDependencies", "optionalDependencies"]
                .iter()
                .filter_map(|k| pkg.get(k)?.as_object())
                .flat_map(|deps| deps.keys().cloned())
                .collect()
        })
        .unwrap_or_default();
    let listed = own.contains(&package);
    let manager = package_manager(root);
    Some(if listed {
        format!("{package} is in package.json but not installed: run `{manager} install`")
    } else {
        let add = if manager == "npm" { "install" } else { "add" };
        // A slip of the finger should not become an install of whatever
        // someone published under that name.
        let near = own
            .iter()
            .find(|o| o.len() > 3 && crate::config_validate::levenshtein(o, &package) <= 2)
            .map(|o| format!("Did you mean {o}? If not, "))
            .unwrap_or_default();
        if near.is_empty() {
            format!("{package} is not installed: run `{manager} {add} {package}`")
        } else {
            format!("{package} is not installed. {near}install it with `{manager} {add} {package}`")
        }
    })
}

/// The package manager whose lockfile the project (or its workspace) has.
fn package_manager(root: &Path) -> &'static str {
    for dir in root.ancestors() {
        for (lock, name) in [
            ("pnpm-lock.yaml", "pnpm"),
            ("yarn.lock", "yarn"),
            ("bun.lock", "bun"),
            ("bun.lockb", "bun"),
            ("package-lock.json", "npm"),
        ] {
            if dir.join(lock).is_file() {
                return name;
            }
        }
    }
    "npm"
}

/// The file of `dir` whose name is closest to `name` (extensions of scripts
/// are not needed to import one, so they are left off), if one is close.
fn nearest_file(dir: &Path, name: &str) -> Option<String> {
    let lower = name.to_lowercase();
    let mut best: Option<(usize, String)> = None;
    for entry in std::fs::read_dir(dir).ok()?.flatten().take(5000) {
        let file = entry.file_name().to_string_lossy().into_owned();
        if file.starts_with('.') {
            continue;
        }
        let short = ["tsx", "ts", "jsx", "js", "mjs"]
            .iter()
            .find_map(|ext| file.strip_suffix(ext)?.strip_suffix('.'))
            .unwrap_or(&file);
        let distance = crate::config_validate::levenshtein(&lower, &short.to_lowercase());
        let limit = (name.chars().count() / 3).clamp(1, 3);
        let candidate = (distance, short.to_string());
        if distance <= limit && best.as_ref().is_none_or(|b| candidate < *b) {
            best = Some(candidate);
        }
    }
    best.map(|(_, name)| name)
}

/// Whether the kind is compiled by the JavaScript transform.
pub fn is_script(kind: ModuleKind) -> bool {
    matches!(
        kind,
        ModuleKind::JavaScript
            | ModuleKind::TypeScript
            | ModuleKind::Jsx
            | ModuleKind::Tsx
            | ModuleKind::Worker
            | ModuleKind::SharedWorker
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    fn specs(src: &str, file: &str) -> Vec<String> {
        scan(src, Path::new(file), ModuleKind::Unknown)
            .expect("parses")
            .into_iter()
            .map(|i| i.specifier)
            .collect()
    }

    #[test]
    fn code_samples_and_comments_are_not_imports() {
        let src = r#"
// import a from "nope-a";
/* export * from "nope-b"; */
const sample = `
import c from "nope-c";
export { x } from "nope-d";
`;
const s = "import('nope-e')";
const o = { import: 1, from: "nope-f" };
const re = /require("nope-g")/;
const el = <p>import x from "nope-h"</p>;
import real from "./real";
"#;
        assert_eq!(specs(src, "a.tsx"), ["./real"]);
    }

    #[test]
    fn every_import_form_is_found_in_order_with_its_range() {
        let src = "import/*c*/a from/*d*/'./a'\nimport './b';export * from \"./c\";export {x} from './d';const e=import('./e');const f=require(`./f`);new Worker(new URL('./g',import.meta.url));import h from './\\u0068';";
        let found = scan(src, Path::new("x.js"), ModuleKind::JavaScript).unwrap();
        let names: Vec<_> = found.iter().map(|i| i.specifier.as_str()).collect();
        assert_eq!(
            names,
            ["./a", "./b", "./c", "./d", "./e", "./f", "./g", "./h"]
        );
        assert_eq!(&src[found[0].start..found[0].end], "'./a'");
        use ImportKind::*;
        let kinds: Vec<_> = found.iter().map(|i| i.kind).collect();
        assert_eq!(
            kinds,
            [
                Static, Static, ReExport, ReExport, Dynamic, Require, Worker, Static
            ]
        );
    }

    #[test]
    fn type_only_imports_are_left_out() {
        let src = "import type { A } from './t1';\nimport { type B } from './t2';\nexport type { C } from './t3';\nexport type * from './t4';\nimport { type D, e } from './v1';\nimport {} from './v2';\nimport q = require('./v3');\n";
        assert_eq!(specs(src, "a.ts"), ["./v1", "./v2", "./v3"]);
    }

    #[test]
    fn a_require_in_a_try_block_is_optional() {
        let src = "try { require('a') } catch { require('b') } require('c')";
        let found = scan(src, Path::new("x.cjs"), ModuleKind::JavaScript).unwrap();
        let optional: Vec<_> = found
            .iter()
            .map(|i| (i.specifier.as_str(), i.optional))
            .collect();
        assert_eq!(optional, [("a", true), ("b", false), ("c", false)]);
    }

    #[test]
    fn a_require_of_ones_own_need_not_resolve() {
        let optional = |src: &str| -> Vec<bool> {
            scan(src, Path::new("a.js"), ModuleKind::JavaScript)
                .unwrap()
                .iter()
                .map(|i| i.optional)
                .collect()
        };
        assert_eq!(
            optional("function g(require) { return require('x') } require('y')"),
            [true, false]
        );
        assert_eq!(optional("((a, require) => () => require('x'))()"), [true]);
        assert_eq!(
            optional("(function (r) { require('x') })(require)"),
            [false]
        );
    }

    #[test]
    fn computed_specifiers_name_nothing() {
        assert!(
            specs(
                "import('./p/' + x + '.ts'); import(`./${x}.ts`); require(y);",
                "a.ts"
            )
            .is_empty()
        );
    }

    #[test]
    fn a_file_that_does_not_parse_is_none() {
        assert!(
            scan(
                "import { from 'x",
                Path::new("a.ts"),
                ModuleKind::TypeScript
            )
            .is_none()
        );
    }

    #[test]
    fn rewriting_touches_only_real_specifiers() {
        let src = "const s = 'from \"./a\"'; import a from './a'; import(\"./é\");";
        let out = rewrite(src, Path::new("a.js"), ModuleKind::JavaScript, |i| {
            Some(format!("{}.js", i.specifier))
        })
        .unwrap();
        assert_eq!(
            out,
            "const s = 'from \"./a\"'; import a from './a.js'; import(\"./é.js\");"
        );
    }

    #[test]
    fn a_missing_import_says_what_to_do() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let w = |rel: &str, body: &str| {
            let p = root.join(rel);
            std::fs::create_dir_all(p.parent().unwrap()).unwrap();
            std::fs::write(p, body).unwrap();
        };
        w("package.json", r#"{"dependencies":{"listed":"1"}}"#);
        w("pnpm-lock.yaml", "");
        w("src/Button.tsx", "");
        w("src/empty/readme.md", "");
        w("node_modules/there/package.json", "{}");
        let help = |s: &str| missing_help(s, &root.join("src/a.ts"), root).unwrap_or_default();
        assert_eq!(help("./Buton"), "did you mean \"./Button\"?");
        assert_eq!(help("./button"), "did you mean \"./Button\"?");
        assert_eq!(help("./nothing-like-it"), "");
        assert!(help("./empty").contains("without an index file"));
        assert!(help("listed/sub").contains("run `pnpm install`"));
        assert!(help("@org/new/x").contains("run `pnpm add @org/new`"));
        assert!(help("there/sub/x").contains("has no \"sub/x\""));
        assert!(help("@/x").contains("resolveAlias"));
    }

    #[test]
    fn bare_specifiers() {
        for yes in [
            "react",
            "@scope/pkg/sub",
            "@/components/x",
            "httpie",
            "#dep",
        ] {
            assert!(is_bare(yes), "{yes}");
        }
        for no in [
            "./a",
            "../a",
            "/a",
            "https://x.y/z.js",
            "data:text/js,1",
            "node:fs",
            "",
        ] {
            assert!(!is_bare(no), "{no}");
        }
    }
}
