//! `new URL('./photo.png', import.meta.url)`: the address of a file next to
//! the module. The file has to be in the output, so it is imported like
//! `./photo.png?url`. Scripts are left to the worker handling.

use oxc::ast::ast::{Argument, Expression, NewExpression, Program};
use oxc::ast_visit::{Visit, walk};
use std::path::Path;

pub(super) fn is_used(source: &str) -> bool {
    source.contains("import.meta.url") && source.contains("new URL")
}

struct Finder {
    /// `(start, end, target)` of the first argument.
    found: Vec<(usize, usize, String)>,
}

impl<'a> Visit<'a> for Finder {
    fn visit_new_expression(&mut self, it: &NewExpression<'a>) {
        if let Expression::Identifier(name) = &it.callee
            && name.name == "URL"
            && let [target, base] = it.arguments.as_slice()
            && let (Some(target), Some(base)) = (target.as_expression(), base.as_expression())
            && is_module_url(base)
        {
            let (span, text) = match target {
                Expression::StringLiteral(s) => (s.span, s.value.to_string()),
                Expression::TemplateLiteral(t) if t.expressions.is_empty() => {
                    match t.quasis.first().and_then(|q| q.value.cooked.as_ref()) {
                        Some(text) => (t.span, text.to_string()),
                        None => return,
                    }
                }
                _ => return walk::walk_new_expression(self, it),
            };
            self.found
                .push((span.start as usize, span.end as usize, text));
            return;
        }
        // `new Worker(new URL(…))` belongs to the worker pass.
        if let Expression::Identifier(name) = &it.callee
            && matches!(name.name.as_str(), "Worker" | "SharedWorker")
        {
            for argument in it
                .arguments
                .iter()
                .skip(1)
                .filter_map(Argument::as_expression)
            {
                self.visit_expression(argument);
            }
            return;
        }
        walk::walk_new_expression(self, it);
    }
}

fn is_module_url(e: &Expression) -> bool {
    matches!(e, Expression::StaticMemberExpression(m)
        if m.property.name == "url" && matches!(&m.object, Expression::ImportMeta(_)))
}

/// `None` when nothing changes.
pub(super) fn apply(program: &Program, source: &str, file_path: &str) -> Option<String> {
    let mut finder = Finder { found: Vec::new() };
    finder.visit_program(program);
    let dir = Path::new(file_path).parent()?;
    let mut out = source.to_string();
    let mut imports = String::new();
    for (n, (start, end, target)) in finder.found.iter().enumerate().rev() {
        let (file, suffix) = crate::css_urls::split_suffix(target);
        let kind = crate::module::ModuleKind::from_path(Path::new(file));
        if !crate::css_urls::is_relative(target)
            || file.ends_with(".html")
            || matches!(
                kind,
                crate::module::ModuleKind::JavaScript | crate::module::ModuleKind::TypeScript
            )
            || !dir.join(file).is_file()
        {
            continue;
        }
        let spec = if file.starts_with('.') {
            format!("{file}?url")
        } else {
            format!("./{file}?url")
        };
        let name = format!("__pledge_file_{n}");
        imports.push_str(&format!(
            "import {name} from {};",
            crate::bundle::js_str_pub(&spec)
        ));
        let value = if suffix.is_empty() {
            name
        } else {
            format!("{name} + {}", crate::bundle::js_str_pub(suffix))
        };
        out.replace_range(*start..*end, &value);
    }
    if imports.is_empty() {
        return None;
    }
    // Imports run first wherever they are written; at the end every line
    // keeps its number.
    out.push('\n');
    out.push_str(&imports);
    out.push('\n');
    Some(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_files_next_to_the_module_are_imported() {
        let t = tempfile::tempdir().unwrap();
        for f in ["a.png", "b_bg.wasm", "w.js"] {
            std::fs::write(t.path().join(f), "x").unwrap();
        }
        let file = t.path().join("m.js");
        let run = |code: &str| {
            let alloc = oxc::allocator::Allocator::default();
            let ret = oxc::parser::Parser::new(&alloc, code, oxc::span::SourceType::mjs()).parse();
            apply(&ret.program, code, file.to_str().unwrap())
        };
        let out = run("f(new URL('./a.png?v=1', import.meta.url));\ng(new URL(`b_bg.wasm`, import.meta.url));").unwrap();
        assert!(out.starts_with("f(new URL(__pledge_file_0 + \"?v=1\", import.meta.url));\ng(new URL(__pledge_file_1, import.meta.url));\n"), "{out}");
        assert!(
            out.contains("import __pledge_file_0 from \"./a.png?url\";"),
            "{out}"
        );
        assert!(
            out.contains("import __pledge_file_1 from \"./b_bg.wasm?url\";"),
            "{out}"
        );
        for same in [
            "new URL('./nope.png', import.meta.url)",
            "new URL('./w.js', import.meta.url)",
            "new URL('/a.png', import.meta.url)",
            "new URL('./a.png', location.href)",
            "new Worker(new URL('./a.png', import.meta.url))",
            "'new URL(\"./a.png\", import.meta.url)'",
        ] {
            assert_eq!(run(same), None, "{same}");
        }
    }
}
