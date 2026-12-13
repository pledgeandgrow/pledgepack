//! Import attributes (ROADMAP-2 goal 160): `import x from './a.json' with
//! { type: 'json' }` and `with { type: 'css' }`.
//!
//! - `type: 'json'` is allowed only on a `.json` module; the import itself
//!   is unchanged (JSON modules already build as a default export).
//! - `type: 'css'` follows the CSS module script semantics: the default
//!   export is a constructed `CSSStyleSheet` holding the file's CSS, and
//!   the CSS is *not* added to the page's stylesheet. The import is
//!   replaced by the sheet construction, so the file must be a relative or
//!   root-relative path inside the project, imported with a default
//!   binding only.
//! - Any other `type`, or any attribute key other than `type`, is refused:
//!   hosts must reject attributes they do not understand rather than
//!   ignore them.

use anyhow::Result;
use oxc::ast::ast::{ImportDeclarationSpecifier, Program, Statement, WithClause};
use std::path::Path;

/// Check every static import/export attribute in `program`. Returns the
/// rewritten source when a `type: 'css'` import was replaced.
pub(super) fn apply(
    program: &Program,
    source: &str,
    file_path: &str,
    root: &Path,
) -> Result<Option<String>> {
    let display = crate::diagnostics::display_file(file_path, root);
    let mut edits: Vec<(u32, u32, String)> = Vec::new();
    for stmt in &program.body {
        let (with, spec, span) = match stmt {
            Statement::ImportDeclaration(d) => {
                (d.with_clause.as_deref(), d.source.value.as_str(), d.span)
            }
            Statement::ExportNamedDeclaration(d) => match &d.source {
                Some(s) => (d.with_clause.as_deref(), s.value.as_str(), d.span),
                None => continue,
            },
            Statement::ExportAllDeclaration(d) => {
                (d.with_clause.as_deref(), d.source.value.as_str(), d.span)
            }
            _ => continue,
        };
        let Some(kind) = attribute_type(with, spec, &display)? else {
            continue;
        };
        let path_part = spec.split(['?', '#']).next().unwrap_or(spec);
        match kind.as_str() {
            "json" => {
                anyhow::ensure!(
                    path_part.ends_with(".json"),
                    "{display}: `{spec}` is imported with {{ type: 'json' }} but is not a .json module"
                );
            }
            "css" => {
                let Statement::ImportDeclaration(d) = stmt else {
                    anyhow::bail!(
                        "{display}: re-exporting `{spec}` with {{ type: 'css' }} is not supported; \
                         import it with a default binding and export that"
                    );
                };
                let local = match d.specifiers.as_ref().map(|v| v.as_slice()) {
                    Some([ImportDeclarationSpecifier::ImportDefaultSpecifier(s)]) => {
                        s.local.name.as_str()
                    }
                    _ => anyhow::bail!(
                        "{display}: `{spec}` with {{ type: 'css' }} must be imported as \
                         `import sheet from '{spec}' with {{ type: 'css' }}` (a CSS module script \
                         only has a default export)"
                    ),
                };
                let css = read_css(spec, file_path, root, &display)?;
                let original = &source[span.start as usize..span.end as usize];
                // Keep the line count so later lines and their source map
                // positions do not move.
                let newlines = "\n".repeat(original.matches('\n').count());
                let replacement = format!(
                    "const {local} = /*#__PURE__*/ (() => {{ const s = new CSSStyleSheet(); s.replaceSync({}); return s; }})();{newlines}",
                    serde_json::to_string(&css)?
                );
                edits.push((span.start, span.end, replacement));
            }
            other => anyhow::bail!(
                "{display}: unsupported import attribute type '{other}' on `{spec}` \
                 (supported: 'json', 'css')"
            ),
        }
    }
    if edits.is_empty() {
        return Ok(None);
    }
    let mut out = source.to_string();
    for (start, end, text) in edits.into_iter().rev() {
        out.replace_range(start as usize..end as usize, &text);
    }
    Ok(Some(out))
}

/// The `type` attribute's value, or `None` without attributes. Any other
/// key is an error.
fn attribute_type(with: Option<&WithClause>, spec: &str, display: &str) -> Result<Option<String>> {
    let Some(with) = with else {
        return Ok(None);
    };
    let mut kind = None;
    for attr in &with.with_entries {
        let key = attr.key.as_arena_str();
        anyhow::ensure!(
            key.as_str() == "type",
            "{display}: unsupported import attribute `{}` on `{spec}` (only `type` is supported)",
            key.as_str()
        );
        kind = Some(attr.value.value.to_string());
    }
    Ok(kind)
}

/// Read a CSS file imported with `type: 'css'`, refusing anything outside
/// the project.
fn read_css(spec: &str, importer: &str, root: &Path, display: &str) -> Result<String> {
    let path_part = spec.split(['?', '#']).next().unwrap_or(spec);
    let base = if let Some(rest) = path_part.strip_prefix('/') {
        root.join(rest)
    } else if path_part.starts_with("./") || path_part.starts_with("../") {
        Path::new(importer).parent().unwrap_or(root).join(path_part)
    } else {
        anyhow::bail!(
            "{display}: `{spec}` with {{ type: 'css' }} must be a relative or root-relative path"
        );
    };
    let canon = base
        .canonicalize()
        .map_err(|e| anyhow::anyhow!("{display}: cannot read `{spec}`: {e}"))?;
    let canon_root = root.canonicalize().unwrap_or_else(|_| root.to_path_buf());
    anyhow::ensure!(
        canon.starts_with(&canon_root),
        "{display}: `{spec}` is outside the project"
    );
    anyhow::ensure!(
        canon.extension().is_some_and(|e| e == "css"),
        "{display}: `{spec}` is imported with {{ type: 'css' }} but is not a .css file"
    );
    Ok(std::fs::read_to_string(&canon)?)
}

#[cfg(test)]
mod tests {
    use super::*;
    use oxc::allocator::Allocator;
    use oxc::parser::Parser;
    use oxc::span::SourceType;

    fn run(src: &str, root: &Path) -> Result<Option<String>> {
        let alloc = Allocator::default();
        let importer = root.join("src/main.ts");
        let ret = Parser::new(&alloc, src, SourceType::ts()).parse();
        assert!(ret.diagnostics.is_empty(), "{:?}", ret.diagnostics);
        apply(&ret.program, src, importer.to_str().unwrap(), root)
    }

    #[test]
    fn import_attributes_json_css_and_unknown_types() {
        let t = tempfile::tempdir().unwrap();
        let root = t.path();
        std::fs::create_dir_all(root.join("src")).unwrap();
        std::fs::write(root.join("src/a.css"), ".x{color:red}").unwrap();

        // JSON: allowed on .json, refused elsewhere.
        assert_eq!(
            run("import d from './d.json' with { type: 'json' };", root).unwrap(),
            None
        );
        let e = run("import d from './d.ts' with { type: 'json' };", root).unwrap_err();
        assert!(e.to_string().contains("not a .json module"), "{e}");

        // CSS: replaced by a constructed sheet, line count kept.
        let out = run(
            "import sheet from './a.css' with { type: 'css' };\nexport default sheet;",
            root,
        )
        .unwrap()
        .unwrap();
        assert!(out.contains("new CSSStyleSheet()"), "{out}");
        assert!(out.contains(r#"s.replaceSync(".x{color:red}")"#), "{out}");
        assert!(!out.contains("import "), "{out}");
        assert_eq!(out.lines().count(), 2);
        for (src, why) in [
            (
                "import { x } from './a.css' with { type: 'css' };",
                "default export",
            ),
            (
                "import s from 'pkg/a.css' with { type: 'css' };",
                "relative",
            ),
            (
                "import s from '../../etc/a.css' with { type: 'css' };",
                "cannot read",
            ),
            (
                "export { default } from './a.css' with { type: 'css' };",
                "re-exporting",
            ),
        ] {
            let e = run(src, root).unwrap_err().to_string();
            assert!(e.contains(why), "{src}: {e}");
        }

        // Unknown types and keys are refused.
        let e = run(
            "import w from './a.wasm' with { type: 'webassembly' };",
            root,
        )
        .unwrap_err();
        assert!(
            e.to_string()
                .contains("unsupported import attribute type 'webassembly'"),
            "{e}"
        );
        let e = run(
            "export * from './d.json' with { type: 'json', integrity: 'x' };",
            root,
        )
        .unwrap_err();
        assert!(
            e.to_string()
                .contains("unsupported import attribute `integrity`"),
            "{e}"
        );
        assert_eq!(run("import d from './d.json';", root).unwrap(), None);
    }
}
