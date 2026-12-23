// Environment variable replacement, define, import.meta.glob expansion

use crate::config::PledgeConfig;
use crate::env::EnvVars;
use oxc::ast::AstBuilder;
use oxc::ast::ast::{Expression, Program};
use oxc::ast_visit::VisitMut;
use oxc::ast_visit::walk_mut;
use oxc::span::SPAN;
use std::path::Path;

/// Replace every `process.env.NODE_ENV` read with a string-literal AST node
/// (`"production"` / `"development"`), in place, before minification runs.
///
/// This used to be a post-codegen text substitution followed by a hand-rolled
/// `if (LITERAL op LITERAL) { ... }` pattern matcher meant to strip the now-
/// dead branch (e.g. `if (process.env.NODE_ENV !== "production") { devOnly() }`
/// in a production build). That matcher required exact unminified spacing
/// (`"if (" `, `" === "`) — but it ran on code that had *already* been
/// minified (minification happens in the same codegen call that produces the
/// text it was matching against), so its patterns could never match a real
/// production build and the dead branch always survived intact.
///
/// Doing the substitution here instead — on the AST, before
/// `Minifier::minify` runs — means Oxc's own constant folder sees a literal
/// vs. literal comparison and its dead-code elimination removes the branch
/// as part of its normal compress pass. That's strictly more general than
/// the old matcher too: it isn't limited to `if` statements with the current
/// build's own value on one side (ternaries, `&&`/`||` short-circuits,
/// `switch` on a literal, etc. all fold the same way), and it isn't
/// sensitive to quote style or whitespace since it never touches text.
pub(super) fn inline_node_env<'a>(
    program: &mut Program<'a>,
    ast: AstBuilder<'a>,
    is_production: bool,
) {
    let literal = if is_production {
        "production"
    } else {
        "development"
    };
    let mut visitor = NodeEnvInliner { ast, literal };
    visitor.visit_program(program);
}

struct NodeEnvInliner<'a> {
    ast: AstBuilder<'a>,
    literal: &'static str,
}

impl<'a> VisitMut<'a> for NodeEnvInliner<'a> {
    fn visit_expression(&mut self, it: &mut Expression<'a>) {
        if is_process_env_node_env(it) {
            // `AstBuilder::alloc_string_literal` is deprecated in oxc 0.141
            // pending a wider AstBuilder interface migration
            // (oxc-project/oxc#23043) that has no released replacement yet —
            // and building `StringLiteral` by hand isn't an option either,
            // since the struct is `#[non_exhaustive]` outside its own crate.
            // Until oxc ships the new interface, this is the only way to
            // construct the node; suppressed narrowly rather than crate-wide.
            #[allow(deprecated)]
            let literal = self.ast.alloc_string_literal(SPAN, self.literal, None);
            *it = Expression::StringLiteral(literal);
            return;
        }
        walk_mut::walk_expression(self, it);
    }
}

/// What the names of a module stand for at build time.
pub(super) struct Constants<'c> {
    /// `define`, longest key first: `process.env.API` goes before
    /// `process.env`.
    define: Vec<(&'c str, String)>,
    env_prefix: &'c [String],
    /// The `.env` values the page may see.
    public: std::collections::HashMap<String, String>,
    dev: bool,
    mode: String,
    server: bool,
    /// Read `process.env.X` from the build's own environment.
    process_env: bool,
}

impl<'c> Constants<'c> {
    /// The constants for `source`, or `None` when it names none of them. Most
    /// files do not, and the `.env` files are looked at for every one that does.
    pub(super) fn for_source(
        source: &str,
        config: &'c PledgeConfig,
        is_production: bool,
    ) -> Option<Self> {
        let named = source.contains("process")
            || source.contains("import.meta")
            || config
                .define
                .keys()
                .any(|k| source.contains(k.rsplit(['.', ' ']).next().unwrap_or(k)));
        named.then(|| Self::new(config, is_production))
    }

    fn new(config: &'c PledgeConfig, is_production: bool) -> Self {
        let mode = if is_production {
            crate::config::BuildMode::Production
        } else {
            crate::config::BuildMode::Development
        };
        let env = EnvVars::load_shared(&config.root, mode, &config.env_prefix);
        let server = matches!(
            config.target,
            crate::config::TargetConfig::Single(crate::config::Target::Node)
        );
        Self {
            define: define_values(&config.define),
            env_prefix: &config.env_prefix,
            public: env.get_with_prefixes(&config.env_prefix),
            dev: env.get("PLEDGE_DEV").unwrap_or("false") == "true",
            mode: env.get("PLEDGE_MODE").unwrap_or("development").to_string(),
            server,
            process_env: !server || config.build.env_inline,
        }
    }
}

/// The `define` values as JavaScript expressions. A JSON value (number,
/// boolean, null, string, object, array) is one already; other text is a
/// string.
fn define_values(define: &std::collections::HashMap<String, String>) -> Vec<(&str, String)> {
    let mut entries: Vec<(&str, String)> = define
        .iter()
        .map(|(key, value)| {
            let js = if value.starts_with('\'')
                || serde_json::from_str::<serde_json::Value>(value).is_ok()
            {
                value.clone()
            } else {
                serde_json::Value::String(value.clone()).to_string()
            };
            (key.as_str(), js)
        })
        .collect();
    entries.sort_by(|(a, _), (b, _)| b.len().cmp(&a.len()).then_with(|| a.cmp(b)));
    entries
}

/// Put the values of `define`, `import.meta.env.X` and `process.env.X` into
/// the program, before the minifier runs: `if (__DEV__)` and
/// `if (import.meta.env.PLEDGE_NEW_CART === "true")` become literal
/// conditions, and a branch that cannot run goes with everything it imports
/// (ROADMAP-2 goal 130). Only expressions change: strings, object keys and
/// local variables of the same name are not what the option names.
///
/// In client builds a variable the page may not see becomes `undefined`, so
/// its *name* does not ship either (SECURITY-100 #70 / ROADMAP goal 43).
pub(super) fn inline_constants<'a>(
    program: &mut Program<'a>,
    allocator: &'a oxc::allocator::Allocator,
    scoping: &oxc::semantic::Scoping,
    constants: &Constants,
) {
    ConstantInliner {
        allocator,
        scoping,
        constants,
    }
    .visit_program(program);
}

struct ConstantInliner<'a, 'b, 'c> {
    allocator: &'a oxc::allocator::Allocator,
    scoping: &'b oxc::semantic::Scoping,
    constants: &'b Constants<'c>,
}

/// Inserted code has no place in the source.
struct NoSpans;

impl<'a> VisitMut<'a> for NoSpans {
    fn visit_span(&mut self, it: &mut oxc::span::Span) {
        *it = SPAN;
    }
}

impl<'a> ConstantInliner<'a, '_, '_> {
    fn expression(&self, js: &str) -> Option<Expression<'a>> {
        let js = self.allocator.alloc_str(js);
        let mut parsed = oxc::parser::Parser::new(self.allocator, js, oxc::span::SourceType::mjs())
            .with_options(oxc::parser::ParseOptions {
                preserve_parens: false,
                ..Default::default()
            })
            .parse_expression()
            .ok()?;
        NoSpans.visit_expression(&mut parsed);
        Some(parsed)
    }

    fn text(&self, text: &str) -> Option<Expression<'a>> {
        self.expression(&serde_json::Value::from(text).to_string())
    }

    /// `a.b.c` for a plain chain that starts at a global or at
    /// `import.meta`. A local variable is not the global it is named after.
    fn path(&self, expr: &Expression) -> Option<String> {
        match expr {
            Expression::Identifier(id) => {
                // `declare const VERSION: string` only describes the global.
                let local = id
                    .reference_id
                    .get()
                    .and_then(|r| self.scoping.get_reference(r).symbol_id())
                    .is_some_and(|s| !self.scoping.symbol_flags(s).is_ambient());
                (!local).then(|| id.name.to_string())
            }
            Expression::ImportMeta(_) => Some("import.meta".to_string()),
            Expression::StaticMemberExpression(m) if !m.optional => {
                Some(format!("{}.{}", self.path(&m.object)?, m.property.name))
            }
            // `import.meta["env"]`
            Expression::ComputedMemberExpression(m) if !m.optional => match &m.expression {
                Expression::StringLiteral(name) if !name.value.contains('.') => {
                    Some(format!("{}.{}", self.path(&m.object)?, name.value))
                }
                _ => None,
            },
            _ => None,
        }
    }

    fn value(&self, path: &str) -> Option<Expression<'a>> {
        let c = self.constants;
        if let Some((_, js)) = c.define.iter().find(|(key, _)| *key == path) {
            return self.expression(js).or_else(|| self.text(js));
        }
        // `process.env.B` with a `define` for `process.env`: that decides.
        let inside = |key: &str| path.strip_prefix(key).is_some_and(|p| p.starts_with('.'));
        if c.define.iter().any(|(key, _)| inside(key)) {
            return None;
        }
        if path == "import.meta.env" {
            // The object itself, for `const { PLEDGE_API } = import.meta.env`.
            // The built-ins are on it when the code runs.
            let public: serde_json::Map<String, serde_json::Value> = {
                let mut names: Vec<_> = c
                    .public
                    .iter()
                    .filter(|(k, _)| !matches!(k.as_str(), "PLEDGE_DEV" | "PLEDGE_PROD"))
                    .collect();
                names.sort();
                names
                    .into_iter()
                    .map(|(k, v)| (k.clone(), v.as_str().into()))
                    .collect()
            };
            if public.is_empty() {
                return None;
            }
            return self.expression(&format!(
                "Object.assign({{PLEDGE_DEV:{},PLEDGE_PROD:{}}},import.meta.env,{})",
                c.dev,
                !c.dev,
                serde_json::Value::Object(public)
            ));
        }
        if let Some(name) = path.strip_prefix("import.meta.env.") {
            if name.contains('.') {
                return None;
            }
            return match name {
                "PLEDGE_DEV" | "DEV" => self.expression(&c.dev.to_string()),
                "PLEDGE_PROD" | "PROD" => self.expression(&(!c.dev).to_string()),
                "PLEDGE_MODE" | "MODE" => self.text(&c.mode),
                "SSR" => self.expression(&c.server.to_string()),
                // The `base` option: known when the parts are put together.
                "BASE_URL" => None,
                _ => match c.public.get(name) {
                    Some(v) => self.text(v),
                    None if c.server => None,
                    None => self.expression("undefined"),
                },
            };
        }
        let name = path.strip_prefix("process.env.")?;
        if name.contains('.') || name == "NODE_ENV" {
            return None;
        }
        // Only names with a public prefix are read: an unprefixed one like
        // `AWS_SECRET_ACCESS_KEY` would bake the secret of the build machine
        // into the page. Build-only names (signing seeds, the dev token)
        // match the default prefix and are refused by name.
        let allowed = !crate::env::is_internal_env(name)
            && c.env_prefix.iter().any(|p| name.starts_with(p.as_str()));
        if !allowed {
            return if c.server {
                None
            } else {
                self.expression("undefined")
            };
        }
        if !c.process_env {
            return None;
        }
        let v = std::env::var(name).ok()?;
        // Numbers and booleans are written unquoted.
        match serde_json::from_str::<serde_json::Value>(&v) {
            Ok(serde_json::Value::Bool(_) | serde_json::Value::Number(_)) => self.expression(&v),
            _ => self.text(&v),
        }
    }
}

impl<'a> VisitMut<'a> for ConstantInliner<'a, '_, '_> {
    fn visit_expression(&mut self, it: &mut Expression<'a>) {
        let found = match &*it {
            // `typeof window` as a `define` key.
            Expression::UnaryExpression(u) if u.operator.is_typeof() => self
                .path(&u.argument)
                .map(|p| format!("typeof {p}"))
                .and_then(|p| {
                    let (_, js) = self.constants.define.iter().find(|(key, _)| *key == p)?;
                    self.expression(js)
                }),
            _ => self.path(it).and_then(|p| self.value(&p)),
        };
        match found {
            Some(value) => *it = value,
            None => walk_mut::walk_expression(self, it),
        }
    }

    fn visit_object_property(&mut self, it: &mut oxc::ast::ast::ObjectProperty<'a>) {
        walk_mut::walk_object_property(self, it);
        // `{ VERSION }` is `{ VERSION: "1.0" }` now.
        if it.shorthand && !matches!(it.value, Expression::Identifier(_)) {
            it.shorthand = false;
        }
    }
}

/// True for the AST shape of `process.env.NODE_ENV` (a plain, non-optional
/// member-access chain — `process?.env.NODE_ENV` and friends are left alone,
/// since rewriting through optional chaining would change its short-circuit
/// behavior on a missing `process` global).
fn is_process_env_node_env(expr: &Expression) -> bool {
    let Expression::StaticMemberExpression(outer) = expr else {
        return false;
    };
    if outer.optional || outer.property.name.as_str() != "NODE_ENV" {
        return false;
    }
    let Expression::StaticMemberExpression(inner) = &outer.object else {
        return false;
    };
    if inner.optional || inner.property.name.as_str() != "env" {
        return false;
    }
    matches!(&inner.object, Expression::Identifier(id) if id.name.as_str() == "process")
}

/// [`super::glob::apply`] for a piece of code.
#[cfg(test)]
fn expand_import_meta_glob(code: &str, file_path: &str, config: &PledgeConfig) -> String {
    let alloc = oxc::allocator::Allocator::default();
    let ret = oxc::parser::Parser::new(&alloc, code, oxc::span::SourceType::tsx()).parse();
    super::glob::apply(&ret.program, code, file_path, config)
        .unwrap()
        .unwrap_or_else(|| code.to_string())
}

/// One `import.meta.glob` match: `(map key, import specifier, absolute path)`.
pub(super) type GlobMatch = (String, String, std::path::PathBuf);

/// Lexically resolve `.` / `..` components without touching the filesystem.
/// Keeps the root / Windows drive prefix (BUGS-2026-12-17 pledgepack #22:
/// rebuilding the base from non-empty string parts dropped it).
pub(crate) fn lexical_normalize(p: &Path) -> std::path::PathBuf {
    use std::path::Component;
    let mut out = std::path::PathBuf::new();
    for comp in p.components() {
        match comp {
            Component::CurDir => {}
            Component::ParentDir => {
                if !out.pop() {
                    out.push("..");
                }
            }
            other => out.push(other.as_os_str()),
        }
    }
    out
}

/// Relative module specifier from `from_dir` to `to` (`./x` or `../x`).
fn relative_specifier(from_dir: &Path, to: &Path) -> String {
    let from: Vec<_> = from_dir.components().collect();
    let to_c: Vec<_> = to.components().collect();
    let common = from.iter().zip(&to_c).take_while(|(a, b)| a == b).count();
    let mut parts: Vec<String> = vec!["..".to_string(); from.len() - common];
    parts.extend(
        to_c[common..]
            .iter()
            .map(|c| c.as_os_str().to_string_lossy().into_owned()),
    );
    let joined = parts.join("/");
    if joined.starts_with("../") {
        joined
    } else {
        format!("./{joined}")
    }
}

/// Expand an `import.meta.glob` pattern. Relative patterns resolve against
/// the importer's directory, `/`-patterns against the project root. The glob
/// is matched against the path relative to its literal base directory with
/// `*` not crossing `/` (only `**` recurses), like Vite. Keys and specifiers
/// are relative to the importer (`./pages/x.tsx`); `/`-patterns keep
/// root-relative keys (`/src/x.tsx`). Matches outside `root` are dropped.
pub(super) fn glob_files(pattern: &str, importer_dir: &Path, root: &Path) -> Vec<GlobMatch> {
    let mut results = Vec::new();
    let is_root_pattern = pattern.starts_with('/');
    let importer_dir = lexical_normalize(importer_dir);
    let root = lexical_normalize(root);
    let base_root = if is_root_pattern {
        root.clone()
    } else {
        importer_dir.clone()
    };

    let parts: Vec<&str> = pattern.trim_start_matches('/').split('/').collect();
    let wildcard_start = parts
        .iter()
        .position(|p| p.contains(['*', '?', '{', '[']))
        .unwrap_or(parts.len().saturating_sub(1));
    let mut base_dir = base_root;
    for part in &parts[..wildcard_start] {
        base_dir.push(part);
    }
    let base_dir = lexical_normalize(&base_dir);
    if !base_dir.is_dir() {
        return results;
    }

    let glob_pattern = parts[wildcard_start..].join("/");
    let glob_matcher = match globset::GlobBuilder::new(&glob_pattern)
        .literal_separator(true)
        .build()
    {
        Ok(g) => g.compile_matcher(),
        Err(_) => return results,
    };

    // Without `**` a match can be at most as deep as the pattern.
    let max_depth = if glob_pattern.contains("**") {
        usize::MAX
    } else {
        parts.len() - wildcard_start
    };
    let mut files = Vec::new();
    glob_walk(&base_dir, max_depth, &mut files);
    for path in files {
        let Ok(rel_to_base) = path.strip_prefix(&base_dir) else {
            continue;
        };
        if !glob_matcher.is_match(crate::normalize_path(rel_to_base)) {
            continue;
        }
        let Ok(rel_to_root) = path.strip_prefix(&root) else {
            continue;
        };
        let specifier = relative_specifier(&importer_dir, &path);
        let key = if is_root_pattern {
            format!("/{}", crate::normalize_path(rel_to_root))
        } else {
            specifier.clone()
        };
        results.push((key, specifier, path));
    }
    results.sort_by(|a, b| a.0.cmp(&b.0));
    results
}

/// Recursively collect files under `current_dir`, at most `max_depth` levels
/// deep (skipping symlinks,
/// `node_modules`, `target` and dot-directories).
fn glob_walk(current_dir: &Path, max_depth: usize, results: &mut Vec<std::path::PathBuf>) {
    if max_depth == 0 {
        return;
    }
    if let Ok(entries) = std::fs::read_dir(current_dir) {
        for entry in entries.flatten() {
            let path = entry.path();

            // Symlinked directories escape the project root (e.g. `link ->
            // /etc`): `path.is_dir()` follows the link and `?raw` would then
            // inline arbitrary files into the bundle. Skip links entirely.
            let Ok(ft) = entry.file_type() else {
                continue;
            };
            if ft.is_symlink() {
                continue;
            }

            if ft.is_dir() {
                let name = path.file_name().and_then(|n| n.to_str()).unwrap_or("");
                if name == "node_modules" || name == "target" || name.starts_with('.') {
                    continue;
                }
                glob_walk(&path, max_depth - 1, results);
            } else if ft.is_file() {
                results.push(path);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use crate::config::PledgeConfig;

    /// `code` with the constants of `config` in place, printed on one line.
    fn inlined(code: &str, config: &PledgeConfig) -> String {
        let allocator = oxc::allocator::Allocator::default();
        let mut program = oxc::parser::Parser::new(&allocator, code, oxc::span::SourceType::mjs())
            .parse()
            .program;
        let scoping = oxc::semantic::SemanticBuilder::new()
            .build(&program)
            .semantic
            .into_scoping();
        let constants = super::Constants::new(config, true);
        super::inline_constants(&mut program, &allocator, &scoping, &constants);
        let out = oxc::codegen::Codegen::new().build(&program).code;
        out.split_whitespace().collect::<Vec<_>>().join(" ")
    }

    fn config_in(root: &std::path::Path, define: &[(&str, &str)]) -> PledgeConfig {
        PledgeConfig {
            root: root.to_path_buf(),
            define: define
                .iter()
                .map(|(k, v)| (k.to_string(), v.to_string()))
                .collect(),
            ..Default::default()
        }
    }

    /// Looking up the constants checks files on disk: only for the modules
    /// that name one.
    #[test]
    fn constants_are_looked_up_for_the_files_that_name_them() {
        let dir = tempfile::tempdir().unwrap();
        let c = config_in(dir.path(), &[("app.VERSION", "1")]);
        let used = |s: &str| super::Constants::for_source(s, &c, true).is_some();
        assert!(!used("import { h } from './h'; export const a = h(1);"));
        for s in ["process.env.A", "import.meta.env.DEV", "app.VERSION"] {
            assert!(used(s), "{s}");
        }
    }

    /// BUGS-2026-12-17 pledgepack #30: `define` leaves property names alone
    /// and keeps JSON values as written.
    #[test]
    fn define_skips_member_access_and_keeps_json() {
        let dir = tempfile::tempdir().unwrap();
        let define = [
            ("VERSION", "\"1.0\""),
            ("CFG", r#"{"a":[1,null]}"#),
            ("FLAG", "null"),
        ];
        let out = inlined(
            "a(VERSION, pkg.VERSION, o?.VERSION, [...VERSION], CFG.a, FLAG);",
            &config_in(dir.path(), &define),
        );
        assert_eq!(
            out,
            r#"a("1.0", pkg.VERSION, o?.VERSION, [..."1.0"], { "a": [1, null] }.a, null);"#
        );
        // Non-JSON text is still a string literal.
        let c = config_in(dir.path(), &[("MODE", "staging")]);
        assert_eq!(inlined("x=MODE", &c), r#"x = "staging";"#);
    }

    #[test]
    fn define_changes_expressions_and_nothing_else() {
        let dir = tempfile::tempdir().unwrap();
        let c = config_in(
            dir.path(),
            &[
                ("V", "2"),
                ("process.env", "{}"),
                ("process.env.API", "\"/api\""),
                ("process.env.NODE_ENV", "\"test\""),
                ("typeof window", "\"undefined\""),
            ],
        );
        for (code, want) in [
            (
                "f('V and process.env.API');",
                "f(\"V and process.env.API\");",
            ),
            ("f({ V: 1 }, { V });", "f({ V: 1 }, { V: 2 });"),
            ("((V) => V)(V);", "((V) => V)(2);"),
            (
                "import { V } from 'x'; f(V);",
                "import { V } from \"x\"; f(V);",
            ),
            (
                "f(process.env.API, process.env.B, process.env.NODE_ENV);",
                "f(\"/api\", {}.B, \"test\");",
            ),
            ("f(typeof window, typeof V);", "f(\"undefined\", typeof 2);"),
        ] {
            assert_eq!(inlined(code, &c), want, "{code}");
        }
    }

    #[test]
    fn import_meta_env_has_the_public_values() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(
            dir.path().join(".env"),
            "PLEDGE_N=3000\nPLEDGE_Q=a\"b\nDB_PASSWORD=hunter2\n",
        )
        .unwrap();
        let c = config_in(dir.path(), &[]);
        let env = "import.meta.env";
        assert_eq!(
            inlined(
                &format!(
                    "f({env}.PLEDGE_N, {env}.PLEDGE_Q, {env}.PLEDGE_DEV, {env}.PROD, {env}.DEVICE, {env}.PLEDGE_N.length);"
                ),
                &c
            ),
            "f(\"3000\", \"a\\\"b\", false, true, undefined, \"3000\".length);"
        );
        // In brackets it is the same variable.
        assert_eq!(
            inlined("f(import.meta[\"env\"].DB_PASSWORD);", &c),
            inlined("f(import.meta.env.DB_PASSWORD);", &c)
        );
        let whole = inlined("const { PLEDGE_N } = import.meta.env;", &c);
        assert!(
            whole.contains(r#""PLEDGE_N": "3000""#) && whole.contains(env),
            "{whole}"
        );
        assert!(!whole.contains("DB_PASSWORD") && !whole.contains("hunter2"));
        let private = inlined(
            "f(import.meta.env.DB_PASSWORD, process.env.DB_PASSWORD);",
            &c,
        );
        assert_eq!(private, "f(undefined, undefined);");
    }

    /// PJ-74 contract: process.env.* inlining honors the internal denylist —
    /// `process.env.PLEDGE_DIST_SIGN_KEY` must stay a runtime-undefined read,
    /// never a baked-in seed. The OS env is read directly, so the var is set
    /// here to prove the deny isn't just var-absence.
    #[test]
    fn process_env_inline_respects_internal_denylist() {
        const KEY: &str = "PLEDGE_DIST_SIGN_KEY";
        let dir = tempfile::tempdir().unwrap();
        let code = format!("const k = process.env.{KEY};");
        let page = config_in(dir.path(), &[]);
        let server = PledgeConfig {
            target: crate::config::TargetConfig::Single(crate::config::Target::Node),
            ..config_in(dir.path(), &[])
        };
        // SAFETY: this is the only test in the crate touching this var.
        unsafe { std::env::set_var(KEY, "denylist-test-seed") };
        let (page, server) = (inlined(&code, &page), inlined(&code, &server));
        unsafe { std::env::remove_var(KEY) };
        assert_eq!(server, code, "internal seed must not be inlined");
        assert_eq!(page, "const k = undefined;");
    }

    /// Sanity check the deny isn't a blanket: a normal prefixed var still
    /// inlines when present in the OS env.
    #[test]
    fn process_env_inline_still_inlines_public_vars() {
        const KEY: &str = "PLEDGE_TEST_PUBLIC_INLINE";
        let dir = tempfile::tempdir().unwrap();
        let code = format!("const u = process.env.{KEY};");
        unsafe { std::env::set_var(KEY, "https://api.example") };
        let out = inlined(&code, &config_in(dir.path(), &[]));
        unsafe { std::env::remove_var(KEY) };
        assert!(out.contains("https://api.example"), "got: {out}");
    }

    /// BUGS-2026-12-17 pledgepack #22: absolute importer paths expanded to
    /// `{}`; `*` must not cross `/`; keys are importer-relative like Vite.
    #[test]
    fn import_meta_glob_absolute_importer() {
        let tmp = tempfile::tempdir().unwrap();
        std::fs::write(tmp.path().join("secret.txt"), "").unwrap();
        let root = tmp.path().join("proj");
        let pages = root.join("src/pages");
        std::fs::create_dir_all(pages.join("blog")).unwrap();
        std::fs::write(pages.join("a.tsx"), "").unwrap();
        std::fs::write(pages.join("blog/page.tsx"), "").unwrap();
        std::fs::write(pages.join("blog/other.tsx"), "").unwrap();
        let importer = root.join("src/main.tsx");
        let importer = importer.to_str().unwrap();
        let config = crate::config::PledgeConfig {
            root: root.clone(),
            ..Default::default()
        };
        let run = |pat: &str| {
            super::expand_import_meta_glob(
                &format!("const m = import.meta.glob('{pat}');"),
                importer,
                &config,
            )
        };

        let flat = run("./pages/*.tsx");
        assert!(
            flat.contains(r#""./pages/a.tsx": () => import("./pages/a.tsx")"#),
            "{flat}"
        );
        assert!(!flat.contains("blog"), "{flat}");

        let nested = run("./pages/*/page.tsx");
        assert!(nested.contains(r#""./pages/blog/page.tsx""#), "{nested}");
        assert!(
            !nested.contains("other") && !nested.contains("a.tsx"),
            "{nested}"
        );

        let deep = run("./pages/**/*.tsx");
        for f in ["a.tsx", "blog/page.tsx", "blog/other.tsx"] {
            assert!(deep.contains(&format!("\"./pages/{f}\"")), "{deep}");
        }

        let rooted = run("/src/pages/*.tsx");
        assert!(
            rooted.contains(r#""/src/pages/a.tsx": () => import("./pages/a.tsx")"#),
            "{rooted}"
        );

        let up = super::expand_import_meta_glob(
            "const m = import.meta.glob('../src/pages/*.tsx');",
            root.join("lib/x.ts").to_str().unwrap(),
            &config,
        );
        assert!(up.contains(r#""../src/pages/a.tsx""#), "{up}");

        // Outside the project root: dropped.
        let escape = super::expand_import_meta_glob(
            "const m = import.meta.glob('../../*');",
            importer,
            &config,
        );
        assert!(escape.contains("const m = ({})"), "{escape}");
        assert!(!escape.contains("secret"), "{escape}");
    }

    #[cfg(windows)]
    #[test]
    fn import_meta_glob_windows_paths_keep_drive() {
        use std::path::Path;
        let base = super::lexical_normalize(Path::new(r"C:\proj\src\..\src\pages"));
        assert_eq!(base, Path::new(r"C:\proj\src\pages"));
        assert_eq!(
            super::relative_specifier(
                Path::new(r"C:\proj\src"),
                Path::new(r"C:\proj\src\pages\a.tsx")
            ),
            "./pages/a.tsx"
        );
    }
}
