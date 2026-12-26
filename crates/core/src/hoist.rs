//! Scope hoisting for production chunks (ROADMAP goal 61; on by default,
//! `build.scopeHoist: false` turns it off).
//!
//! The default bundle format gives every module its own `__pp.def` record
//! and links modules through `__pp.req` at run time. With scope hoisting,
//! an ES module that only one module of the same chunk imports (and only
//! through static `import` / `export … from` declarations) is folded into
//! that importer: the two become one module record. Folding is applied
//! recursively, so each record is the root of a tree of folded modules.
//!
//! This module does the folding at the source level, before lowering:
//! [`combine`] turns a tree of members into one ES module text, which the
//! normal lowering ([`crate::bundle::lower_module_with`]) then treats like
//! any other module. In that text
//!
//! - every top-level binding of a folded module gets a fresh name, one that
//!   no member declares or reads anywhere, so nothing can capture it;
//! - an import of a folded module becomes a direct reference to the
//!   exporter's (renamed) binding, which keeps ESM live-binding semantics:
//!   it is the same variable;
//! - the remaining imports of every member are regenerated as import
//!   declarations whose specifiers carry their resolution
//!   ([`encode_spec`]), since the combined module has one importer path;
//! - a member's body comes after the import declarations and the folded
//!   bodies it depends on, in ESM evaluation order.
//!
//! The engine decides what may be folded ([`analyze`] reports what a module
//! does that rules it out) and falls back to plain records when [`combine`]
//! refuses a tree.

use std::collections::{HashMap, HashSet};

use oxc::allocator::Allocator;
use oxc::ast::AstKind;
use oxc::ast::ast::*;
use oxc::ast_visit::Visit;
use oxc::parser::Parser;
use oxc::span::{GetSpan, SourceType, Span};
use oxc::syntax::scope::ScopeFlags;

use crate::bundle::SpecResolution;

/// Specifier prefix of a regenerated import of a bundled module (followed
/// by the module key).
pub const MODULE_PREFIX: &str = "\0pp:";
/// Specifier prefix of a regenerated import of an external specifier.
pub const EXTERNAL_PREFIX: &str = "\0ppx:";

/// The specifier text a regenerated import uses for a resolution.
pub fn encode_spec(res: &SpecResolution) -> String {
    match res {
        SpecResolution::Module(k) => format!("{MODULE_PREFIX}{k}"),
        SpecResolution::External(s) => format!("{EXTERNAL_PREFIX}{s}"),
    }
}

/// The resolution an encoded specifier carries, `None` for a plain one.
pub fn decode_spec(spec: &str) -> Option<SpecResolution> {
    if let Some(k) = spec.strip_prefix(MODULE_PREFIX) {
        Some(SpecResolution::Module(k.to_string()))
    } else {
        spec.strip_prefix(EXTERNAL_PREFIX)
            .map(|s| SpecResolution::External(s.to_string()))
    }
}

/// What the engine needs to know about one module's code.
#[derive(Debug, Default, Clone)]
pub struct Facts {
    /// Why the module cannot be folded into an importer (`None` when it
    /// can). A module that cannot be folded may still be a tree's root.
    pub blocker: Option<&'static str>,
    /// Specifiers of static `import` / `export … from` declarations, in
    /// source order (duplicates kept once).
    pub static_specs: Vec<String>,
    /// Specifiers whose target must keep its own record: imported as a
    /// namespace, re-exported with `export *`, or loaded through `require`
    /// or `import()`.
    pub pinned: HashSet<String>,
    /// True when an import declaration carries attributes (`with {…}`):
    /// the module is then left out of hoisting entirely.
    pub attributes: bool,
    /// True when evaluating the module's own statements reads and changes
    /// nothing outside them (only declarations with literal, function or
    /// class values): when its body runs, relative to other modules,
    /// cannot be observed.
    pub inert: bool,
    /// Every name the module declares (in any scope) or reads as a global.
    pub names: HashSet<String>,
}

/// An expression whose evaluation reads no binding and calls nothing.
fn inert_expr(e: &Expression) -> bool {
    match e {
        Expression::StringLiteral(_)
        | Expression::NumericLiteral(_)
        | Expression::BooleanLiteral(_)
        | Expression::NullLiteral(_)
        | Expression::BigIntLiteral(_)
        | Expression::RegExpLiteral(_)
        | Expression::FunctionExpression(_)
        | Expression::ArrowFunctionExpression(_) => true,
        Expression::Identifier(i) => i.name == "undefined",
        Expression::TemplateLiteral(t) => t.expressions.is_empty(),
        Expression::ClassExpression(c) => inert_class(c),
        Expression::ParenthesizedExpression(p) => inert_expr(&p.expression),
        Expression::UnaryExpression(u) => {
            u.operator != UnaryOperator::Delete && inert_expr(&u.argument)
        }
        Expression::BinaryExpression(b) => inert_expr(&b.left) && inert_expr(&b.right),
        Expression::LogicalExpression(l) => inert_expr(&l.left) && inert_expr(&l.right),
        Expression::ConditionalExpression(c) => {
            inert_expr(&c.test) && inert_expr(&c.consequent) && inert_expr(&c.alternate)
        }
        Expression::ArrayExpression(a) => a.elements.iter().all(|el| match el {
            ArrayExpressionElement::SpreadElement(_) => false,
            ArrayExpressionElement::Elision(_) => true,
            e => e.as_expression().is_some_and(inert_expr),
        }),
        Expression::ObjectExpression(o) => o.properties.iter().all(|p| match p {
            ObjectPropertyKind::ObjectProperty(p) => {
                (!p.computed || p.key.as_expression().is_some_and(inert_expr))
                    && inert_expr(&p.value)
            }
            ObjectPropertyKind::SpreadProperty(_) => false,
        }),
        _ => false,
    }
}

/// A class whose definition evaluates nothing observable.
fn inert_class(c: &Class) -> bool {
    c.super_class.is_none()
        && c.decorators.is_empty()
        && c.body.body.iter().all(|el| match el {
            ClassElement::StaticBlock(_) => false,
            ClassElement::MethodDefinition(m) => {
                m.decorators.is_empty()
                    && (!m.computed || m.key.as_expression().is_some_and(inert_expr))
            }
            ClassElement::PropertyDefinition(p) => {
                p.decorators.is_empty()
                    && (!p.computed || p.key.as_expression().is_some_and(inert_expr))
                    && (!p.r#static || p.value.as_ref().is_none_or(inert_expr))
            }
            ClassElement::AccessorProperty(p) => {
                p.decorators.is_empty()
                    && !p.computed
                    && (!p.r#static || p.value.as_ref().is_none_or(inert_expr))
            }
            ClassElement::TSIndexSignature(_) => true,
        })
}

fn inert_decl(d: &Declaration) -> bool {
    match d {
        Declaration::FunctionDeclaration(_) => true,
        Declaration::ClassDeclaration(c) => inert_class(c),
        Declaration::VariableDeclaration(v) => v.declarations.iter().all(|d| {
            matches!(d.id, BindingPattern::BindingIdentifier(_))
                && d.init.as_ref().is_none_or(inert_expr)
        }),
        _ => false,
    }
}

fn inert_stmt(s: &Statement) -> bool {
    match s {
        Statement::ImportDeclaration(_)
        | Statement::ExportAllDeclaration(_)
        | Statement::EmptyStatement(_) => true,
        Statement::ExportNamedDeclaration(d) => d.declaration.as_ref().is_none_or(inert_decl),
        Statement::ExportDefaultDeclaration(d) => match &d.declaration {
            ExportDefaultDeclarationKind::FunctionDeclaration(_) => true,
            ExportDefaultDeclarationKind::ClassDeclaration(c) => inert_class(c),
            ExportDefaultDeclarationKind::TSInterfaceDeclaration(_) => true,
            e => e.as_expression().is_some_and(inert_expr),
        },
        Statement::FunctionDeclaration(_) => true,
        Statement::ClassDeclaration(c) => inert_class(c),
        Statement::VariableDeclaration(v) => v.declarations.iter().all(|d| {
            matches!(d.id, BindingPattern::BindingIdentifier(_))
                && d.init.as_ref().is_none_or(inert_expr)
        }),
        _ => false,
    }
}

/// Finds top-level `this` (not inside a non-arrow function or a class
/// body) and every `import()` / `require("…")` specifier.
#[derive(Default)]
struct Scan {
    depth: u32,
    top_this: bool,
    dynamic_import: bool,
    tla: bool,
    pinned: Vec<String>,
}

impl<'a> Visit<'a> for Scan {
    fn visit_this_expression(&mut self, _it: &ThisExpression) {
        if self.depth == 0 {
            self.top_this = true;
        }
    }
    fn visit_function(&mut self, it: &Function<'a>, flags: ScopeFlags) {
        self.depth += 1;
        oxc::ast_visit::walk::walk_function(self, it, flags);
        self.depth -= 1;
    }
    fn visit_class_body(&mut self, it: &ClassBody<'a>) {
        self.depth += 1;
        oxc::ast_visit::walk::walk_class_body(self, it);
        self.depth -= 1;
    }
    fn visit_await_expression(&mut self, it: &AwaitExpression<'a>) {
        if self.depth == 0 {
            self.tla = true;
        }
        oxc::ast_visit::walk::walk_await_expression(self, it);
    }
    fn visit_for_of_statement(&mut self, it: &ForOfStatement<'a>) {
        if it.r#await && self.depth == 0 {
            self.tla = true;
        }
        oxc::ast_visit::walk::walk_for_of_statement(self, it);
    }
    fn visit_arrow_function_expression(&mut self, it: &ArrowFunctionExpression<'a>) {
        // `this` passes through arrows, `await` does not.
        let tla = self.tla;
        oxc::ast_visit::walk::walk_arrow_function_expression(self, it);
        self.tla = tla;
    }
    fn visit_import_expression(&mut self, it: &ImportExpression<'a>) {
        self.dynamic_import = true;
        if let Expression::StringLiteral(s) = &it.source {
            self.pinned.push(s.value.to_string());
        }
        oxc::ast_visit::walk::walk_import_expression(self, it);
    }
    fn visit_call_expression(&mut self, it: &CallExpression<'a>) {
        if let Expression::Identifier(id) = &it.callee
            && id.name == "require"
            && let Some(Argument::StringLiteral(s)) = it.arguments.first()
        {
            self.pinned.push(s.value.to_string());
        }
        oxc::ast_visit::walk::walk_call_expression(self, it);
    }
}

/// Free names that mean the code is not plain ESM, or that it could
/// observe its own top-level names by string (`eval`).
const BLOCKING_GLOBALS: &[&str] = &[
    "require",
    "module",
    "exports",
    "__dirname",
    "__filename",
    "eval",
    "arguments",
];

/// Inspect one module's transformed code.
pub fn analyze(code: &str) -> Facts {
    let allocator = Allocator::default();
    let ret = Parser::new(&allocator, code, SourceType::mjs()).parse();
    let mut facts = Facts::default();
    if ret.panicked || ret.diagnostics.has_errors() {
        facts.blocker = Some("does not parse as an ES module");
        return facts;
    }
    let program = &ret.program;
    facts.inert = program.body.iter().all(inert_stmt);
    let push_spec = |facts: &mut Facts, s: &str| {
        if !facts.static_specs.iter().any(|x| x == s) {
            facts.static_specs.push(s.to_string());
        }
    };
    for stmt in &program.body {
        match stmt {
            Statement::ImportDeclaration(d) => {
                push_spec(&mut facts, &d.source.value);
                facts.attributes |= d.with_clause.is_some() || d.phase.is_some();
                if d.specifiers.as_ref().is_some_and(|s| {
                    s.iter().any(|s| {
                        matches!(s, ImportDeclarationSpecifier::ImportNamespaceSpecifier(_))
                    })
                }) {
                    facts.pinned.insert(d.source.value.to_string());
                }
            }
            Statement::ExportNamedDeclaration(d) => {
                if let Some(src) = &d.source {
                    push_spec(&mut facts, &src.value);
                    facts.attributes |= d.with_clause.is_some();
                }
            }
            Statement::ExportAllDeclaration(d) => {
                push_spec(&mut facts, &d.source.value);
                facts.attributes |= d.with_clause.is_some();
                facts.pinned.insert(d.source.value.to_string());
                facts.blocker.get_or_insert("uses `export *`");
            }
            _ => {}
        }
    }
    let mut scan = Scan::default();
    scan.visit_program(program);
    facts.pinned.extend(scan.pinned);
    if scan.tla {
        facts.blocker.get_or_insert("has top-level await");
    }
    if scan.top_this {
        facts.blocker.get_or_insert("reads top-level `this`");
    }
    if scan.dynamic_import {
        facts.blocker.get_or_insert("uses `import()`");
    }
    let semantic = oxc::semantic::SemanticBuilder::new()
        .build(program)
        .semantic;
    let unresolved = semantic.scoping().root_unresolved_references();
    if let Some(name) = BLOCKING_GLOBALS
        .iter()
        .find(|n| unresolved.contains_key(**n))
    {
        facts.blocker.get_or_insert(match *name {
            "eval" => "calls `eval`",
            "arguments" => "reads `arguments` at top level",
            _ => "uses CommonJS (`require`/`module`/`exports`)",
        });
    }
    facts.names = scoping_names(semantic.scoping());
    facts
}

/// One module of a hoisting tree.
pub struct Member<'a> {
    /// The module's transformed code (no trailing `sourceMappingURL`).
    pub code: &'a str,
    /// Static specifiers whose target is folded into this tree: the
    /// target's index in the member list. Every other specifier is
    /// regenerated through the resolver given to [`combine`].
    pub inline: HashMap<String, usize>,
    /// The exports some module still reads, from the optimizer's demand
    /// data; `None` keeps them all. A folded member drops the inert
    /// declarations that only dead exports need.
    pub keep: Option<HashSet<String>>,
    /// Keys of record modules the optimizer proved have no side effects
    /// and no export anyone reads (tree-shaken stubs): an import of one
    /// that binds nothing still read is dropped instead of kept for its
    /// side effects, and a re-export of one that no one reads is dropped.
    pub pure: std::sync::Arc<HashSet<String>>,
    /// [`Facts::names`] of the code.
    pub names: HashSet<String>,
}

/// Whether `res` names a record module listed in `pure`.
fn is_pure(member: &Member<'_>, res: &SpecResolution) -> bool {
    matches!(res, SpecResolution::Module(k) if member.pure.contains(k))
}

/// Where one member's own code sits in the combined text.
#[derive(Debug, Clone)]
pub struct Segment {
    pub member: usize,
    /// Byte range of the member's edited code in [`Combined::code`].
    pub start: u32,
    pub end: u32,
    /// The edits that turned the member's code into that range, as
    /// `(start, end, new_len)` in the member's code, ascending.
    pub shifts: Vec<(u32, u32, u32)>,
}

/// A tree of members as one ES module.
#[derive(Debug)]
pub struct Combined {
    pub code: String,
    /// One per member, in the order they appear in `code` (the root last).
    pub segments: Vec<Segment>,
}

/// Every name a module declares (in any scope) or reads as a global.
fn scoping_names(scoping: &oxc::semantic::Scoping) -> HashSet<String> {
    let globals = scoping.root_unresolved_references().keys();
    scoping
        .symbol_names()
        .map(str::to_string)
        .chain(globals.map(|k| k.to_string()))
        .collect()
}

/// Name a fresh binding, unused by every member: `base$N`, or with
/// `short` the next short name (`a`, `b`, …, `aa`, …) that no member uses.
struct Names {
    used: HashSet<String>,
    short: bool,
    next: usize,
}

/// Words a binding cannot be named, and names the lowering adds.
const RESERVED: &[&str] = &[
    "do",
    "if",
    "in",
    "for",
    "let",
    "new",
    "try",
    "var",
    "case",
    "else",
    "enum",
    "eval",
    "null",
    "this",
    "true",
    "void",
    "with",
    "await",
    "break",
    "catch",
    "class",
    "const",
    "false",
    "super",
    "throw",
    "while",
    "yield",
    "delete",
    "export",
    "import",
    "public",
    "return",
    "static",
    "switch",
    "typeof",
    "default",
    "extends",
    "finally",
    "package",
    "private",
    "continue",
    "debugger",
    "function",
    "arguments",
    "interface",
    "protected",
    "implements",
    "instanceof",
    "NaN",
    "Infinity",
    "undefined",
    "module",
    "exports",
    "require",
    "async",
    "of",
    "get",
    "set",
];

/// The `n`th short identifier: one of 54 leading characters, then 64.
fn short_name(mut n: usize) -> String {
    const HEAD: &[u8] = b"abcdefghijklmnopqrstuvwxyzABCDEFGHIJKLMNOPQRSTUVWXYZ_$";
    const TAIL: &[u8] = b"abcdefghijklmnopqrstuvwxyzABCDEFGHIJKLMNOPQRSTUVWXYZ_$0123456789";
    let mut s = vec![HEAD[n % HEAD.len()]];
    n /= HEAD.len();
    while n > 0 {
        n -= 1;
        s.push(TAIL[n % TAIL.len()]);
        n /= TAIL.len();
    }
    String::from_utf8(s).expect("ascii")
}

impl Names {
    fn fresh(&mut self, base: &str) -> String {
        if self.short {
            loop {
                let c = short_name(self.next);
                self.next += 1;
                if !c.starts_with("__pp")
                    && !RESERVED.contains(&c.as_str())
                    && self.used.insert(c.clone())
                {
                    return c;
                }
            }
        }
        let base = base.trim_end_matches(|c: char| c.is_ascii_digit() || c == '$');
        let base = if base.is_empty() { "_" } else { base };
        let mut n = 1usize;
        loop {
            let c = format!("{base}${n}");
            if self.used.insert(c.clone()) {
                return c;
            }
            n += 1;
        }
    }
}

fn is_ident(s: &str) -> bool {
    let mut chars = s.chars();
    chars
        .next()
        .is_some_and(|c| c == '_' || c == '$' || c.is_alphabetic())
        && chars.all(|c| c == '_' || c == '$' || c.is_alphanumeric())
}

/// An export or import name as it must be written in a declaration.
fn name_text(name: &str) -> String {
    if is_ident(name) {
        name.to_string()
    } else {
        serde_json::to_string(name).unwrap_or_default()
    }
}

fn mod_name(n: &ModuleExportName) -> String {
    match n {
        ModuleExportName::IdentifierName(n) => n.name.to_string(),
        ModuleExportName::IdentifierReference(n) => n.name.to_string(),
        ModuleExportName::StringLiteral(l) => l.value.to_string(),
    }
}

fn spec_literal(res: &SpecResolution) -> String {
    serde_json::to_string(&encode_spec(res)).unwrap_or_default()
}

/// Starts of identifiers written as shorthand properties (`{x}` in an
/// object literal, a destructuring pattern, or an assignment target): a
/// rename there must keep the property name (`{x: x$1}`).
#[derive(Default)]
struct Shorthands {
    starts: HashSet<u32>,
}

impl<'a> Visit<'a> for Shorthands {
    fn visit_object_property(&mut self, it: &ObjectProperty<'a>) {
        if it.shorthand {
            self.starts.insert(it.value.span().start);
        }
        oxc::ast_visit::walk::walk_object_property(self, it);
    }
    fn visit_binding_property(&mut self, it: &BindingProperty<'a>) {
        if it.shorthand {
            let id = match &it.value {
                BindingPattern::BindingIdentifier(id) => Some(id.span),
                BindingPattern::AssignmentPattern(p) => match &p.left {
                    BindingPattern::BindingIdentifier(id) => Some(id.span),
                    _ => None,
                },
                _ => None,
            };
            if let Some(s) = id {
                self.starts.insert(s.start);
            }
        }
        oxc::ast_visit::walk::walk_binding_property(self, it);
    }
    fn visit_assignment_target_property_identifier(
        &mut self,
        it: &AssignmentTargetPropertyIdentifier<'a>,
    ) {
        self.starts.insert(it.binding.span.start);
        oxc::ast_visit::walk::walk_assignment_target_property_identifier(self, it);
    }
}

struct Ctx<'r, 'm> {
    members: &'m [Member<'m>],
    resolve: &'r mut dyn FnMut(usize, &str) -> SpecResolution,
    names: Names,
    /// Export name → combined binding name, per expanded member. An empty
    /// name marks an export whose declaration was dropped as dead.
    exports: Vec<Option<HashMap<String, String>>>,
    out: String,
    segments: Vec<Segment>,
    /// Names the root declares at top level: a folded member must not
    /// read a global of the same name.
    root_names: HashSet<String>,
    /// Imports of modules that stay records, by encoded specifier: what
    /// folded members already bound (reused by later members, so a record
    /// many members import is read once) and whether any import of it was
    /// written.
    imported: HashMap<String, Imported>,
}

#[derive(Default)]
struct Imported {
    written: bool,
    default: Option<String>,
    ns: Option<String>,
    named: HashMap<String, String>,
}

/// Fold the tree rooted at `root` into one ES module. `resolve(member,
/// spec)` resolves a specifier of a member that is not folded. An error
/// means the tree cannot be hoisted; the caller emits plain records.
pub fn combine(
    members: &[Member<'_>],
    root: usize,
    short_names: bool,
    resolve: &mut dyn FnMut(usize, &str) -> SpecResolution,
) -> Result<Combined, String> {
    let used = members.iter().flat_map(|m| &m.names).cloned().collect();
    let root_names = {
        let allocator = Allocator::default();
        let ret = Parser::new(&allocator, members[root].code, SourceType::mjs()).parse();
        let semantic = oxc::semantic::SemanticBuilder::new()
            .build(&ret.program)
            .semantic;
        let scoping = semantic.scoping();
        scoping
            .get_bindings(scoping.root_scope_id())
            .keys()
            .map(|k| k.to_string())
            .collect()
    };
    let mut ctx = Ctx {
        members,
        resolve,
        names: Names {
            used,
            short: short_names,
            next: 0,
        },
        exports: vec![None; members.len()],
        out: String::new(),
        segments: Vec::new(),
        root_names,
        imported: HashMap::new(),
    };
    let mut visiting = vec![false; members.len()];
    expand(&mut ctx, root, true, &mut visiting, 0)?;
    Ok(Combined {
        code: ctx.out,
        segments: ctx.segments,
    })
}

/// Applied edits as `(start, end, new_len)`, ascending.
type Shifts = Vec<(u32, u32, u32)>;

struct EditBuf {
    edits: Vec<(u32, u32, String)>,
}

impl EditBuf {
    fn push(&mut self, s: u32, e: u32, t: impl Into<String>) {
        self.edits.push((s, e, t.into()));
    }
    fn apply(mut self, code: &str) -> Result<(String, Shifts), String> {
        self.edits.sort_by_key(|(s, e, _)| (*s, *e));
        let mut out = String::with_capacity(code.len());
        let mut at = 0usize;
        let mut shifts = Vec::with_capacity(self.edits.len());
        for (s, e, t) in self.edits {
            let (s, e) = (s as usize, e as usize);
            if s < at || e < s || e > code.len() {
                return Err("overlapping edits".into());
            }
            out.push_str(&code[at..s]);
            out.push_str(&t);
            shifts.push((s as u32, e as u32, t.len() as u32));
            at = e;
        }
        out.push_str(&code[at..]);
        Ok((out, shifts))
    }
}

/// How deep [`expand`] may recurse: one level per folded import, each
/// holding a parsed member. A deeper tree is refused (its modules stay
/// records) instead of overflowing the 64 MB stack the engine gives deep trees.
pub const MAX_TREE_DEPTH: usize = 512;

fn expand(
    ctx: &mut Ctx,
    idx: usize,
    is_root: bool,
    visiting: &mut [bool],
    depth: usize,
) -> Result<(), String> {
    if visiting[idx] {
        return Err("import cycle inside a hoisting tree".into());
    }
    if depth > MAX_TREE_DEPTH {
        return Err(format!(
            "hoisting tree deeper than {MAX_TREE_DEPTH} imports"
        ));
    }
    visiting[idx] = true;
    let member = &ctx.members[idx];
    let code = member.code;
    let allocator = Allocator::default();
    let ret = Parser::new(&allocator, code, SourceType::mjs()).parse();
    if ret.panicked || ret.diagnostics.has_errors() {
        return Err("member does not parse".into());
    }
    let program = &ret.program;
    let semantic = oxc::semantic::SemanticBuilder::new()
        .with_build_nodes(true)
        .build(program)
        .semantic;
    let scoping = semantic.scoping();
    let nodes = semantic.nodes();
    let root_scope = scoping.root_scope_id();

    if !is_root {
        for name in scoping.root_unresolved_references().keys() {
            if ctx.root_names.contains(name.as_str()) {
                return Err(format!(
                    "a folded module reads global `{name}`, which the root declares"
                ));
            }
        }
    }

    // Inert declarations only dead exports need are dropped.
    let dead: HashSet<usize> = match (&member.keep, is_root) {
        (Some(keep), false) => dead_statements(program, scoping, nodes, keep),
        _ => HashSet::new(),
    };
    let dead_span = |s: Span| {
        program
            .body
            .iter()
            .enumerate()
            .any(|(i, st)| dead.contains(&i) && st.span() == s)
    };

    // ── 1. Dependencies in ESM order: folded bodies and regenerated
    // import declarations, before this member's own code.
    let mut expanded_here: HashSet<usize> = HashSet::new();
    let mut ensure = |ctx: &mut Ctx, child: usize, visiting: &mut [bool]| -> Result<(), String> {
        if ctx.exports[child].is_none() && expanded_here.insert(child) {
            expand(ctx, child, false, visiting, depth + 1)?;
        }
        Ok(())
    };
    // Import binding symbol → combined name.
    let mut rename: HashMap<oxc::semantic::SymbolId, String> = HashMap::new();
    // Re-exports of this member: export name → combined name (folded
    // members only; the root keeps them as declarations).
    let mut exports: HashMap<String, String> = HashMap::new();
    let mut root_reexports: Vec<String> = Vec::new();
    let mut edits = EditBuf { edits: Vec::new() };
    // Statements replaced whole: references inside them are not renamed.
    let mut replaced: Vec<Span> = Vec::new();
    for (i, st) in program.body.iter().enumerate() {
        if dead.contains(&i) {
            replaced.push(st.span());
            edits.push(st.span().start, st.span().end, "");
        }
    }

    for stmt in &program.body {
        match stmt {
            Statement::ImportDeclaration(d) => {
                let spec = d.source.value.as_str();
                replaced.push(d.span);
                edits.push(d.span.start, d.span.end, "");
                let specs = d.specifiers.as_ref().map(|v| v.as_slice()).unwrap_or(&[]);
                if let Some(&child) = member.inline.get(spec) {
                    ensure(ctx, child, visiting)?;
                    let cx = ctx.exports[child].as_ref().ok_or("child not expanded")?;
                    for s in specs {
                        let (imported, local) = match s {
                            ImportDeclarationSpecifier::ImportSpecifier(i) => {
                                (mod_name(&i.imported), &i.local)
                            }
                            ImportDeclarationSpecifier::ImportDefaultSpecifier(i) => {
                                ("default".to_string(), &i.local)
                            }
                            ImportDeclarationSpecifier::ImportNamespaceSpecifier(_) => {
                                return Err("namespace import of a folded module".into());
                            }
                        };
                        let target = cx
                            .get(&imported)
                            .ok_or_else(|| format!("folded module has no export `{imported}`"))?;
                        let sym = local.symbol_id.get().ok_or("unbound import")?;
                        if target.is_empty() {
                            // A dropped export: only an unused import may bind it.
                            if !scoping.get_resolved_reference_ids(sym).is_empty() {
                                return Err(format!("dropped export `{imported}` is read"));
                            }
                            continue;
                        }
                        rename.insert(sym, target.clone());
                    }
                } else {
                    let res = (ctx.resolve)(idx, spec);
                    if is_pure(member, &res)
                        && specs.iter().all(|s| {
                            let local = match s {
                                ImportDeclarationSpecifier::ImportSpecifier(i) => &i.local,
                                ImportDeclarationSpecifier::ImportDefaultSpecifier(i) => &i.local,
                                ImportDeclarationSpecifier::ImportNamespaceSpecifier(i) => &i.local,
                            };
                            local.symbol_id.get().is_some_and(|sym| {
                                scoping.get_resolved_reference_ids(sym).is_empty()
                            })
                        })
                    {
                        // Nothing to run and nothing read: the import goes.
                        continue;
                    }
                    let lit = spec_literal(&res);
                    let mut default = None;
                    let mut ns = None;
                    let mut named = Vec::new();
                    let mut seen = std::mem::take(ctx.imported.entry(lit.clone()).or_default());
                    for s in specs {
                        let (local, key) = match s {
                            ImportDeclarationSpecifier::ImportSpecifier(i) => {
                                (&i.local, Some(mod_name(&i.imported)))
                            }
                            ImportDeclarationSpecifier::ImportDefaultSpecifier(i) => {
                                (&i.local, None)
                            }
                            ImportDeclarationSpecifier::ImportNamespaceSpecifier(i) => {
                                let sym = i.local.symbol_id.get().ok_or("unbound import")?;
                                let n = if is_root {
                                    i.local.name.to_string()
                                } else if let Some(n) = &seen.ns {
                                    rename.insert(sym, n.clone());
                                    continue;
                                } else {
                                    let n = ctx.names.fresh(&i.local.name);
                                    seen.ns = Some(n.clone());
                                    n
                                };
                                rename.insert(sym, n.clone());
                                ns = Some(n);
                                continue;
                            }
                        };
                        let sym = local.symbol_id.get().ok_or("unbound import")?;
                        let bound = match &key {
                            Some(k) => seen.named.get(k),
                            None => seen.default.as_ref(),
                        };
                        let n = if is_root {
                            local.name.to_string()
                        } else if let Some(n) = bound {
                            rename.insert(sym, n.clone());
                            continue;
                        } else {
                            let n = ctx.names.fresh(&local.name);
                            match &key {
                                Some(k) => {
                                    seen.named.insert(k.clone(), n.clone());
                                }
                                None => seen.default = Some(n.clone()),
                            }
                            n
                        };
                        rename.insert(sym, n.clone());
                        match key {
                            Some(k) => named.push(format!("{} as {n}", name_text(&k))),
                            None => default = Some(n),
                        }
                    }
                    let mut clause = Vec::new();
                    if let Some(d) = default {
                        clause.push(d);
                    }
                    if let Some(n) = ns {
                        clause.push(format!("* as {n}"));
                    }
                    if !named.is_empty() {
                        clause.push(format!("{{{}}}", named.join(",")));
                    }
                    if !clause.is_empty() {
                        // A subset of the original clause, so still valid.
                        ctx.out
                            .push_str(&format!("import {} from {lit};\n", clause.join(",")));
                    } else if !seen.written {
                        ctx.out.push_str(&format!("import {lit};\n"));
                    }
                    seen.written = true;
                    ctx.imported.insert(lit, seen);
                }
            }
            Statement::ExportNamedDeclaration(d) if d.source.is_some() => {
                let spec = d.source.as_ref().map(|s| s.value.as_str()).unwrap_or("");
                replaced.push(d.span);
                edits.push(d.span.start, d.span.end, "");
                if let Some(&child) = member.inline.get(spec) {
                    ensure(ctx, child, visiting)?;
                    let cx = ctx.exports[child].as_ref().ok_or("child not expanded")?;
                    for s in &d.specifiers {
                        let local = mod_name(&s.local);
                        let target = cx
                            .get(&local)
                            .ok_or_else(|| format!("folded module has no export `{local}`"))?
                            .clone();
                        let exported = mod_name(&s.exported);
                        if is_root {
                            if target.is_empty() {
                                return Err(format!("root re-exports dropped `{local}`"));
                            }
                            root_reexports.push(format!("{target} as {}", name_text(&exported)));
                        } else {
                            exports.insert(exported, target);
                        }
                    }
                } else {
                    let res = (ctx.resolve)(idx, spec);
                    if is_root {
                        let list: Vec<String> = d
                            .specifiers
                            .iter()
                            .map(|s| {
                                format!(
                                    "{} as {}",
                                    name_text(&mod_name(&s.local)),
                                    name_text(&mod_name(&s.exported))
                                )
                            })
                            .collect();
                        ctx.out.push_str(&format!(
                            "export {{{}}} from {};\n",
                            list.join(","),
                            spec_literal(&res)
                        ));
                    } else if is_pure(member, &res)
                        && let Some(keep) = &member.keep
                        && d.specifiers
                            .iter()
                            .all(|s| !keep.contains(&mod_name(&s.exported)))
                    {
                        // Re-exports no one reads, of a module with nothing
                        // to run: dropped like a dead export.
                        for s in &d.specifiers {
                            exports.insert(mod_name(&s.exported), String::new());
                        }
                    } else {
                        let mut list = Vec::new();
                        for s in &d.specifiers {
                            let local = mod_name(&s.local);
                            let n = ctx.names.fresh(if is_ident(&local) { &local } else { "_" });
                            list.push(format!("{} as {n}", name_text(&local)));
                            exports.insert(mod_name(&s.exported), n);
                        }
                        if list.is_empty() {
                            ctx.out
                                .push_str(&format!("import {};\n", spec_literal(&res)));
                        } else {
                            ctx.out.push_str(&format!(
                                "import {{{}}} from {};\n",
                                list.join(","),
                                spec_literal(&res)
                            ));
                        }
                    }
                }
            }
            Statement::ExportAllDeclaration(d) => {
                if !is_root {
                    return Err("`export *` in a folded module".into());
                }
                let spec = d.source.value.as_str();
                if member.inline.contains_key(spec) {
                    return Err("`export *` of a folded module".into());
                }
                let res = (ctx.resolve)(idx, spec);
                replaced.push(d.span);
                edits.push(d.span.start, d.span.end, "");
                match &d.exported {
                    Some(n) => ctx.out.push_str(&format!(
                        "export * as {} from {};\n",
                        name_text(&mod_name(n)),
                        spec_literal(&res)
                    )),
                    None => ctx
                        .out
                        .push_str(&format!("export * from {};\n", spec_literal(&res))),
                }
            }
            _ => {}
        }
    }

    // ── 2. This member's own top-level bindings.
    for (name, &sym) in scoping.get_bindings(root_scope) {
        if rename.contains_key(&sym) || scoping.symbol_flags(sym).is_import() {
            continue;
        }
        let span = scoping.symbol_span(sym);
        let gone = program
            .body
            .iter()
            .enumerate()
            .any(|(i, st)| dead.contains(&i) && st.span().contains_inclusive(span));
        if !is_root && !gone {
            rename.insert(sym, ctx.names.fresh(name));
        }
    }

    // ── 3. Export declarations of this member.
    for stmt in &program.body {
        if dead_span(stmt.span()) {
            // Importers see these exports as dropped.
            match stmt {
                Statement::ExportNamedDeclaration(d) => {
                    if let Some(decl) = &d.declaration {
                        let mut bound = Vec::new();
                        declared_names(decl, &mut bound);
                        for (name, _) in bound {
                            exports.insert(name, String::new());
                        }
                    }
                }
                Statement::ExportDefaultDeclaration(_) => {
                    exports.insert("default".into(), String::new());
                }
                _ => {}
            }
            continue;
        }
        match stmt {
            Statement::ExportNamedDeclaration(d) if d.source.is_none() => {
                if let Some(decl) = &d.declaration {
                    if !is_root {
                        edits.push(d.span.start, decl.span().start, "");
                        let mut bound = Vec::new();
                        declared_names(decl, &mut bound);
                        for (name, sym) in bound {
                            let n = rename.get(&sym).cloned().unwrap_or(name.clone());
                            exports.insert(name, n);
                        }
                    }
                    continue;
                }
                replaced.push(d.span);
                let mut list = Vec::new();
                for s in &d.specifiers {
                    let ModuleExportName::IdentifierReference(r) = &s.local else {
                        return Err("export of a string-named local".into());
                    };
                    let sym = r
                        .reference_id
                        .get()
                        .and_then(|rid| scoping.get_reference(rid).symbol_id());
                    let target = match sym.and_then(|sym| rename.get(&sym).cloned()) {
                        Some(n) => n,
                        // A folded member's binding that was dropped as dead.
                        None if !is_root && sym.is_some() => String::new(),
                        None => r.name.to_string(),
                    };
                    let exported = mod_name(&s.exported);
                    if is_root {
                        list.push(format!("{target} as {}", name_text(&exported)));
                    } else {
                        exports.insert(exported, target);
                    }
                }
                let text = if is_root && !list.is_empty() {
                    format!("export {{{}}};", list.join(","))
                } else {
                    String::new()
                };
                edits.push(d.span.start, d.span.end, text);
            }
            Statement::ExportDefaultDeclaration(d) if !is_root => {
                let named = match &d.declaration {
                    ExportDefaultDeclarationKind::FunctionDeclaration(f) => f.id.as_ref(),
                    ExportDefaultDeclarationKind::ClassDeclaration(c) => c.id.as_ref(),
                    _ => None,
                };
                let decl_start = d.declaration.span().start;
                if let Some(id) = named {
                    let sym = id.symbol_id.get().ok_or("unbound default export")?;
                    let n = rename.get(&sym).cloned().ok_or("unrenamed default")?;
                    edits.push(d.span.start, decl_start, "");
                    exports.insert("default".into(), n);
                } else {
                    let n = ctx.names.fresh("_default");
                    edits.push(d.span.start, decl_start, format!("var {n}="));
                    if matches!(
                        d.declaration,
                        ExportDefaultDeclarationKind::FunctionDeclaration(_)
                            | ExportDefaultDeclarationKind::ClassDeclaration(_)
                    ) {
                        edits.push(d.span.end, d.span.end, ";");
                    }
                    exports.insert("default".into(), n);
                }
            }
            _ => {}
        }
    }
    if is_root && !root_reexports.is_empty() {
        let at = code.len() as u32;
        edits.push(
            at,
            at,
            format!("\nexport {{{}}};", root_reexports.join(",")),
        );
    }
    if !is_root {
        for d in &program.directives {
            edits.push(d.span.start, d.span.end, "");
        }
        if let Some(h) = &program.hashbang {
            edits.push(h.span.start, h.span.end, "");
        }
    }

    // ── 4. Rename declarations and references.
    let mut shorthand = Shorthands::default();
    shorthand.visit_program(program);
    let inside_replaced = |s: Span| {
        replaced
            .iter()
            .any(|r| r.start <= s.start && s.end <= r.end)
    };
    for (&sym, new) in &rename {
        let old = scoping.symbol_name(sym);
        if old == new {
            continue;
        }
        let mut spans = vec![scoping.symbol_span(sym)];
        spans.extend(scoping.symbol_redeclarations(sym).iter().map(|r| r.span));
        for &rid in scoping.get_resolved_reference_ids(sym) {
            let node_id = scoping.get_reference(rid).node_id();
            if let AstKind::IdentifierReference(ident) = nodes.kind(node_id) {
                spans.push(ident.span);
            }
        }
        for span in spans {
            if inside_replaced(span) {
                continue;
            }
            let text = if shorthand.starts.contains(&span.start) {
                format!("{old}:{new}")
            } else {
                new.clone()
            };
            edits.push(span.start, span.end, text);
        }
    }

    let (text, shifts) = edits.apply(code)?;
    if !ctx.out.is_empty() && !ctx.out.ends_with('\n') {
        ctx.out.push('\n');
    }
    let start = ctx.out.len() as u32;
    ctx.out.push_str(&text);
    let end = ctx.out.len() as u32;
    ctx.out.push('\n');
    ctx.segments.push(Segment {
        member: idx,
        start,
        end,
        shifts,
    });
    ctx.exports[idx] = Some(exports);
    visiting[idx] = false;
    Ok(())
}

/// Source-map sections for a lowered combined module: one per member
/// with a map, as `(line in lowered.body, map)`. `maps[i]` is member `i`'s
/// map and the code it describes. A member whose code does not start a
/// line of the output (it always does, unless a plugin moved it) gets no
/// section.
pub fn segment_maps(
    combined: &Combined,
    lowered: &crate::bundle::Lowered,
    maps: &[Option<(String, &str)>],
) -> Vec<(usize, String)> {
    use rayon::prelude::*;
    let body = &lowered.body;
    // Edits ascend and do not overlap: sums of the length changes before
    // each one give the output offset of a combined-code offset
    // (insertions at it included).
    let mut moved = Vec::with_capacity(lowered.shifts.len() + 1);
    moved.push(0i64);
    for &(s, e, len) in &lowered.shifts {
        moved.push(moved[moved.len() - 1] + len as i64 - (e - s) as i64);
    }
    let translate = |o: u32| -> usize {
        let n = lowered.shifts.partition_point(|&(_, e, _)| e <= o);
        (o as i64 + moved[n]) as usize
    };
    let mut lines = vec![0usize];
    lines.extend(body.match_indices('\n').map(|(i, _)| i + 1));
    combined
        .segments
        .par_iter()
        .filter_map(|seg| {
            let (map, code) = maps.get(seg.member)?.as_ref()?;
            let seg_text = &combined.code[seg.start as usize..seg.end as usize];
            let renamed = crate::bundle::Lowered {
                body: seg_text.to_string(),
                is_esm: true,
                lowered: true,
                has_top_level_await: false,
                shifts: seg.shifts.clone(),
            };
            let m1 = crate::bundle::remap_source_map(map, code, &renamed)?;
            let (os, oe) = (translate(seg.start), translate(seg.end));
            if oe < os
                || oe > body.len()
                || !body.is_char_boundary(os)
                || !body.is_char_boundary(oe)
            {
                return None;
            }
            // Only a segment at the start of a line has a section.
            let line = lines.binary_search(&os).ok()?;
            let from = lowered.shifts.partition_point(|&(s, _, _)| s < seg.start);
            let rel: Vec<(u32, u32, u32)> = lowered.shifts[from..]
                .iter()
                .take_while(|&&(s, _, _)| s <= seg.end)
                .filter(|&&(s, e, _)| e <= seg.end && !(s == e && s == seg.start))
                .map(|&(s, e, len)| (s - seg.start, e - seg.start, len))
                .collect();
            let lowered_seg = crate::bundle::Lowered {
                body: body[os..oe].to_string(),
                is_esm: true,
                lowered: true,
                has_top_level_await: false,
                shifts: rel,
            };
            let m2 = crate::bundle::remap_source_map(&m1, seg_text, &lowered_seg)?;
            Some((line, m2))
        })
        .collect()
}

/// Top-level statements of a folded member that only dead exports need:
/// inert declarations (see [`inert_stmt`]) that no kept export and no
/// statement that stays references, to a fixed point. Imports and
/// re-exports are never in it ([`combine`] rewrites those itself).
fn dead_statements(
    program: &Program,
    scoping: &oxc::semantic::Scoping,
    nodes: &oxc::semantic::AstNodes,
    keep: &HashSet<String>,
) -> HashSet<usize> {
    use oxc::semantic::SymbolId;
    let body = &program.body;
    let stmt_at = |pos: u32| -> Option<usize> {
        let i = body.partition_point(|st| st.span().start <= pos);
        let i = i.checked_sub(1)?;
        (pos < body[i].span().end).then_some(i)
    };
    // Per statement: removable, and the export names it declares.
    let mut removable = vec![false; body.len()];
    let mut neutral = vec![false; body.len()];
    // Export name → symbols (or the statement of an anonymous default).
    let mut export_syms: HashMap<String, Vec<SymbolId>> = HashMap::new();
    let mut export_stmt: HashMap<String, usize> = HashMap::new();
    for (i, st) in body.iter().enumerate() {
        match st {
            Statement::ImportDeclaration(_) | Statement::ExportAllDeclaration(_) => {
                neutral[i] = true;
            }
            Statement::ExportNamedDeclaration(d) => match &d.declaration {
                Some(decl) if d.source.is_none() => {
                    removable[i] = inert_decl(decl);
                    let mut bound = Vec::new();
                    declared_names(decl, &mut bound);
                    for (n, sym) in bound {
                        export_syms.entry(n).or_default().push(sym);
                    }
                }
                _ => {
                    neutral[i] = true;
                    if d.source.is_none() {
                        for sp in &d.specifiers {
                            if let ModuleExportName::IdentifierReference(r) = &sp.local
                                && let Some(sym) = r
                                    .reference_id
                                    .get()
                                    .and_then(|rid| scoping.get_reference(rid).symbol_id())
                            {
                                export_syms
                                    .entry(mod_name(&sp.exported))
                                    .or_default()
                                    .push(sym);
                            }
                        }
                    }
                }
            },
            Statement::ExportDefaultDeclaration(d) => {
                removable[i] = inert_stmt(st);
                let id = match &d.declaration {
                    ExportDefaultDeclarationKind::FunctionDeclaration(f) => f.id.as_ref(),
                    ExportDefaultDeclarationKind::ClassDeclaration(c) => c.id.as_ref(),
                    _ => None,
                };
                match id.and_then(|id| id.symbol_id.get()) {
                    Some(sym) => export_syms.entry("default".into()).or_default().push(sym),
                    None => {
                        export_stmt.insert("default".into(), i);
                    }
                }
            }
            Statement::FunctionDeclaration(_)
            | Statement::ClassDeclaration(_)
            | Statement::VariableDeclaration(_) => removable[i] = inert_stmt(st),
            _ => {}
        }
    }
    // Statements that declare each top-level symbol, and the top-level
    // symbols each statement references.
    let mut decl_stmts: HashMap<SymbolId, Vec<usize>> = HashMap::new();
    let mut refs: Vec<Vec<SymbolId>> = vec![Vec::new(); body.len()];
    for (_, &sym) in scoping.get_bindings(scoping.root_scope_id()) {
        let mut spans = vec![scoping.symbol_span(sym)];
        spans.extend(scoping.symbol_redeclarations(sym).iter().map(|r| r.span));
        for sp in spans {
            if let Some(i) = stmt_at(sp.start) {
                decl_stmts.entry(sym).or_default().push(i);
            }
        }
        for &rid in scoping.get_resolved_reference_ids(sym) {
            let span = nodes.get_node(scoping.get_reference(rid).node_id()).span();
            if let Some(i) = stmt_at(span.start) {
                refs[i].push(sym);
            }
        }
    }
    let mut live = vec![false; body.len()];
    let mut live_syms: HashSet<SymbolId> = HashSet::new();
    let mut work: Vec<usize> = Vec::new();
    for i in 0..body.len() {
        if !removable[i] && !neutral[i] {
            live[i] = true;
            work.push(i);
        }
    }
    let mut syms: Vec<SymbolId> = Vec::new();
    for name in keep {
        if let Some(v) = export_syms.get(name) {
            syms.extend(v);
        }
        if let Some(&i) = export_stmt.get(name)
            && !live[i]
        {
            live[i] = true;
            work.push(i);
        }
    }
    loop {
        for sym in syms.drain(..) {
            if live_syms.insert(sym) {
                for &i in decl_stmts.get(&sym).map(Vec::as_slice).unwrap_or(&[]) {
                    if !live[i] {
                        live[i] = true;
                        work.push(i);
                    }
                }
            }
        }
        let Some(i) = work.pop() else { break };
        if !neutral[i] {
            syms.extend(refs[i].iter().copied());
        }
    }
    (0..body.len())
        .filter(|&i| removable[i] && !live[i])
        .collect()
}

/// Names (and symbols) a declaration binds.
fn declared_names(decl: &Declaration, out: &mut Vec<(String, oxc::semantic::SymbolId)>) {
    fn pat(p: &BindingPattern, out: &mut Vec<(String, oxc::semantic::SymbolId)>) {
        match p {
            BindingPattern::BindingIdentifier(id) => {
                if let Some(s) = id.symbol_id.get() {
                    out.push((id.name.to_string(), s));
                }
            }
            BindingPattern::ObjectPattern(o) => {
                for prop in &o.properties {
                    pat(&prop.value, out);
                }
                if let Some(r) = &o.rest {
                    pat(&r.argument, out);
                }
            }
            BindingPattern::ArrayPattern(a) => {
                for el in a.elements.iter().flatten() {
                    pat(el, out);
                }
                if let Some(r) = &a.rest {
                    pat(&r.argument, out);
                }
            }
            BindingPattern::AssignmentPattern(a) => pat(&a.left, out),
        }
    }
    match decl {
        Declaration::VariableDeclaration(v) => {
            for d in &v.declarations {
                pat(&d.id, out);
            }
        }
        Declaration::FunctionDeclaration(f) => {
            if let Some(id) = &f.id
                && let Some(s) = id.symbol_id.get()
            {
                out.push((id.name.to_string(), s));
            }
        }
        Declaration::ClassDeclaration(c) => {
            if let Some(id) = &c.id
                && let Some(s) = id.symbol_id.get()
            {
                out.push((id.name.to_string(), s));
            }
        }
        _ => {}
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn run(mods: &[(&str, &[(&str, usize)])], root: usize) -> Result<Combined, String> {
        let members: Vec<Member> = mods
            .iter()
            .map(|(code, inline)| Member {
                code,
                inline: inline.iter().map(|(s, i)| (s.to_string(), *i)).collect(),
                keep: None,
                pure: Default::default(),
                names: analyze(code).names,
            })
            .collect();
        combine(&members, root, false, &mut |_, s| {
            SpecResolution::Module(format!("key:{s}"))
        })
    }

    #[test]
    fn spec_round_trip() {
        let m = SpecResolution::Module("src/a.js".into());
        assert_eq!(decode_spec(&encode_spec(&m)), Some(m));
        let x = SpecResolution::External("react".into());
        assert_eq!(decode_spec(&encode_spec(&x)), Some(x));
        assert_eq!(decode_spec("./a.js"), None);
    }

    #[test]
    fn analyze_reports_blockers_and_pins() {
        assert!(analyze("export const a = 1;").blocker.is_none());
        assert!(analyze("export * from './x';").blocker.is_some());
        assert!(analyze("await 1; export {}").blocker.is_some());
        assert!(analyze("export const a = this;").blocker.is_some());
        assert!(
            analyze("export const f = function () { return this };")
                .blocker
                .is_none()
        );
        assert!(analyze("module.exports = 1").blocker.is_some());
        assert!(analyze("export const x = import('./y')").blocker.is_some());
        let f = analyze("import * as ns from './n'; import d from './d'; export {e} from './e';");
        assert_eq!(f.static_specs, ["./n", "./d", "./e"]);
        assert!(f.pinned.contains("./n") && !f.pinned.contains("./d"));
        assert!(
            analyze("export const a = 1, f = () => g(); export class C { static k = 'x'; m() {} }")
                .inert
        );
        assert!(!analyze("export const a = window.x;").inert);
        assert!(!analyze("console.log(1); export {}").inert);
        assert!(!analyze("export class C extends Base {}").inert);
        // `await` inside an async arrow is not top-level.
        assert!(
            analyze("export const f = async () => { await 1 };")
                .blocker
                .is_none()
        );
    }

    #[test]
    fn folds_a_child_and_renames_its_bindings() {
        let c = run(
            &[
                (
                    "import { add, VALUE as v } from './m';\nexport const out = add(v, 1);\n",
                    &[("./m", 1)],
                ),
                (
                    "const helper = 2;\nexport function add(a, b) { return a + b + helper; }\nexport const VALUE = 40;\n",
                    &[],
                ),
            ],
            0,
        )
        .unwrap();
        assert!(
            c.code
                .contains("function add$1(a, b) { return a + b + helper$1; }"),
            "{}",
            c.code
        );
        assert!(c.code.contains("const VALUE$1 = 40;"), "{}", c.code);
        assert!(
            c.code.contains("export const out = add$1(VALUE$1, 1);"),
            "{}",
            c.code
        );
        assert!(!c.code.contains("import"), "{}", c.code);
        assert_eq!(c.segments.len(), 2);
        assert_eq!(c.segments[1].member, 0);
    }

    #[test]
    fn keeps_record_imports_in_esm_order_with_encoded_specifiers() {
        let c = run(
            &[
                (
                    "import a from './a';\nimport './m';\nexport default a;\n",
                    &[("./m", 1)],
                ),
                ("import { b as c } from './b';\nconsole.log(c);\n", &[]),
            ],
            0,
        )
        .unwrap();
        let ia = c.code.find("key:./a").unwrap();
        let ib = c.code.find("key:./b").unwrap();
        let body = c.code.find("console.log").unwrap();
        assert!(ia < ib && ib < body, "{}", c.code);
        assert!(
            c.code
                .contains("import {b as c$1} from \"\\u0000pp:key:./b\";"),
            "{}",
            c.code
        );
        assert!(c.code.contains("console.log(c$1);"), "{}", c.code);
    }

    #[test]
    fn shorthand_properties_keep_their_names() {
        let c = run(
            &[
                (
                    "import { x } from './m';\nexport const o = { x };\n",
                    &[("./m", 1)],
                ),
                (
                    "export let x = 1;\nconst { x: y, z } = { x, z: 2 };\nexport { z };\n",
                    &[],
                ),
            ],
            0,
        )
        .unwrap();
        assert!(c.code.contains("export const o = { x:x$1 };"), "{}", c.code);
        assert!(c.code.contains("{ x:x$1, z: 2 }"), "{}", c.code);
        assert!(c.code.contains("const { x: y$1, z:z$1 }"), "{}", c.code);
    }

    #[test]
    fn default_exports_and_reexports() {
        let c = run(
            &[
                (
                    "import D, { k } from './m';\nexport { k as kk } from './m';\nexport default D(k);\n",
                    &[("./m", 1)],
                ),
                ("export default function () { return 1 }\nexport { j as k } from './n';\n", &[("./n", 2)]),
                ("export const j = 5;\n", &[]),
            ],
            0,
        )
        .unwrap();
        assert!(
            c.code.contains("var _default$1=function () { return 1 };"),
            "{}",
            c.code
        );
        assert!(c.code.contains("const j$1 = 5;"), "{}", c.code);
        assert!(
            c.code.contains("export default _default$1(j$1);"),
            "{}",
            c.code
        );
        assert!(c.code.contains("export {j$1 as kk};"), "{}", c.code);
    }

    #[test]
    fn refuses_a_global_the_root_shadows() {
        let e = run(
            &[
                (
                    "import './m';\nconst document = 1;\nexport { document };\n",
                    &[("./m", 1)],
                ),
                ("document.title = 'x';\n", &[]),
            ],
            0,
        );
        assert!(e.is_err());
    }

    #[test]
    fn refuses_missing_exports_and_cycles() {
        assert!(
            run(
                &[
                    ("import { nope } from './m';\nnope;", &[("./m", 1)]),
                    ("export const a = 1;", &[])
                ],
                0
            )
            .is_err()
        );
        assert!(
            run(
                &[
                    ("import './m';", &[("./m", 1)]),
                    ("import './r';", &[("./r", 0)])
                ],
                0
            )
            .is_err()
        );
    }

    #[test]
    fn class_self_references_follow_the_rename() {
        let c = run(
            &[
                (
                    "import { A } from './m';\nexport const a = A.make();\n",
                    &[("./m", 1)],
                ),
                (
                    "export class A { static make() { return new A(); } }\n",
                    &[],
                ),
            ],
            0,
        )
        .unwrap();
        assert!(
            c.code
                .contains("class A$1 { static make() { return new A$1(); } }"),
            "{}",
            c.code
        );
    }

    /// One test member: its code, folded specifiers, and kept exports.
    type TestMember<'a> = (&'a str, &'a [(&'a str, usize)], Option<&'a [&'a str]>);

    /// Members as `(code, inline, keep)`; `short` gives short names.
    fn run_keep(mods: &[TestMember<'_>], short: bool) -> Result<Combined, String> {
        let members: Vec<Member> = mods
            .iter()
            .map(|(code, inline, keep)| Member {
                code,
                inline: inline.iter().map(|(s, i)| (s.to_string(), *i)).collect(),
                keep: keep.map(|k| k.iter().map(|s| s.to_string()).collect()),
                pure: std::sync::Arc::new(["./pure".to_string()].into_iter().collect()),
                names: analyze(code).names,
            })
            .collect();
        combine(&members, 0, short, &mut |_, s| {
            if s == "./pure" {
                SpecResolution::Module(s.to_string())
            } else {
                SpecResolution::External(s.to_string())
            }
        })
    }

    #[test]
    fn dead_exports_of_folded_members_are_dropped() {
        let c = run_keep(
            &[
                ("import { used } from './b';\nconsole.log(used());", &[("./b", 1)], None),
                (
                    "export function used() { return keepMe(); }\nfunction keepMe() { return 1; }\nexport function dead() { return 2; }\nexport const K = 3;\nexport default class {}\nconsole.log('side effect stays');",
                    &[],
                    Some(&["used"]),
                ),
            ],
            false,
        )
        .unwrap();
        assert!(c.code.contains("function used$1()"), "{}", c.code);
        assert!(c.code.contains("function keepMe$1()"), "{}", c.code);
        assert!(!c.code.contains("dead"), "{}", c.code);
        assert!(!c.code.contains("K$1"), "{}", c.code);
        assert!(!c.code.contains("class"), "{}", c.code);
        assert!(c.code.contains("side effect stays"), "{}", c.code);
    }

    #[test]
    fn a_dead_export_that_live_code_reads_stays() {
        let c = run_keep(
            &[
                ("import { used } from './b';\nused();", &[("./b", 1)], None),
                (
                    "export function dead() { return 2; }\nexport const used = () => dead();",
                    &[],
                    Some(&["used"]),
                ),
            ],
            false,
        )
        .unwrap();
        assert!(c.code.contains("function dead$1()"), "{}", c.code);
    }

    #[test]
    fn barrels_re_export_past_dropped_exports() {
        let c = run_keep(
            &[
                (
                    "import { x } from './barrel';\nconsole.log(x);",
                    &[("./barrel", 1)],
                    None,
                ),
                ("export { x, y } from './c';", &[("./c", 2)], Some(&["x"])),
                (
                    "export const x = 1;\nexport const y = 2;",
                    &[],
                    Some(&["x"]),
                ),
            ],
            false,
        )
        .unwrap();
        assert!(c.code.contains("const x$1 = 1;"), "{}", c.code);
        assert!(!c.code.contains("= 2"), "{}", c.code);
        assert!(c.code.contains("console.log(x$1);"), "{}", c.code);
        // A dropped export that is read refuses the tree.
        assert!(
            run_keep(
                &[
                    (
                        "import { y } from './c';\nconsole.log(y);",
                        &[("./c", 1)],
                        None
                    ),
                    ("export const y = 2;", &[], Some(&[])),
                ],
                false,
            )
            .is_err()
        );
    }

    #[test]
    fn short_names_avoid_every_name_a_member_uses() {
        let c = run_keep(
            &[
                (
                    "import { f } from './b';\nconst a = 1;\nf(a);",
                    &[("./b", 1)],
                    None,
                ),
                (
                    "export function f(b) { return c + b; }\nexport const g = 1;",
                    &[],
                    None,
                ),
            ],
            true,
        )
        .unwrap();
        // `a` (root), `b` (a parameter) and `c` (a global) are taken.
        assert!(
            c.code.contains("function d(b) { return c + b; }"),
            "{}",
            c.code
        );
        assert!(c.code.contains("const e = 1;"), "{}", c.code);
        assert!(c.code.contains("d(a);"), "{}", c.code);
        assert_eq!(short_name(0), "a");
        assert_eq!(short_name(53), "$");
        assert_eq!(short_name(54), "aa");
    }

    #[test]
    fn a_module_several_members_share_runs_once_at_its_first_import() {
        let c = run(
            &[
                (
                    "import { one } from './one';\nimport { two } from './two';\nconsole.log(one, two);",
                    &[("./one", 1), ("./two", 2)],
                ),
                ("import { s } from './shared';\nexport const one = s + 1;", &[("./shared", 3)]),
                ("import { s } from './shared';\nexport const two = s + 2;", &[("./shared", 3)]),
                ("console.log('shared');\nexport const s = 10;", &[]),
            ],
            0,
        )
        .unwrap();
        assert_eq!(
            c.code.matches("console.log('shared')").count(),
            1,
            "{}",
            c.code
        );
        let shared = c.code.find("console.log('shared')").unwrap();
        assert!(shared < c.code.find("one$1 =").unwrap(), "{}", c.code);
        assert!(c.code.contains("const two$1 = s$1 + 2;"), "{}", c.code);
    }

    #[test]
    fn records_several_members_import_are_imported_once() {
        let c = run(
            &[
                (
                    "import { a } from './a';\nimport { b } from './b';\nimport 'react';\nconsole.log(a, b);",
                    &[("./a", 1), ("./b", 2)],
                ),
                ("import { useState } from 'react';\nexport const a = useState;", &[]),
                (
                    "import { useState as us, useMemo } from 'react';\nexport const b = [us, useMemo];",
                    &[],
                ),
            ],
            0,
        )
        .unwrap();
        assert_eq!(c.code.matches("{useState as").count(), 1, "{}", c.code);
        assert!(c.code.contains("{useMemo as useMemo$1}"), "{}", c.code);
        assert!(
            c.code.contains("const b$1 = [useState$1, useMemo$1];"),
            "{}",
            c.code
        );
        // The root's own side-effect import is written once as well.
        assert_eq!(c.code.matches("key:react").count(), 2, "{}", c.code);
    }

    #[test]
    fn unread_imports_of_tree_shaken_stubs_are_dropped() {
        // `./pure` is a stub: nothing to run, no export read. The barrel's
        // re-export of it and the root's unread import of it go; a read
        // binding keeps its import.
        let c = run_keep(
            &[
                (
                    "import { live } from './lib';\nimport { unread } from './pure';\nimport './pure';\nconsole.log(live);",
                    &[("./lib", 1)],
                    None,
                ),
                (
                    "export { heavy } from './pure';\nexport const live = 1;",
                    &[],
                    Some(&["live"]),
                ),
            ],
            false,
        )
        .unwrap();
        assert!(!c.code.contains("pure"), "{}", c.code);
        let c = run_keep(
            &[(
                "import { read } from './pure';\nconsole.log(read);",
                &[],
                None,
            )],
            false,
        )
        .unwrap();
        assert!(c.code.contains("pure"), "{}", c.code);
    }
}
