//! AST-based side-effect detection.
//!
//! Walks the parsed Oxc `Program` to classify top-level statements as
//! side-effect-free (declarations, imports, exports) or side-effectful
//! (calls, assignments, await, IIFEs, global writes).
//!
//! This replaces the string heuristic in `module_source_has_side_effects`
//! which misclassifies strings containing IIFE patterns, comments containing
//! `await`, and can't see inside object literals.

use oxc::allocator::Allocator;
use oxc::ast::ast::*;
use oxc::ast_visit::{Visit, walk};
use oxc::parser::{Parser, ParserReturn};
use oxc::span::SourceType;

/// AST-based side-effect detector.
///
/// Returns `true` if the module has top-level side effects — code that
/// executes at module evaluation time and can't be tree-shaken.
///
/// Returns `true` (conservative) if parsing fails — can't tree-shake
/// what we can't parse.
pub fn has_side_effects_ast(source: &str, source_type: SourceType) -> bool {
    let allocator = Allocator::default();
    let ParserReturn {
        program, panicked, ..
    } = Parser::new(&allocator, source, source_type).parse();

    if panicked {
        return true;
    }

    let mut detector = SideEffectDetector {
        has_side_effects: false,
        pure_exports: Vec::new(),
    };
    detector.visit_program(&program);
    detector.has_side_effects
}

/// `exports.X = <pure expression>` in a CommonJS module: assigning a pure
/// value to an export is not itself a general side effect. If no importer
/// demands the name, the assignment (and potentially the whole module) can
/// be dropped. These names are tracked separately from `has_side_effects`.
#[derive(Debug, Clone, Default)]
pub struct SideEffectDetector {
    has_side_effects: bool,
    /// Export names assigned via `exports.X = <pure expression>` (CommonJS).
    /// Not general side effects — droppable when undemanded.
    pure_exports: Vec<String>,
}

impl SideEffectDetector {
    /// Classify a top-level statement.
    ///
    /// Only top-level statements matter — side effects inside function
    /// bodies don't count (the function might never be called at module
    /// eval time). We do NOT recurse into function bodies.
    fn classify_statement(&mut self, stmt: &Statement) {
        if self.has_side_effects {
            return;
        }

        match stmt {
            // Pure: declarations that don't execute code at eval time
            Statement::ImportDeclaration(_)
            | Statement::ExportAllDeclaration(_)
            | Statement::TSTypeAliasDeclaration(_)
            | Statement::TSInterfaceDeclaration(_)
            | Statement::TSEnumDeclaration(_)
            | Statement::TSModuleDeclaration(_)
            | Statement::TSImportEqualsDeclaration(_) => {}

            // `export const x = compute();` executes `compute()` at eval
            // time exactly like the non-exported form — the declaration
            // inside must be classified, not waved through.
            Statement::ExportNamedDeclaration(decl) => {
                if let Some(inner) = &decl.declaration {
                    match inner {
                        Declaration::VariableDeclaration(v) => {
                            for d in &v.declarations {
                                if let Some(init) = &d.init {
                                    self.classify_expression(init);
                                }
                            }
                        }
                        Declaration::ClassDeclaration(c) => self.classify_class(c),
                        _ => {}
                    }
                }
            }

            Statement::ExportDefaultDeclaration(decl) => {
                // `export default function Foo() {}` → pure
                // `export default class Foo {}` → pure
                // `export default someExpr` → check the expression
                if let Some(expr) = decl.declaration.as_expression() {
                    self.classify_expression(expr);
                } else if let ExportDefaultDeclarationKind::ClassDeclaration(c) = &decl.declaration
                {
                    self.classify_class(c);
                }
            }

            Statement::VariableDeclaration(decl) => {
                // `const x = 1` → pure
                // `const x = someFunc()` → impure (call at eval time)
                // `const x = await fetch()` → impure (await at eval time)
                for d in &decl.declarations {
                    if let Some(init) = &d.init {
                        self.classify_expression(init);
                    }
                }
            }

            Statement::FunctionDeclaration(_) => {}
            Statement::ClassDeclaration(c) => self.classify_class(c),

            Statement::ExpressionStatement(expr_stmt) => {
                // Top-level expression — could be a call, assignment, etc.
                self.classify_expression(&expr_stmt.expression);
            }

            Statement::DebuggerStatement(_) => {
                self.has_side_effects = true;
            }
            Statement::EmptyStatement(_) => {}
            Statement::BlockStatement(block) => {
                for s in &block.body {
                    self.classify_statement(s);
                }
            }

            // if/for/while/throw/return/break/continue at module scope
            // means code runs at import time — side effect.
            _ => {
                self.has_side_effects = true;
            }
        }
    }

    /// A class definition runs code at eval time through its `extends`
    /// expression, its decorators (class, member and parameter decorators
    /// are all called when the class is defined), computed member keys,
    /// static field / accessor initializers and `static { }` blocks.
    /// Instance field initializers only run on `new`, so they stay pure.
    fn classify_class(&mut self, class: &Class) {
        if !class.decorators.is_empty() {
            self.has_side_effects = true;
            return;
        }
        if let Some(sup) = &class.super_class {
            self.classify_expression(sup);
        }
        for el in &class.body.body {
            if self.has_side_effects {
                return;
            }
            match el {
                ClassElement::StaticBlock(_) => self.has_side_effects = true,
                ClassElement::MethodDefinition(m) => {
                    if !m.decorators.is_empty()
                        || m.value
                            .params
                            .items
                            .iter()
                            .any(|p| !p.decorators.is_empty())
                    {
                        self.has_side_effects = true;
                    } else if m.computed
                        && let Some(key) = m.key.as_expression()
                    {
                        self.classify_expression(key);
                    }
                }
                ClassElement::PropertyDefinition(p) => {
                    if !p.decorators.is_empty() {
                        self.has_side_effects = true;
                        continue;
                    }
                    if p.computed
                        && let Some(key) = p.key.as_expression()
                    {
                        self.classify_expression(key);
                    }
                    if p.r#static
                        && let Some(value) = &p.value
                    {
                        self.classify_expression(value);
                    }
                }
                ClassElement::AccessorProperty(p) => {
                    if !p.decorators.is_empty() {
                        self.has_side_effects = true;
                        continue;
                    }
                    if p.computed
                        && let Some(key) = p.key.as_expression()
                    {
                        self.classify_expression(key);
                    }
                    if p.r#static
                        && let Some(value) = &p.value
                    {
                        self.classify_expression(value);
                    }
                }
                ClassElement::TSIndexSignature(_) => {}
            }
        }
    }

    /// Classify an expression at module top level.
    ///
    /// Only calls, awaits, new, assignments, updates, and yields count
    /// as side effects. Pure reads of identifiers and literals don't.
    fn classify_expression(&mut self, expr: &Expression) {
        if self.has_side_effects {
            return;
        }

        match expr {
            Expression::CallExpression(_)
            | Expression::NewExpression(_)
            | Expression::AwaitExpression(_)
            | Expression::UpdateExpression(_)
            | Expression::YieldExpression(_)
            // `tag`x`` is a call; `import('x')` starts a load.
            | Expression::TaggedTemplateExpression(_)
            | Expression::ImportExpression(_) => {
                self.has_side_effects = true;
            }
            Expression::AssignmentExpression(a) => {
                // `exports.X = <pure expression>` (CommonJS) is a pure export
                // assignment: no general side effect. Track the name so the
                // tree-shaker can drop the module when the export is undemanded.
                // Any other assignment is a side effect.
                if let AssignmentTarget::StaticMemberExpression(member) = &a.left {
                    if let Expression::Identifier(obj) = &member.object {
                        if obj.name == "exports" && Self::is_pure_expression(&a.right) {
                            if let oxc::ast::ast::StaticMemberProperty::IdentifierName(name) = &member.property {
                                self.pure_exports.push(name.name.to_string());
                            }
                            return;
                        }
                    }
                }
                self.has_side_effects = true;
            }

            // Wrappers: the effect is in what they wrap.
            Expression::ParenthesizedExpression(p) => self.classify_expression(&p.expression),
            // Member access (`o.x`) may trigger a getter with side effects —
            // conservatively effectful (matches esbuild/Rollup; goal 305).
            Expression::MemberExpression(_) => self.has_side_effects = true,
            Expression::ChainExpression(_) => {
                // Optional call chains (`a?.()`) — conservatively effectful.
                self.has_side_effects = true;
            }
            Expression::UnaryExpression(u) => {
                if matches!(u.operator, UnaryOperator::Delete) {
                    self.has_side_effects = true;
                } else {
                    self.classify_expression(&u.argument);
                }
            }
            Expression::BinaryExpression(b) => {
                self.classify_expression(&b.left);
                self.classify_expression(&b.right);
            }
            // `const A = class { static x = f() }` evaluates like a declaration.
            Expression::ClassExpression(c) => self.classify_class(c),
            Expression::TSAsExpression(e) => self.classify_expression(&e.expression),
            Expression::TSSatisfiesExpression(e) => self.classify_expression(&e.expression),
            Expression::TSNonNullExpression(e) => self.classify_expression(&e.expression),
            Expression::TSTypeAssertion(e) => self.classify_expression(&e.expression),

            // Recurse into compound expressions — embedded calls count
            Expression::TemplateLiteral(tpl) => {
                for e in &tpl.expressions {
                    self.classify_expression(e);
                }
            }
            Expression::LogicalExpression(logical) => {
                self.classify_expression(&logical.left);
                self.classify_expression(&logical.right);
            }
            Expression::ConditionalExpression(cond) => {
                self.classify_expression(&cond.test);
                self.classify_expression(&cond.consequent);
                self.classify_expression(&cond.alternate);
            }
            Expression::SequenceExpression(seq) => {
                for e in &seq.expressions {
                    self.classify_expression(e);
                }
            }
            Expression::ArrayExpression(arr) => {
                for el in &arr.elements {
                    if let Some(e) = el.as_expression() {
                        self.classify_expression(e);
                    }
                    if let ArrayExpressionElement::SpreadElement(spread) = el {
                        self.classify_expression(&spread.argument);
                    }
                }
            }
            Expression::ObjectExpression(obj) => {
                for prop in &obj.properties {
                    match prop {
                        ObjectPropertyKind::ObjectProperty(p) => {
                            self.classify_expression(&p.value);
                        }
                        ObjectPropertyKind::SpreadProperty(spread) => {
                            self.classify_expression(&spread.argument);
                        }
                    }
                }
            }

            // Pure: identifiers, literals, member access, arrow functions,
            // function expressions, class expressions
            _ => {}
        }
    }

    /// True when `expr` is provably pure: literals, identifiers, or arrays/
    /// objects whose every element/value is itself pure. Member access,
    /// calls, awaits and anything else are conservatively impure.
    fn is_pure_expression(expr: &Expression) -> bool {
        match expr {
            Expression::StringLiteral(_)
            | Expression::NumericLiteral(_)
            | Expression::BooleanLiteral(_)
            | Expression::NullLiteral(_)
            | Expression::BigIntLiteral(_)
            | Expression::Identifier(_) => true,
            Expression::ArrayExpression(arr) => arr
                .elements
                .iter()
                .all(|el| el.as_expression().map_or(true, Self::is_pure_expression)),
            Expression::ObjectExpression(obj) => obj
                .properties
                .iter()
                .all(|prop| matches!(prop, ObjectPropertyKind::ObjectProperty(p) if Self::is_pure_expression(&p.value))),
            _ => false,
        }
    }
}

impl Visit<'_> for SideEffectDetector {
    fn visit_program(&mut self, program: &Program<'_>) {
        for stmt in &program.body {
            self.classify_statement(stmt);
            if self.has_side_effects {
                return;
            }
        }
    }
}

/// How one `import`/`export … from` statement binds the *target* module.
#[derive(Debug, Clone, Default)]
pub struct ParsedEdge {
    /// The module specifier as written (`"./x"`, `"react"`).
    pub specifier: String,
    /// Named/default imports (`import { a }`, `import d` — `"default"` for
    /// the latter). Bound names conservatively count as used.
    pub import_names: Vec<String>,
    /// Re-exports through this module: `(name imported from the target,
    /// name this module exports it as)`. `export { a as b } from "m"` is
    /// `("a", "b")`; demand flows only if `b` is itself imported downstream.
    pub reexports: Vec<(String, String)>,
    /// `import "x"` — no bindings; keeps the target only for side effects.
    pub side_effect_only: bool,
    /// `import * as ns` / `export *` — opaque to name-level analysis.
    pub all: bool,
    /// `module.exports = require("x")` in a CommonJS module that does
    /// nothing else (the React entry pattern, ROADMAP-2 goal 124): every
    /// name demanded of this module is demanded of the target.
    pub forward: bool,
    /// `import("x")`: the target is loaded when the call runs, and whoever
    /// gets the module may read any export of it.
    pub dynamic: bool,
}

/// `module.exports = require("<lit>")` → the literal.
fn forwarded_require(stmt: &Statement) -> Option<String> {
    let Statement::ExpressionStatement(e) = stmt else {
        return None;
    };
    let Expression::AssignmentExpression(a) = &e.expression else {
        return None;
    };
    if a.operator != AssignmentOperator::Assign {
        return None;
    }
    let AssignmentTarget::StaticMemberExpression(m) = &a.left else {
        return None;
    };
    let Expression::Identifier(obj) = &m.object else {
        return None;
    };
    if obj.name != "module" || m.property.name != "exports" {
        return None;
    }
    let Expression::CallExpression(c) = &a.right else {
        return None;
    };
    let Expression::Identifier(callee) = &c.callee else {
        return None;
    };
    if callee.name != "require" || c.arguments.len() != 1 {
        return None;
    }
    match &c.arguments[0] {
        Argument::StringLiteral(s) => Some(s.value.to_string()),
        _ => None,
    }
}

/// The specifiers of a CommonJS module whose only statements are
/// `module.exports = require("x")`, possibly under `if` branches (React's
/// `if (process.env.NODE_ENV === 'production') module.exports = require(…)
/// else …`). `None` for any other module.
pub fn forwarding_targets(program: &Program) -> Option<Vec<String>> {
    fn walk(stmt: &Statement, out: &mut Vec<String>) -> bool {
        if let Some(s) = forwarded_require(stmt) {
            out.push(s);
            return true;
        }
        match stmt {
            Statement::BlockStatement(b) => b.body.iter().all(|s| walk(s, out)),
            Statement::IfStatement(i) => {
                // The test only reads (`process.env.NODE_ENV === "…"`).
                matches!(
                    &i.test,
                    Expression::BinaryExpression(_)
                        | Expression::StaticMemberExpression(_)
                        | Expression::Identifier(_)
                        | Expression::BooleanLiteral(_)
                ) && walk(&i.consequent, out)
                    && i.alternate.as_ref().is_none_or(|a| walk(a, out))
            }
            Statement::EmptyStatement(_) => true,
            _ => false,
        }
    }
    let mut out = Vec::new();
    if program.body.is_empty() || !program.body.iter().all(|s| walk(s, &mut out)) {
        return None;
    }
    (!out.is_empty()).then_some(out)
}

/// Per-module static analysis shared by the side-effect pass and the
/// export-demand tree shaker: a single Oxc parse producing both.
#[derive(Debug, Clone, Default)]
pub struct ModuleAnalysis {
    /// Top-level side effects (see [`has_side_effects_ast`]).
    pub has_side_effects: bool,
    /// Static `import` / `export … from` statements in source order, then
    /// the `import()` and mixed-in `require()` calls (whole modules).
    pub edges: Vec<ParsedEdge>,
    /// The module loads files its imports do not name: `import.meta.glob`
    /// or an `import()` put together at run time.
    pub loads_unnamed: bool,
    /// Export names assigned via `exports.X = <pure expression>` (CommonJS).
    /// Not general side effects — droppable when undemanded.
    pub pure_exports: Vec<String>,
}

/// `import()`, `require()` and `import.meta.glob` calls anywhere in a file.
#[derive(Default)]
struct Loads {
    dynamic: Vec<String>,
    required: Vec<String>,
    unnamed: bool,
}

impl Loads {
    fn literal(e: &Expression) -> Option<String> {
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
}

impl<'a> Visit<'a> for Loads {
    fn visit_import_expression(&mut self, it: &ImportExpression<'a>) {
        match Self::literal(&it.source) {
            Some(s) => self.dynamic.push(s),
            None => self.unnamed = true,
        }
        walk::walk_import_expression(self, it);
    }

    fn visit_call_expression(&mut self, it: &CallExpression<'a>) {
        match &it.callee {
            Expression::Identifier(f) if f.name == "require" => {
                let argument = it.arguments.first().and_then(Argument::as_expression);
                self.required.extend(argument.and_then(Self::literal));
            }
            Expression::StaticMemberExpression(m)
                if m.property.name == "glob" && matches!(&m.object, Expression::ImportMeta(_)) =>
            {
                self.unnamed = true;
            }
            _ => {}
        }
        walk::walk_call_expression(self, it);
    }
}

fn export_name_string(name: &ModuleExportName) -> String {
    match name {
        ModuleExportName::IdentifierName(n) => n.name.to_string(),
        ModuleExportName::IdentifierReference(n) => n.name.to_string(),
        ModuleExportName::StringLiteral(l) => l.value.to_string(),
    }
}

/// Parse `source` once and classify both its top-level side effects and the
/// shape of every static module edge. `has_side_effects` stays `true` when
/// parsing fails — we never tree-shake what we cannot read.
pub fn analyze_module(source: &str, source_type: SourceType) -> ModuleAnalysis {
    let allocator = Allocator::default();
    let ParserReturn {
        program, panicked, ..
    } = Parser::new(&allocator, source, source_type).parse();

    if panicked {
        return ModuleAnalysis {
            has_side_effects: true,
            ..Default::default()
        };
    }

    let mut detector = SideEffectDetector {
        has_side_effects: false,
        pure_exports: Vec::new(),
    };
    detector.visit_program(&program);

    let mut edges: Vec<ParsedEdge> = Vec::new();
    // Goal 124: a CommonJS module that only forwards `module.exports`.
    for spec in forwarding_targets(&program).unwrap_or_default() {
        edges.push(ParsedEdge {
            specifier: spec,
            forward: true,
            ..Default::default()
        });
    }
    for stmt in &program.body {
        match stmt {
            Statement::ImportDeclaration(d) => {
                if d.import_kind == ImportOrExportKind::Type {
                    // `import type` is erased at compile time — it must not
                    // keep the target alive (and isn't a real dep edge).
                    continue;
                }
                let mut edge = ParsedEdge {
                    specifier: d.source.value.to_string(),
                    ..Default::default()
                };
                match &d.specifiers {
                    None => edge.side_effect_only = true,
                    Some(specs) if specs.is_empty() => edge.side_effect_only = true,
                    Some(specs) => {
                        for s in specs {
                            match s {
                                ImportDeclarationSpecifier::ImportSpecifier(sp) => {
                                    edge.import_names.push(export_name_string(&sp.imported));
                                }
                                ImportDeclarationSpecifier::ImportDefaultSpecifier(_) => {
                                    edge.import_names.push("default".to_string());
                                }
                                ImportDeclarationSpecifier::ImportNamespaceSpecifier(_) => {
                                    edge.all = true;
                                }
                            }
                        }
                    }
                }
                edges.push(edge);
            }
            Statement::ExportAllDeclaration(d) => {
                if d.export_kind == ImportOrExportKind::Type {
                    continue;
                }
                edges.push(ParsedEdge {
                    specifier: d.source.value.to_string(),
                    all: true,
                    ..Default::default()
                });
            }
            Statement::ExportNamedDeclaration(d) => {
                if d.export_kind == ImportOrExportKind::Type || d.source.is_none() {
                    continue;
                }
                let src = d.source.as_ref().unwrap();
                let mut edge = ParsedEdge {
                    specifier: src.value.to_string(),
                    ..Default::default()
                };
                for s in &d.specifiers {
                    edge.reexports.push((
                        export_name_string(&s.local),
                        export_name_string(&s.exported),
                    ));
                }
                edges.push(edge);
            }
            _ => {}
        }
    }

    // `import {n} from "./a"` says which names it reads; an `import("./a")`
    // next to it does not, whatever the first one says.
    let mut loads = Loads::default();
    let imports_once = edges.len();
    if source.matches("import").count() > imports_once || source.contains("require") {
        loads.visit_program(&program);
    }
    for specifier in loads.dynamic {
        edges.push(ParsedEdge {
            specifier,
            all: true,
            dynamic: true,
            ..Default::default()
        });
    }
    // In a file that only `require`s nothing else constrains the target.
    if imports_once > 0 && !edges[..imports_once].iter().any(|e| e.forward) {
        for specifier in loads.required {
            edges.push(ParsedEdge {
                specifier,
                all: true,
                ..Default::default()
            });
        }
    }

    ModuleAnalysis {
        has_side_effects: detector.has_side_effects,
        edges,
        loads_unnamed: loads.unnamed,
        pure_exports: detector.pure_exports,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn has_sx(source: &str) -> bool {
        has_side_effects_ast(source, SourceType::mjs())
    }

    #[test]
    fn exported_declarations_with_calls_are_side_effects() {
        assert!(has_sx("export const registered = register();"));
        assert!(has_sx("export let a = 1, b = init();"));
        assert!(!has_sx("export const x = 1; export function f() { g(); }"));
    }

    #[test]
    fn parenthesized_and_wrapped_calls_are_side_effects() {
        assert!(has_sx("const x = (foo());"));
        assert!(has_sx("const x = 1 + foo();"));
        assert!(has_sx("const x = !foo();"));
        assert!(has_sx("const x = tag`a`;"));
        assert!(has_sx("const x = a?.b();"));
        assert!(!has_sx("const x = (1 + 2) * 3;"));
    }

    /// BUGS-2026-12-17 #50: decorators and static initializers run when the
    /// class is defined, so the module is not pure.
    #[test]
    fn decorators_and_static_initializers_are_side_effects() {
        let ts = |s: &str| has_side_effects_ast(s, SourceType::ts());
        assert!(ts("@Component({}) export class A {}"));
        assert!(ts("export class A { @Input() x = 1; }"));
        assert!(ts("export class A { @HostListener('x') m() {} }"));
        assert!(ts("export class A { constructor(@Inject(T) t: any) {} }"));
        assert!(ts("export class A { @observable accessor v = 1; }"));
        assert!(has_sx("export class A { static registry = register(); }"));
        assert!(has_sx("export class A { static accessor v = make(); }"));
        assert!(has_sx("class A { [key()]() {} }"));
        assert!(has_sx("class A { [key()] = 1; }"));
        assert!(has_sx("const A = class { static x = f(); };"));
        assert!(has_sx("export default class { static x = f(); }"));
        // Still pure: instance initializers run only on `new`.
        assert!(!has_sx(
            "export class A { x = make(); static y = 1; m() { f(); } }"
        ));
        assert!(!has_sx("const A = class { x = f(); };"));
    }

    #[test]
    fn class_extends_call_and_static_blocks_are_side_effects() {
        assert!(has_sx("class A extends mixin(B) {}"));
        assert!(has_sx("export class A extends mixin(B) {}"));
        assert!(has_sx("class A { static { init(); } }"));
        assert!(!has_sx("class A extends B { m() { init(); } }"));
    }

    #[test]
    fn react_style_forwarders_are_recognised() {
        let src = "'use strict';\nif (process.env.NODE_ENV === 'production') {\n  module.exports = require('./cjs/a.production.js');\n} else {\n  module.exports = require('./cjs/a.development.js');\n}\n";
        let a = analyze_module(src, SourceType::cjs());
        let fwd: Vec<&str> = a
            .edges
            .iter()
            .filter(|e| e.forward)
            .map(|e| e.specifier.as_str())
            .collect();
        assert_eq!(fwd, ["./cjs/a.production.js", "./cjs/a.development.js"]);
        // Anything else in the module: not a forwarder.
        for other in [
            "module.exports = require('./x'); module.exports.extra = 1;",
            "module.exports = require(name);",
            "exports.a = 1;",
            "if (f()) { module.exports = require('./x'); }",
        ] {
            let a = analyze_module(other, SourceType::cjs());
            assert!(a.edges.iter().all(|e| !e.forward), "{other}");
        }
    }

    #[test]
    fn pure_imports() {
        assert!(!has_sx("import { foo } from 'bar';"));
    }

    #[test]
    fn pure_const_literal() {
        assert!(!has_sx("const x = 1;"));
    }

    #[test]
    fn pure_function_decl() {
        assert!(!has_sx("function foo() { console.log('hi'); }"));
    }

    #[test]
    fn pure_class_decl() {
        assert!(!has_sx("class Foo { bar() {} }"));
    }

    #[test]
    fn pure_export_default_function() {
        assert!(!has_sx("export default function Foo() {}"));
    }

    #[test]
    fn pure_export_default_arrow() {
        assert!(!has_sx("export default () => {};"));
    }

    #[test]
    fn impure_top_level_call() {
        assert!(has_sx("console.log('hi');"));
    }

    #[test]
    fn impure_const_with_call() {
        assert!(has_sx("const x = someFunc();"));
    }

    #[test]
    fn impure_top_level_await() {
        assert!(has_sx("await fetch('/api');"));
    }

    #[test]
    fn impure_const_with_await() {
        assert!(has_sx("const x = await fetch('/api');"));
    }

    #[test]
    fn impure_assignment() {
        assert!(has_sx("window.foo = 'bar';"));
    }

    #[test]
    fn impure_update() {
        assert!(has_sx("i++;"));
    }

    #[test]
    fn impure_new_expression() {
        assert!(has_sx("new Foo();"));
    }

    #[test]
    fn impure_iife() {
        assert!(has_sx("(() => { console.log('hi'); })();"));
    }

    #[test]
    fn pure_string_containing_iife_pattern() {
        // The string heuristic falsely flags this; AST walker doesn't.
        assert!(!has_sx("const s = \"(() => foo()\";"));
    }

    #[test]
    fn pure_comment_containing_await() {
        // The string heuristic falsely flags this; AST walker doesn't.
        assert!(!has_sx("// await something\nconst x = 1;"));
    }

    #[test]
    fn impure_export_default_with_call() {
        assert!(has_sx("export default someFunc();"));
    }

    #[test]
    fn impure_export_default_object_with_call() {
        // The string heuristic misses this; AST walker catches it.
        assert!(has_sx("export default { x: foo() };"));
    }

    #[test]
    fn impure_logical_with_call() {
        // The string heuristic misses this; AST walker catches it.
        assert!(has_sx("const x = a && b();"));
    }

    #[test]
    fn impure_debugger() {
        assert!(has_sx("debugger;"));
    }

    #[test]
    fn pure_empty() {
        assert!(!has_sx(""));
    }

    #[test]
    fn pure_multiple_declarations() {
        assert!(!has_sx(
            "const a = 1; const b = 2; function f() {} class C {}"
        ));
    }

    #[test]
    fn impure_if_statement() {
        assert!(has_sx("if (x) { foo(); }"));
    }

    #[test]
    fn impure_throw() {
        assert!(has_sx("throw new Error('oops');"));
    }

    /// Goal 305: reading a property (`o.x`) may trigger a getter with side
    // effects — esbuild/Rollup keep `export const v = o.x` even when `v` is
    // unread. Member access is conservatively effectful.
    #[test]
    fn member_expression_is_effectful() {
        assert!(has_sx("const v = o.x;"));
        assert!(has_sx("export const v = o.x;"));
        assert!(has_sx("o.x;"));
        assert!(has_sx("const v = o['x'];"));
        assert!(has_sx("const v = a.b.c;"));
        // Plain member access still pure when it's a literal property read
        // with no getter — but we can't know, so conservatively effectful.
    }
}
