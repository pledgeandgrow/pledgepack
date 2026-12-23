//! React Fast Refresh boundaries for the dev server (CONTRACT-V3 §6,
//! ROADMAP-2 goal 134).
//!
//! A module updates in place only when everything it exports is a React
//! component (a PascalCase function, class or binding). Any other export, a
//! re-export, `export *` or an anonymous default export makes the module a
//! full-reload module.

use oxc::ast::ast::{
    Declaration, ExportDefaultDeclarationKind, ModuleDeclaration, ModuleExportName,
};

fn is_component_name(name: &str) -> bool {
    name.chars().next().is_some_and(|c| c.is_ascii_uppercase())
}

/// Whether `source` parses as a module (by `path`'s extension). A file that
/// does not is a build error, not a reason to reload the page.
pub fn parses(source: &str, path: &str) -> bool {
    let allocator = oxc::allocator::Allocator::default();
    let st =
        oxc::span::SourceType::from_path(path).unwrap_or_else(|_| oxc::span::SourceType::tsx());
    let ret = oxc::parser::Parser::new(&allocator, source, st).parse();
    !ret.panicked && ret.diagnostics.is_empty()
}

/// `(export name, local binding)` pairs to register with the React Refresh
/// runtime, or `None` when the module is not a refresh boundary.
pub fn component_exports(source: &str, path: &str) -> Option<Vec<(String, String)>> {
    let allocator = oxc::allocator::Allocator::default();
    let st =
        oxc::span::SourceType::from_path(path).unwrap_or_else(|_| oxc::span::SourceType::tsx());
    let ret = oxc::parser::Parser::new(&allocator, source, st).parse();
    if ret.panicked || !ret.diagnostics.is_empty() {
        return None;
    }
    let mut out = Vec::new();
    for stmt in &ret.program.body {
        let Some(decl) = stmt.as_module_declaration() else {
            continue;
        };
        match decl {
            ModuleDeclaration::ExportDefaultDeclaration(d) => {
                let name = match &d.declaration {
                    ExportDefaultDeclarationKind::FunctionDeclaration(f) => {
                        f.id.as_ref().map(|i| i.name.to_string())
                    }
                    ExportDefaultDeclarationKind::ClassDeclaration(c) => {
                        c.id.as_ref().map(|i| i.name.to_string())
                    }
                    ExportDefaultDeclarationKind::Identifier(i) => Some(i.name.to_string()),
                    ExportDefaultDeclarationKind::TSInterfaceDeclaration(_) => continue,
                    _ => None,
                };
                match name {
                    Some(n) if is_component_name(&n) => out.push(("default".into(), n)),
                    _ => return None,
                }
            }
            ModuleDeclaration::ExportNamedDeclaration(n) => {
                if n.export_kind.is_type() {
                    continue;
                }
                if n.source.is_some() {
                    return None;
                }
                if let Some(d) = &n.declaration {
                    match d {
                        Declaration::FunctionDeclaration(f) => {
                            let id = f.id.as_ref()?.name.to_string();
                            if !is_component_name(&id) {
                                return None;
                            }
                            out.push((id.clone(), id));
                        }
                        Declaration::ClassDeclaration(c) => {
                            let id = c.id.as_ref()?.name.to_string();
                            if !is_component_name(&id) {
                                return None;
                            }
                            out.push((id.clone(), id));
                        }
                        Declaration::VariableDeclaration(v) => {
                            for dcl in &v.declarations {
                                for b in dcl.id.get_binding_identifiers() {
                                    let id = b.name.to_string();
                                    if !is_component_name(&id) {
                                        return None;
                                    }
                                    out.push((id.clone(), id));
                                }
                            }
                        }
                        // TS type/interface/enum-only declarations
                        Declaration::TSTypeAliasDeclaration(_)
                        | Declaration::TSInterfaceDeclaration(_) => {}
                        _ => return None,
                    }
                }
                for sp in &n.specifiers {
                    if sp.export_kind.is_type() {
                        continue;
                    }
                    let local = match &sp.local {
                        ModuleExportName::IdentifierReference(i) => i.name.to_string(),
                        ModuleExportName::IdentifierName(i) => i.name.to_string(),
                        ModuleExportName::StringLiteral(_) => return None,
                    };
                    let exported = sp.exported.name().to_string();
                    if !is_component_name(&local)
                        || (exported != "default" && !is_component_name(&exported))
                    {
                        return None;
                    }
                    out.push((exported, local));
                }
            }
            ModuleDeclaration::ExportAllDeclaration(_) => return None,
            _ => {}
        }
    }
    if out.is_empty() { None } else { Some(out) }
}

/// Code appended to a served refresh-boundary module: registers each
/// component with the runtime the dev server injected
/// (`window.__pledge_refresh`) under a stable `<module> <export>` id.
pub fn registration_code(module_id: &str, exports: &[(String, String)]) -> String {
    let mut s =
        String::from("\nif (typeof window !== \"undefined\" && window.__pledge_refresh) {\n");
    for (exported, local) in exports {
        let id = serde_json::to_string(&format!("{module_id} {exported}")).unwrap_or_default();
        s.push_str(&format!(
            "  window.__pledge_refresh.register({local}, {id});\n"
        ));
    }
    s.push_str("}\n");
    s
}

/// Whether component edits keep the page's state: the v2 policy says so, or
/// the project is a React app with `react-refresh` installed.
pub fn enabled(config: &crate::config::PledgeConfig) -> bool {
    match &config.dev_server.contract {
        Some(contract) => contract.fast_refresh,
        None => {
            let nm = config.root.join("node_modules");
            config.dev_server.hmr
                && nm.join("react-refresh/package.json").is_file()
                && nm.join("react-dom/package.json").is_file()
        }
    }
}

/// Tell the refresh runtime which hooks a module calls, in order: state kept
/// across a change of hooks would go to the wrong ones.
pub fn hooks_code(module_id: &str, source: &str) -> String {
    static HOOK: std::sync::OnceLock<regex::Regex> = std::sync::OnceLock::new();
    let hook = HOOK.get_or_init(|| regex::Regex::new(r"\buse[A-Z]\w*\s*\(").unwrap());
    let calls: Vec<&str> = hook
        .find_iter(source)
        .map(|m| m.as_str().trim_end_matches('(').trim_end())
        .collect();
    format!(
        "if (typeof window !== \"undefined\" && window.__pledge_refresh && window.__pledge_refresh.hooks) window.__pledge_refresh.hooks({}, {});\n",
        serde_json::to_string(module_id).unwrap_or_default(),
        serde_json::to_string(&calls.join(",")).unwrap_or_default()
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    fn names(src: &str) -> Option<Vec<String>> {
        component_exports(src, "x.tsx")
            .map(|v| v.into_iter().map(|(e, l)| format!("{e}={l}")).collect())
    }

    /// Goal 134: only-component modules are refresh boundaries; anything
    /// else reloads.
    #[test]
    fn only_component_modules_are_refresh_boundaries() {
        assert_eq!(
            names(
                "export default function Page() { return <div/>; }\nexport const Header = () => <h1/>;\nexport type P = {};\n"
            ),
            Some(vec!["default=Page".into(), "Header=Header".into()])
        );
        assert_eq!(
            names(
                "function A() {}\nconst B = () => null;\nexport { A, B as Bee };\nexport default A;\n"
            ),
            Some(vec!["A=A".into(), "Bee=B".into(), "default=A".into()])
        );
        assert_eq!(
            names("export class Widget {}\n"),
            Some(vec!["Widget=Widget".into()])
        );
        // non-components
        assert_eq!(
            names("export const helper = 1;\nexport function App() {}\n"),
            None
        );
        assert_eq!(names("export default () => <div/>;\n"), None);
        assert_eq!(names("export { A } from './a';\n"), None);
        assert_eq!(names("export * from './a';\n"), None);
        assert_eq!(names("const x = 1;\n"), None, "no exports");
        assert_eq!(names("export default function () {}\n"), None);
        assert_eq!(names("export function useThing() {}\n"), None);
    }

    #[test]
    fn registration_code_registers_each_export_by_module_id() {
        let c = registration_code("app/page.tsx", &[("default".into(), "Page".into())]);
        assert!(c.contains("window.__pledge_refresh.register(Page, \"app/page.tsx default\");"));
    }
}
