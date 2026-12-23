//! `import.meta.glob(…)`: a map of the files that match, each loaded with an
//! `import()` (or a static import with `eager: true`), so they are bundled
//! like any other import.
//!
//! The options are Vite's: a pattern or a list of patterns (`!` excludes),
//! `eager`, `import` (one export instead of the module) and `query`. They
//! have to be written out: the files are looked up while building.

use crate::config::PledgeConfig;
use anyhow::Result;
use oxc::ast::ast::{
    Argument, ArrowFunctionExpression, CallExpression, Expression, ExpressionStatement,
    ObjectPropertyKind, Program, PropertyKey,
};
use oxc::ast_visit::{Visit, walk};
use oxc::span::GetSpan;
use std::path::{Path, PathBuf};

pub(super) fn is_used(source: &str) -> bool {
    source.contains("import.meta.glob")
}

#[derive(Default)]
struct Call {
    start: usize,
    end: usize,
    patterns: Vec<String>,
    eager: bool,
    import: Option<String>,
    query: String,
}

#[derive(Default)]
struct Finder {
    /// Where expression statements start.
    statements: Vec<usize>,
    /// A call, or what is wrong with it and where.
    found: Vec<Result<Call, (usize, String)>>,
}

impl<'a> Visit<'a> for Finder {
    fn visit_expression_statement(&mut self, it: &ExpressionStatement<'a>) {
        self.statements.push(it.span.start as usize);
        walk::walk_expression_statement(self, it);
    }

    fn visit_arrow_function_expression(&mut self, it: &ArrowFunctionExpression<'a>) {
        walk::walk_arrow_function_expression(self, it);
        // What `=>` returns is stored as a statement but is none.
        if it.expression
            && let Some(body) = it.body.statements.first()
        {
            let start = body.span().start as usize;
            self.statements.retain(|s| *s != start);
        }
    }

    fn visit_call_expression(&mut self, it: &CallExpression<'a>) {
        if let Expression::StaticMemberExpression(m) = &it.callee
            && m.property.name == "glob"
            && matches!(&m.object, Expression::ImportMeta(_))
        {
            self.found.push(read(it));
            return;
        }
        walk::walk_call_expression(self, it);
    }
}

fn text(e: &Expression) -> Option<String> {
    match e.without_parentheses() {
        Expression::StringLiteral(s) => Some(s.value.to_string()),
        Expression::TemplateLiteral(t) if t.expressions.is_empty() => t
            .quasis
            .first()?
            .value
            .cooked
            .as_ref()
            .map(|c| c.to_string()),
        _ => None,
    }
}

fn read(it: &CallExpression) -> Result<Call, (usize, String)> {
    let at = it.span.start as usize;
    let fail = |what: &str| Err((at, format!("import.meta.glob: {what}")));
    let mut call = Call {
        start: at,
        end: it.span.end as usize,
        ..Default::default()
    };
    match it.arguments.first().and_then(Argument::as_expression) {
        Some(Expression::ArrayExpression(list)) => {
            for item in &list.elements {
                match item.as_expression().and_then(text) {
                    Some(p) => call.patterns.push(p),
                    None => return fail("every pattern must be a plain string"),
                }
            }
        }
        Some(e) => match text(e) {
            Some(p) => call.patterns.push(p),
            None => {
                return fail(
                    "the pattern must be a plain string, because the files are looked up while building",
                );
            }
        },
        None => return fail("a pattern is missing, for example import.meta.glob('./pages/*.tsx')"),
    }
    let options = match it.arguments.get(1).and_then(Argument::as_expression) {
        None => return Ok(call),
        Some(Expression::ObjectExpression(o)) => o,
        Some(_) => return fail("the options must be written out as an object"),
    };
    for property in &options.properties {
        let ObjectPropertyKind::ObjectProperty(p) = property else {
            return fail("the options must be written out as an object");
        };
        let name = match &p.key {
            PropertyKey::StaticIdentifier(i) => i.name.to_string(),
            PropertyKey::StringLiteral(s) => s.value.to_string(),
            _ => return fail("the options must be written out as an object"),
        };
        match (name.as_str(), p.value.without_parentheses()) {
            ("eager", Expression::BooleanLiteral(b)) => call.eager = b.value,
            ("eager", _) => return fail("`eager` must be true or false"),
            ("import", value) => match text(value) {
                Some(v) if v == "*" => call.import = None,
                Some(v) => call.import = Some(v),
                None => return fail("`import` must be a plain string"),
            },
            // `as: 'raw'` is the older spelling of `query: '?raw'` with the
            // default export.
            ("as", value) => match text(value) {
                Some(v) => {
                    call.query = v;
                    call.import = Some("default".to_string());
                }
                None => return fail("`as` must be a plain string"),
            },
            ("query", value) => match text(value) {
                Some(v) => call.query = v.trim_start_matches('?').to_string(),
                None => return fail("`query` must be a plain string such as '?raw'"),
            },
            (other, _) => {
                return fail(&format!(
                    "unknown option `{other}`; it takes eager, import and query"
                ));
            }
        }
    }
    Ok(call)
}

/// Replace every call. `None` when there is none.
pub(super) fn apply(
    program: &Program,
    source: &str,
    file_path: &str,
    config: &PledgeConfig,
) -> Result<Option<String>> {
    let mut finder = Finder::default();
    finder.visit_program(program);
    if finder.found.is_empty() {
        return Ok(None);
    }
    let mut calls = Vec::new();
    for call in std::mem::take(&mut finder.found) {
        match call {
            Ok(c) => calls.push(c),
            Err((at, message)) => {
                return Err(crate::diagnostics::diagnostic_at(
                    &crate::diagnostics::display_file(file_path, &config.root),
                    source,
                    at,
                    "import.meta.glob".len(),
                    message,
                    None,
                )
                .into());
            }
        }
    }
    let mut out = source.to_string();
    let mut imports = String::new();
    for (n, call) in calls.iter().enumerate().rev() {
        let mut entries = Vec::new();
        for (i, (key, spec)) in files(call, file_path, config).into_iter().enumerate() {
            let spec = match call.query.as_str() {
                "" => spec,
                q => format!("{spec}?{q}"),
            };
            let (key, spec) = (
                crate::bundle::js_str_pub(&key),
                crate::bundle::js_str_pub(&spec),
            );
            let member = call.import.as_ref().map(|name| {
                if crate::is_valid_js_ident(name) {
                    format!(".{name}")
                } else {
                    format!("[{}]", crate::bundle::js_str_pub(name))
                }
            });
            entries.push(match (call.eager, member) {
                (true, member) => {
                    let name = format!("__pledge_glob_{n}_{i}");
                    imports.push_str(&format!("import * as {name} from {spec};"));
                    format!("{key}: {name}{}", member.unwrap_or_default())
                }
                (false, None) => format!("{key}: () => import({spec})"),
                (false, Some(m)) => format!("{key}: () => import({spec}).then((m) => m{m})"),
            });
        }
        // Lines after the call keep their numbers.
        let lines = "\n".repeat(source[call.start..call.end].matches('\n').count());
        let map = if entries.is_empty() {
            format!("{{}}{lines}")
        } else {
            format!("{{ {} }}{lines}", entries.join(", "))
        };
        // `{` after `=>` or at the start of a statement is a block, and a `(`
        // at the start of a line may call what the line before ends with.
        let map = if finder.statements.contains(&call.start) {
            format!("0, ({map})")
        } else {
            format!("({map})")
        };
        out.replace_range(call.start..call.end, &map);
    }
    // Imports run first wherever they are written, so the end of the file
    // keeps every line, and a directive on top, where it is.
    if !imports.is_empty() {
        out.push('\n');
        out.push_str(&imports);
        out.push('\n');
    }
    Ok(Some(out))
}

/// `(map key, import specifier)` of the matching files, sorted by key.
fn files(call: &Call, file_path: &str, config: &PledgeConfig) -> Vec<(String, String)> {
    let dir = Path::new(file_path).parent().unwrap_or(Path::new("."));
    let expand = |pattern: &str| -> (String, PathBuf) {
        // An alias stands for a folder of the project: keys start at `/`.
        if !pattern.starts_with(['.', '/', '*'])
            && let Some(p) = through_alias(pattern, config)
        {
            return (p, dir.to_path_buf());
        }
        (pattern.to_string(), dir.to_path_buf())
    };
    let (mut keep, mut drop) = (Vec::new(), Vec::new());
    for p in &call.patterns {
        match p.strip_prefix('!') {
            Some(p) => drop.push(expand(p)),
            None => keep.push(expand(p)),
        }
    }
    let excluded: std::collections::HashSet<PathBuf> = drop
        .iter()
        .flat_map(|(p, d)| super::env::glob_files(p, d, &config.root))
        .map(|(_, _, path)| path)
        .collect();
    let own = super::env::lexical_normalize(Path::new(file_path));
    let mut seen = std::collections::HashSet::new();
    let mut out: Vec<(String, String)> = keep
        .iter()
        .flat_map(|(p, d)| super::env::glob_files(p, d, &config.root))
        .filter(|(_, _, path)| *path != own && !excluded.contains(path))
        .filter(|(_, _, path)| seen.insert(path.clone()))
        .map(|(key, spec, _)| (key, spec))
        .collect();
    out.sort();
    // The file is read more than once in a build; say it once.
    static SAID: std::sync::Mutex<Option<std::collections::HashSet<(String, String)>>> =
        std::sync::Mutex::new(None);
    if out.is_empty()
        && SAID.lock().is_ok_and(|mut said| {
            said.get_or_insert_default()
                .insert((file_path.to_string(), call.patterns.join(", ")))
        })
    {
        tracing::warn!(
            "{}: import.meta.glob({}) matches no file",
            crate::diagnostics::display_file(file_path, &config.root),
            call.patterns.join(", ")
        );
    }
    out
}

/// `@/pages/*.tsx` → `/src/pages/*.tsx`.
fn through_alias(pattern: &str, config: &PledgeConfig) -> Option<String> {
    let root = super::env::lexical_normalize(&config.root);
    let mut aliases: Vec<_> = config.resolve_alias.iter().collect();
    aliases.sort_by_key(|a| std::cmp::Reverse(a.from.len()));
    aliases.iter().find_map(|a| {
        let from = a.from.trim_end_matches('*').trim_end_matches('/');
        let rest = pattern.strip_prefix(from)?.strip_prefix('/')?;
        let to = crate::engine::alias_target(&a.to, &root);
        let to = super::env::lexical_normalize(&to);
        let rel = crate::normalize_path(to.strip_prefix(&root).ok()?);
        Some(if rel.is_empty() {
            format!("/{rest}")
        } else {
            format!("/{rel}/{rest}")
        })
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn run(root: &Path, code: &str) -> Result<String> {
        let config = PledgeConfig {
            root: root.to_path_buf(),
            resolve_alias: vec![crate::config::PathAlias {
                from: "@".into(),
                to: "./src".into(),
            }],
            ..Default::default()
        };
        let alloc = oxc::allocator::Allocator::default();
        let ret = oxc::parser::Parser::new(&alloc, code, oxc::span::SourceType::ts()).parse();
        assert!(ret.diagnostics.is_empty(), "{:?}", ret.diagnostics);
        let file = root.join("src/main.ts");
        Ok(apply(&ret.program, code, file.to_str().unwrap(), &config)?
            .unwrap_or_else(|| code.to_string()))
    }

    #[test]
    fn options_lists_and_aliases() {
        let t = tempfile::tempdir().unwrap();
        for f in ["src/main.ts", "src/p/a.ts", "src/p/b.ts", "src/p/b.test.ts"] {
            let f = t.path().join(f);
            std::fs::create_dir_all(f.parent().unwrap()).unwrap();
            std::fs::write(f, "").unwrap();
        }
        let out = run(
            t.path(),
            "const x = import.meta.glob(['./p/*.ts', '!./p/*.test.ts'], { import: 'setup' });\nconst y = import.meta.glob('@/p/a.ts', {\n  eager: true });\nlast();",
        )
        .unwrap();
        assert!(
            out.contains(r#"const x = ({ "./p/a.ts": () => import("./p/a.ts").then((m) => m.setup), "./p/b.ts""#),
            "{out}"
        );
        assert!(!out.contains("b.test"), "{out}");
        assert!(
            out.contains(r#"const y = ({ "/src/p/a.ts": __pledge_glob_1_0 }"#),
            "{out}"
        );
        assert!(
            out.contains(r#"import * as __pledge_glob_1_0 from "./p/a.ts";"#),
            "{out}"
        );
        assert_eq!(out.lines().nth(3), Some("last();"), "{out}");
        // Not the file that asks, and nothing in strings.
        let own = run(
            t.path(),
            "f(import.meta.glob('./*.ts'), \"import.meta.glob('./p/*')\")",
        );
        assert_eq!(own.unwrap(), "f(({}), \"import.meta.glob('./p/*')\")");
        let raw = run(
            t.path(),
            "f(import.meta.glob('./p/a.ts', { query: '?raw', import: 'default' }))",
        );
        assert!(
            raw.unwrap()
                .contains(r#"import("./p/a.ts?raw").then((m) => m.default)"#)
        );
    }

    #[test]
    fn the_map_is_a_value_wherever_the_call_stands() {
        let t = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(t.path().join("src/p")).unwrap();
        std::fs::write(t.path().join("src/p/a.ts"), "").unwrap();
        let arrow = run(t.path(), "const f = () => import.meta.glob('./none/*.ts');").unwrap();
        assert_eq!(arrow, "const f = () => ({});");
        // Nothing ends the first line but the line break.
        let line = run(
            t.path(),
            "const a = b\nimport.meta.glob('./p/*.ts', { eager: true })\n",
        )
        .unwrap();
        assert!(line.starts_with("const a = b\n0, ({"), "{line}");
        let branch = run(t.path(), "if (a) import.meta.glob('./p/*.ts')\nelse b()").unwrap();
        assert!(branch.starts_with("if (a) 0, ({"), "{branch}");
    }

    #[test]
    fn what_cannot_be_looked_up_is_an_error_with_a_place() {
        let t = tempfile::tempdir().unwrap();
        for (code, want) in [
            ("a;\nimport.meta.glob(dir + '/*.ts')", "plain string"),
            ("a;\nimport.meta.glob('./*.ts', opts)", "written out"),
            ("a;\nimport.meta.glob('./*.ts', { egaer: true })", "egaer"),
            ("a;\nimport.meta.glob()", "missing"),
        ] {
            let e = run(t.path(), code).unwrap_err().to_string();
            assert!(e.contains(want) && e.contains(":2:1"), "{code}: {e}");
        }
    }
}
