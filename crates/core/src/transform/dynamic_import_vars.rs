//! Dynamic `import()` with a template string (ROADMAP-2 goal 161):
//! ``import(`./locales/${lang}.json`)``.
//!
//! The template is turned into a glob (each `${…}` becomes `*`, which
//! matches inside one path segment). The glob must be declared in
//! `build.dynamicImportGlobs` (project-relative); then the call is replaced
//! by a lookup in a map of the matching files, each loaded with a static
//! `import()` so it is bundled and chunked like any other dynamic import.
//! A value that names no matched file rejects at runtime; nothing outside
//! the map can be loaded.
//!
//! Refused at build time: an undeclared glob, a template that does not
//! start with `./` or `../`, one without a file extension after the last
//! `/`, two adjacent `${…}`, and a glob that leaves the project.

use anyhow::Result;
use oxc::ast::ast::{Expression, ImportExpression, Program};
use oxc::ast_visit::{Visit, walk};
use std::path::{Component, Path, PathBuf};

/// Files one template import may expand to.
const MAX_MATCHES: usize = 1000;

/// An `import()` whose specifier is put together at run time.
struct Found {
    start: u32,
    end: u32,
    /// The parts between the `${…}`s.
    quasis: Vec<String>,
    /// The specifier expression.
    specifier: oxc::span::Span,
}

struct Finder {
    /// Also look at `'./x/' + name + '.js'`.
    concatenated: bool,
    found: Vec<Found>,
}

/// `'./x/' + name + '.js'` as template parts; `None` when it does not start
/// with a relative path.
fn concat_parts(e: &Expression) -> Option<Vec<String>> {
    fn collect(e: &Expression, out: &mut Vec<Option<String>>) {
        match e.without_parentheses() {
            Expression::BinaryExpression(b) if b.operator.as_str() == "+" => {
                collect(&b.left, out);
                collect(&b.right, out);
            }
            Expression::StringLiteral(s) => out.push(Some(s.value.to_string())),
            _ => out.push(None),
        }
    }
    if !matches!(e.without_parentheses(), Expression::BinaryExpression(_)) {
        return None;
    }
    let mut parts = Vec::new();
    collect(e, &mut parts);
    let relative = |s: &str| s.starts_with("./") || s.starts_with("../");
    if !matches!(parts.first(), Some(Some(s)) if relative(s)) || parts.iter().all(Option::is_some) {
        return None;
    }
    let mut quasis = vec![String::new()];
    for part in parts {
        match part {
            Some(s) => quasis.last_mut()?.push_str(&s),
            None => quasis.push(String::new()),
        }
    }
    Some(quasis)
}

impl<'a> Visit<'a> for Finder {
    fn visit_import_expression(&mut self, it: &ImportExpression<'a>) {
        if let Expression::TemplateLiteral(t) = &it.source
            && !t.expressions.is_empty()
        {
            let quasis = t
                .quasis
                .iter()
                .map(|q| {
                    q.value
                        .cooked
                        .as_ref()
                        .map(|c| c.to_string())
                        .unwrap_or_default()
                })
                .collect();
            self.found.push(Found {
                start: it.span.start,
                end: it.span.end,
                quasis,
                specifier: oxc::span::GetSpan::span(&it.source),
            });
        } else if self.concatenated
            && let Some(quasis) = concat_parts(&it.source)
        {
            self.found.push(Found {
                start: it.span.start,
                end: it.span.end,
                quasis,
                specifier: oxc::span::GetSpan::span(&it.source),
            });
        }
        walk::walk_import_expression(self, it);
    }
}

/// Lexically normalize `a/./b/../c` (no filesystem access).
fn normalize(p: &Path) -> PathBuf {
    let mut out = PathBuf::new();
    for c in p.components() {
        match c {
            Component::ParentDir => {
                out.pop();
            }
            Component::CurDir => {}
            other => out.push(other),
        }
    }
    out
}

fn glob_regex(glob: &str) -> regex::Regex {
    let mut re = String::from("^");
    for part in glob.split('*') {
        if re.len() > 1 {
            re.push_str("[^/]*");
        }
        re.push_str(&regex::escape(part));
    }
    re.push('$');
    regex::Regex::new(&re).expect("escaped glob is a valid regex")
}

fn walk_files(dir: &Path, out: &mut Vec<PathBuf>) {
    let Ok(rd) = std::fs::read_dir(dir) else {
        return;
    };
    for e in rd.flatten() {
        let Ok(ft) = e.file_type() else { continue };
        if ft.is_symlink() {
            continue;
        }
        let p = e.path();
        let name = e.file_name();
        let name = name.to_string_lossy();
        if ft.is_dir() {
            if name != "node_modules" && !name.starts_with('.') {
                walk_files(&p, out);
            }
        } else if ft.is_file() {
            out.push(p);
        }
    }
}

/// Rewrite every template-string `import()` in `program`. Returns the new
/// source when anything was rewritten.
pub(super) fn apply(
    program: &Program,
    source: &str,
    file_path: &str,
    root: &Path,
    declared: &[String],
) -> Result<Option<String>> {
    let mut finder = Finder {
        // A package that does this handles the failure itself, as it had to.
        concatenated: !file_path.contains("node_modules"),
        found: Vec::new(),
    };
    finder.visit_program(program);
    if finder.found.is_empty() {
        return Ok(None);
    }
    let display = crate::diagnostics::display_file(file_path, root);
    let importer_dir = Path::new(file_path).parent().unwrap_or(root).to_path_buf();
    let canon_root = root.canonicalize().unwrap_or_else(|_| root.to_path_buf());
    let root_rel_dir = importer_dir
        .canonicalize()
        .unwrap_or(importer_dir.clone())
        .strip_prefix(&canon_root)
        .map(Path::to_path_buf)
        .unwrap_or_default();
    let mut edits = Vec::new();
    for Found {
        start,
        end,
        quasis,
        specifier,
    } in finder.found
    {
        let shown = format!(
            "import(`{}`)",
            quasis
                .iter()
                .enumerate()
                .map(|(i, q)| if i == 0 {
                    q.clone()
                } else {
                    format!("${{…}}{q}")
                })
                .collect::<String>()
        );
        let glob = quasis.join("*");
        anyhow::ensure!(
            glob.starts_with("./") || glob.starts_with("../"),
            "{display}: {shown} must start with ./ or ../ so it can only load project files"
        );
        let last_segment = glob.rsplit('/').next().unwrap_or("");
        anyhow::ensure!(
            last_segment.contains('.') && !last_segment.ends_with('*'),
            "{display}: {shown} must end with a file extension (for example `.json`)"
        );
        anyhow::ensure!(
            !glob.contains("**"),
            "{display}: {shown} has two adjacent ${{…}} parts; put a fixed separator between them"
        );
        let root_glob_path = normalize(&root_rel_dir.join(&glob));
        anyhow::ensure!(
            !root_glob_path.as_os_str().is_empty()
                && !root_rel_dir
                    .join(&glob)
                    .components()
                    .fold(0i32, |depth, c| {
                        match c {
                            Component::ParentDir => depth - 1,
                            Component::Normal(_) => depth + 1,
                            _ => depth,
                        }
                    })
                    < 0,
            "{display}: {shown} points outside the project"
        );
        let root_glob = crate::normalize_path(&root_glob_path);
        anyhow::ensure!(
            declared
                .iter()
                .any(|d| d.trim_start_matches("./") == root_glob),
            "{display}: {shown} loads files matching `{root_glob}`, which is not declared. \
             Add \"{root_glob}\" to build.dynamicImportGlobs to allow it."
        );
        // The directory holding the first wildcard bounds the walk.
        let static_dir = root_glob.split('*').next().unwrap_or("");
        let static_dir = &static_dir[..static_dir.rfind('/').map_or(0, |i| i + 1)];
        let mut files = Vec::new();
        walk_files(&canon_root.join(static_dir), &mut files);
        let re = glob_regex(&root_glob);
        let mut matched: Vec<String> = files
            .iter()
            .filter_map(|f| f.strip_prefix(&canon_root).ok())
            .map(crate::normalize_path)
            .filter(|rel| re.is_match(rel))
            .collect();
        matched.sort();
        anyhow::ensure!(
            matched.len() <= MAX_MATCHES,
            "{display}: {shown} matches {} files (limit {MAX_MATCHES})",
            matched.len()
        );
        // Map keys are what the template evaluates to (importer-relative).
        let prefix_up = glob.matches("../").count();
        let mut entries = Vec::new();
        for rel in &matched {
            let abs = canon_root.join(rel);
            let rel_to_importer = pathdiff(&abs, &canon_root.join(&root_rel_dir));
            let key = if prefix_up == 0 {
                format!("./{rel_to_importer}")
            } else {
                rel_to_importer
            };
            entries.push(format!(
                "{}: () => import({})",
                serde_json::to_string(&key)?,
                serde_json::to_string(&key)?
            ));
        }
        let template = &source[specifier.start as usize..specifier.end as usize];
        let original = &source[start as usize..end as usize];
        let newlines = "\n".repeat(original.matches('\n').count() - template.matches('\n').count());
        edits.push((
            start,
            end,
            format!(
                "((k, m) => Object.prototype.hasOwnProperty.call(m, k) ? m[k]() : Promise.reject(new Error(\"no module for dynamic import \" + k)))({template}, {{ {} }}){newlines}",
                entries.join(", ")
            ),
        ));
    }
    let mut out = source.to_string();
    for (start, end, text) in edits.into_iter().rev() {
        out.replace_range(start as usize..end as usize, &text);
    }
    Ok(Some(out))
}

/// `target` relative to `base`, with `/` separators (both absolute,
/// canonical, under the same root).
fn pathdiff(target: &Path, base: &Path) -> String {
    let t: Vec<_> = target.components().collect();
    let b: Vec<_> = base.components().collect();
    let common = t.iter().zip(&b).take_while(|(x, y)| x == y).count();
    let mut parts: Vec<String> = vec!["..".to_string(); b.len() - common];
    parts.extend(
        t[common..]
            .iter()
            .map(|c| c.as_os_str().to_string_lossy().to_string()),
    );
    parts.join("/")
}

#[cfg(test)]
mod tests {
    use super::*;
    use oxc::allocator::Allocator;
    use oxc::parser::Parser;
    use oxc::span::SourceType;

    fn run(src: &str, root: &Path, declared: &[&str]) -> Result<Option<String>> {
        let alloc = Allocator::default();
        let ret = Parser::new(&alloc, src, SourceType::ts()).parse();
        assert!(ret.diagnostics.is_empty(), "{:?}", ret.diagnostics);
        let importer = root.join("src/main.ts");
        let declared: Vec<String> = declared.iter().map(|s| s.to_string()).collect();
        apply(
            &ret.program,
            src,
            importer.to_str().unwrap(),
            root,
            &declared,
        )
    }

    #[test]
    fn template_imports_are_limited_to_declared_globs() {
        let t = tempfile::tempdir().unwrap();
        let root = t.path();
        for f in [
            "src/locales/en.json",
            "src/locales/fr.json",
            "src/locales/x.ts",
            "src/locales/deep/de.json",
            "shared/a.json",
        ] {
            let p = root.join(f);
            std::fs::create_dir_all(p.parent().unwrap()).unwrap();
            std::fs::write(p, "{}").unwrap();
        }
        let src = "const lang = 'en';\nexport const m = import(`./locales/${lang}.json`);\n";

        // Allowed: declared glob → map of exactly the matching files.
        let out = run(src, root, &["src/locales/*.json"]).unwrap().unwrap();
        assert!(
            out.contains(r#""./locales/en.json": () => import("./locales/en.json")"#),
            "{out}"
        );
        assert!(out.contains(r#""./locales/fr.json""#), "{out}");
        assert!(
            !out.contains("x.ts") && !out.contains("deep"),
            "one segment only: {out}"
        );
        assert!(out.contains("`./locales/${lang}.json`"), "{out}");
        assert_eq!(out.lines().count(), src.lines().count());

        // Allowed with ../ — keys stay importer-relative.
        let out = run("import(`../shared/${n}.json`);", root, &["shared/*.json"])
            .unwrap()
            .unwrap();
        assert!(
            out.contains(r#""../shared/a.json": () => import("../shared/a.json")"#),
            "{out}"
        );

        // Refused patterns.
        for (src, declared, why) in [
            ("import(`./locales/${l}.json`);", &[][..], "not declared"),
            (
                "import(`./locales/${l}.json`);",
                &["src/other/*.json"][..],
                "not declared",
            ),
            (
                "import(`${base}/x.json`);",
                &[][..],
                "must start with ./ or ../",
            ),
            (
                "import(`./locales/${l}`);",
                &["src/locales/*"][..],
                "file extension",
            ),
            (
                "import(`./locales/${a}${b}.json`);",
                &["src/locales/**.json"][..],
                "adjacent",
            ),
            (
                "import(`../../../${x}.json`);",
                &["*.json"][..],
                "outside the project",
            ),
        ] {
            let e = run(src, root, declared).unwrap_err().to_string();
            assert!(e.contains(why), "{src}: {e}");
        }

        // The same put together with `+`, whatever stands around it.
        let out = run(
            "import(/* note */ './locales/' + lang + '.json');",
            root,
            &["src/locales/*.json"],
        )
        .unwrap()
        .unwrap();
        assert!(
            out.contains("('./locales/' + lang + '.json', { \"./locales/en.json\""),
            "{out}"
        );
        let e = run("import('./locales/' + l + '.json');", root, &[]).unwrap_err();
        assert!(e.to_string().contains("not declared"), "{e}");
        assert_eq!(run("import(base + '/x.js');", root, &[]).unwrap(), None);

        // Plain dynamic imports are untouched.
        assert_eq!(
            run("import('./locales/en.json');", root, &[]).unwrap(),
            None
        );
    }
}
