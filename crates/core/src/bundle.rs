//! Production bundling: lowers transformed ESM modules into wrapped
//! CommonJS-style module records that execute under the embedded
//! `__pp` runtime (webpack-style). Within a chunk, `crate::hoist` first
//! folds ES modules into one record where it can (scope hoisting).
//!
//! Pipeline per module:
//!   1. Re-parse the already-transformed code with Oxc — positions in the
//!      generated text are what we splice against, so a second parse is the
//!      only reliable way to get spans for the *output* (not the source).
//!   2. Top-level `import`/`export` declarations become `__pp.req(...)` calls
//!      and live-binding getters on `exports`.
//!   3. Anywhere in the tree: `import()` becomes a chunk-aware `__pp.dyn` /
//!      same-chunk promise, `require("x")` string args are rewritten to module
//!      keys, and `import.meta` becomes a plain object.
//!   4. The lowered body is wrapped in `__pp.def("<key>", fn)`.
//!
//! Resolution is injected as a callback so this module stays pure: the caller
//! (engine emit) maps specifier → module key / external.

use oxc::allocator::Allocator;
use oxc::ast::ast::*;
use oxc::ast_visit::Visit;
use oxc::parser::{Parser, ParserReturn};
use oxc::span::{GetSpan, SourceType, Span};

/// How a specifier was resolved at bundle time.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SpecResolution {
    /// Rewritten to a bundle-internal module key.
    Module(String),
    /// Kept verbatim — external module or unresolvable specifier. The runtime
    /// falls back to a native `require` (Node) or throws.
    External(String),
}

/// Result of lowering one module's transformed code.
pub struct Lowered {
    /// The lowered module body — goes inside the `__pp.def` wrapper.
    pub body: String,
    /// True when any ESM module syntax was lowered (drives `__esModule`).
    pub is_esm: bool,
    /// False when the code could not be parsed and was passed through
    /// unchanged (treated as CommonJS — `require`/`module.exports` still work
    /// inside the wrapper).
    pub lowered: bool,
    /// True when the module body has a top-level `await` (including
    /// `for await (... of ...)`) — a source module with top-level await
    /// (`const x = await import(...)`, `await fetch(...)`, etc.) is valid
    /// ESM, and lowering an `import()` into `__pp.dyn(...)` keeps that
    /// `await` in place. `wrap_module`'s caller must mark the wrapper
    /// `async function` when this is true, or the emitted `await` is a
    /// syntax error (`await` outside an async function) — this must stay
    /// *false* for the common case though: `__pp.req()` is a synchronous
    /// require, and an async wrapper returns a `Promise` from it instead of
    /// `module.exports` directly, breaking every other module's synchronous
    /// `require`.
    pub has_top_level_await: bool,
    /// The edits applied to the input, `(start, end, new_len)` in input
    /// byte offsets, ascending — for [`remap_source_map`] (goal 132).
    pub shifts: Vec<(u32, u32, u32)>,
}

/// Detects whether a module's *top-level* scope contains an `await`
/// expression or a `for await (...)` loop — i.e. whether the module needs an
/// `async` wrapper. Does not descend into nested functions/arrow functions:
/// their own `await` is governed by their own `async` keyword, not the
/// module's.
#[derive(Default)]
struct TopLevelAwaitDetector {
    found: bool,
}

impl<'a> Visit<'a> for TopLevelAwaitDetector {
    fn visit_await_expression(&mut self, it: &AwaitExpression<'a>) {
        self.found = true;
        oxc::ast_visit::walk::walk_await_expression(self, it);
    }

    fn visit_for_of_statement(&mut self, it: &ForOfStatement<'a>) {
        if it.r#await {
            self.found = true;
        }
        oxc::ast_visit::walk::walk_for_of_statement(self, it);
    }

    // Function/arrow bodies are their own `async` boundary — stop descent.
    fn visit_function(&mut self, _it: &Function<'a>, _flags: oxc::syntax::scope::ScopeFlags) {}
    fn visit_arrow_function_expression(&mut self, _it: &ArrowFunctionExpression<'a>) {}
}

fn has_top_level_await(program: &Program) -> bool {
    let mut detector = TopLevelAwaitDetector::default();
    detector.visit_program(program);
    detector.found
}

/// The `__pp` module runtime, emitted once per chunk file (self-guarding).
///
/// - `m`/`c` — module factory registry and instance cache (global across
///   chunks so async chunks register into the same table).
/// - `chunks` — module key → async chunk URL, filled by `__pp_manifest.js`.
/// - `req` — synchronous require with circular-safe caching.
/// - `d` — default-import interop (`__esModule` aware).
/// - `ns` — namespace object of a CommonJS module: its *own* enumerable
///   keys only, like esbuild and Node (chalk 4's inherited `level` is not
///   an export).
/// - `live` — live-binding export getters.
/// - `star` — `export *` re-export copy.
/// - `dyn` — dynamic import: load chunk if needed, then require.
pub const RUNTIME_PRELUDE: &str = concat!(
    "// pledgepack module runtime\n",
    "!(function(){\n",
    "var P=globalThis.__pp||Object.defineProperty(globalThis,\"__pp\",{value:{m:{},c:{},chunks:{}}}).__pp;\n",
    "P.chunks=P.chunks||{};\n",
    "if(P.def)return;\n",
    "P.def=function(id,f){P.m[id]=f};\n",
    "P.req=function(id){\n",
    "  var c=P.c[id];if(c)return c.exports;\n",
    "  var f=P.m[id];\n",
    "  if(!f){if(typeof require===\"function\")return require(id);\n",
    "    throw new Error(\"[pledgepack] cannot find module: \"+id)}\n",
    "  var m={id:id,exports:{}};P.c[id]=m;\n",
    "  try{var r=f.call(m.exports,m,m.exports,P.req)}catch(e){delete P.c[id];throw e}if(r&&r.then)m.p=r;\n",
    "  return m.exports\n",
    "};\n",
    "P.reqa=function(i){var e=P.req(i),c=P.c[i];return c&&c.p?c.p.then(function(){return e}):e};\n",
    "P.dn=function(i){var e=P.req(i);return(P.c[i]||{}).esm?e.default:e};\n",
    "P.ns=function(i,n){var e=P.req(i),c=P.c[i]||{},k=n?\"N\":\"B\",o,H=Object.prototype.hasOwnProperty;\n",
    "  if(c.esm||!n&&e&&e.__esModule)return e;if(c[k])return c[k];o=c[k]={};\n",
    "  for(var p in Object(e))p!==\"default\"&&H.call(e,p)&&function(p){P.live(o,p,function(){return e[p]})}(p);\n",
    "  o.default=e;return o};\n",
    "P.d=function(m){return m&&m.__esModule?m.default:m};\n",
    "P.E=function(m){Object.defineProperty(m.exports,\"__esModule\",{value:!0});m.esm=!0};\n",
    "P.live=function(e){var A=arguments;\n",
    "  for(var i=1;i+1<A.length;i+=2)\n",
    "    Object.defineProperty(e,A[i],{enumerable:true,configurable:true,get:A[i+1]})\n",
    "};\n",
    "P.star=function(e,m){if(!m)return;\n",
    "  for(var k in m)\n",
    "    if(k!==\"default\"&&k!==\"__esModule\"&&!Object.prototype.hasOwnProperty.call(e,k))\n",
    "      (function(k){P.live(e,k,function(){return m[k]})})(k)\n",
    "};\n",
    "P.dyn=function(id){var f=P.chunks[id]||[];\n",
    "  return Promise.all([].concat(f).map(function(u){return import(u)})).then(function(){return P.req(id)})\n",
    "};\n",
    "})();\n",
);

/// Runtime prelude of CONTRACT-V3 client chunks (ES modules under
/// `client/`). Same registry as [`RUNTIME_PRELUDE`]; `dyn` differs:
///
/// - a module already registered (its chunk was loaded statically) is
///   required directly;
/// - otherwise `chunks[id]` is a list of `[url, integrity]` pairs — the
///   lazy chunk first, then every chunk it imports. Each is fetched through
///   a `<link rel=modulepreload integrity>` first, so a tampered chunk fails
///   its SRI check and the browser refuses to run it (the module map keeps
///   the failed fetch, so the following `import()` fails too). Without a
///   DOM (a worker) the pairs are imported directly.
///
/// No DOM sink takes a string here: `link.href`/`integrity` are not
/// Trusted Types sinks, so the runtime needs no policy (CONTRACT §6).
///
/// This is the full variant (server chunks of a build with lazy chunks);
/// [`runtime_prelude_v3`] drops what a build does not use (goal 108).
pub const RUNTIME_PRELUDE_V3: &str = concat!(
    "// pledgepack module runtime\n",
    "!(function(){\n",
    "var P=globalThis.__pp||Object.defineProperty(globalThis,\"__pp\",{value:{m:{},c:{},chunks:{}}}).__pp;\n",
    "P.chunks=P.chunks||{};\n",
    "if(P.def)return;\n",
    "P.def=function(id,f){P.m[id]=f};\n",
    "P.req=function(id){\n",
    "  var c=P.c[id];if(c)return c.exports;\n",
    "  var f=P.m[id];\n",
    "  if(!f){if(typeof require===\"function\")return require(id);\n",
    "    throw new Error(\"[pledgepack] cannot find module: \"+id)}\n",
    "  var m={id:id,exports:{}};P.c[id]=m;\n",
    "  try{var r=f.call(m.exports,m,m.exports,P.req)}catch(e){delete P.c[id];throw e}if(r&&r.then)m.p=r;\n",
    "  return m.exports\n",
    "};\n",
    "P.reqa=function(i){var e=P.req(i),c=P.c[i];return c&&c.p?c.p.then(function(){return e}):e};\n",
    "P.dn=function(i){var e=P.req(i);return(P.c[i]||{}).esm?e.default:e};\n",
    "P.ns=function(i,n){var e=P.req(i),c=P.c[i]||{},k=n?\"N\":\"B\",o,H=Object.prototype.hasOwnProperty;\n",
    "  if(c.esm||!n&&e&&e.__esModule)return e;if(c[k])return c[k];o=c[k]={};\n",
    "  for(var p in Object(e))p!==\"default\"&&H.call(e,p)&&function(p){P.live(o,p,function(){return e[p]})}(p);\n",
    "  o.default=e;return o};\n",
    "P.d=function(m){return m&&m.__esModule?m.default:m};\n",
    "P.E=function(m){Object.defineProperty(m.exports,\"__esModule\",{value:!0});m.esm=!0};\n",
    "P.live=function(e){var A=arguments;\n",
    "  for(var i=1;i+1<A.length;i+=2)\n",
    "    Object.defineProperty(e,A[i],{enumerable:true,configurable:true,get:A[i+1]})\n",
    "};\n",
    "P.star=function(e,m){if(!m)return;\n",
    "  for(var k in m)\n",
    "    if(k!==\"default\"&&k!==\"__esModule\"&&!Object.prototype.hasOwnProperty.call(e,k))\n",
    "      (function(k){P.live(e,k,function(){return m[k]})})(k)\n",
    "};\n",
    "P.pre=function(p){var d=globalThis.document;\n",
    "  if(!d||!d.head)return Promise.resolve();\n",
    "  var js=p[0],jsi=p[1],css=p[2],csi=p[3];\n",
    "  var ps=[];\n",
    "  if(js){ps.push(new Promise(function(ok,no){var l=d.createElement(\"link\");\n",
    "    l.rel=\"modulepreload\";l.crossOrigin=\"anonymous\";l.integrity=jsi||\"\";\n",
    "    l.onload=ok;l.onerror=function(){no(new Error(\"[pledgepack] integrity check failed: \"+js))};\n",
    "    l.href=u(js);d.head.appendChild(l)}))};\n",
    "  if(css){ps.push(new Promise(function(ok,no){var l=d.createElement(\"link\");\n",
    "    l.rel=\"stylesheet\";l.crossOrigin=\"anonymous\";l.integrity=csi||\"\";\n",
    "    l.onload=ok;l.onerror=function(){no(new Error(\"[pledgepack] CSS load failed: \"+css))};\n",
    "    l.href=u(css);d.head.appendChild(l)}))};\n",
    "  return Promise.all(ps)}\n",
    "};\n",
    "P.dyn=function(id){\n",
    "  if(P.m[id])return Promise.resolve().then(function(){return P.req(id)});\n",
    "  var f=P.chunks[id];\n",
    "  if(!f)return Promise.reject(new Error(\"[pledgepack] no chunk for module: \"+id));\n",
    "  return Promise.all(f.map(P.pre)).then(function(){return import(f[0][0])})\n",
    "    .then(function(){return P.req(id)})\n",
    "};\n",
    "})();\n",
);

/// A runtime prelude as two lines: its comment, then the code on one line.
/// The line count no longer depends on which helpers a build keeps, so a
/// chunk rendered with one runtime can take a smaller one afterwards
/// without moving its source maps. Joining is safe: no line of the
/// runtime ends where automatic semicolon insertion would change meaning.
pub fn compact_runtime(runtime: &str) -> String {
    let mut lines = runtime.lines();
    let mut out = String::with_capacity(runtime.len());
    if let Some(first) = lines.next() {
        out.push_str(first);
        out.push('\n');
    }
    for l in lines {
        out.push_str(l.trim_start());
    }
    out.push('\n');
    out
}

/// The helpers of [`RUNTIME_PRELUDE`] a build's chunks call, each with
/// the helpers it calls itself.
fn helpers_used(code: &str) -> std::collections::HashSet<&'static str> {
    const DIRECT: &[&str] = &["reqa", "dn", "ns", "d", "E", "live", "star", "dyn"];
    let mut used: std::collections::HashSet<&'static str> = DIRECT
        .iter()
        .copied()
        .filter(|h| code.contains(&format!("__pp.{h}(")))
        .collect();
    if used.contains("ns") || used.contains("star") {
        used.insert("live");
    }
    used
}

/// [`RUNTIME_PRELUDE`], compacted, keeping only the helpers `code` (every
/// chunk of one build: whichever chunk loads first installs the runtime
/// for all of them) calls. `def` and `req` always stay.
pub fn runtime_prelude_for(code: &str) -> String {
    let used = helpers_used(code);
    let mut s = RUNTIME_PRELUDE.to_string();
    // (helper, end marker after its start)
    const SPANS: &[(&str, &str)] = &[
        ("reqa", "};\n"),
        ("dn", "};\n"),
        ("ns", "return o};\n"),
        ("d", "};\n"),
        ("E", "};\n"),
        ("live", "\n};\n"),
        ("star", "\n};\n"),
        ("dyn", "\n};\n"),
    ];
    for (h, end) in SPANS {
        if used.contains(h) {
            continue;
        }
        let from = format!("P.{h}=function");
        if let Some(a) = s.find(&from)
            && let Some(len) = s[a..].find(end)
        {
            s.replace_range(a..a + len + end.len(), "");
        }
    }
    compact_runtime(&s)
}

/// The v3 runtime for one build (ROADMAP-2 goal 108). Client chunks never
/// fall back to a host `require` (browsers have none; server chunks load
/// externals and builtins through it), and builds without lazy chunks get
/// no `P.pre`/`P.dyn` loader. Every chunk of a build gets the same variant:
/// the first chunk to run installs the runtime for all of them.
pub fn runtime_prelude_v3(server: bool, lazy: bool) -> String {
    runtime_prelude_v3_with(server, lazy, true, true)
}

/// [`runtime_prelude_v3`], also dropping `P.reqa` when no module is
/// asynchronous (goal 157) and `P.dn`/`P.ns` when no module imports a
/// namespace or a Node-interop default (goal 156).
pub fn runtime_prelude_v3_with(
    server: bool,
    lazy: bool,
    asynchronous: bool,
    interop: bool,
) -> String {
    let mut s = RUNTIME_PRELUDE_V3.to_string();
    let cut = |s: &mut String, from: &str, to_incl: &str| {
        if let Some(a) = s.find(from)
            && let Some(len) = s[a..].find(to_incl)
        {
            s.replace_range(a..a + len + to_incl.len(), "");
        }
    };
    if !asynchronous {
        cut(&mut s, "P.reqa=function", "};\n");
    }
    if !interop {
        cut(&mut s, "P.dn=function", "};\n");
        cut(&mut s, "P.ns=function", "return o};\n");
    }
    if !server {
        s = s.replace(
            "  if(!f){if(typeof require===\"function\")return require(id);\n    throw",
            "  if(!f){throw",
        );
    }
    if !lazy {
        let a = s.find("P.pre=function").expect("runtime has P.pre");
        let b = s.find("})();\n").expect("runtime ends");
        s.replace_range(a..b, "");
    }
    s
}

/// The CONTRACT-V3 lazy-chunk map, an ES module under `client/`:
/// module key → `[[js_url, js_integrity, css_url, css_integrity], …]`.
/// `css_url`/`css_integrity` are `null` when the chunk has no CSS. URLs
/// resolve against the map's own URL, so the client directory can be served
/// under any prefix (goal 283: lazy CSS loads with its chunk).
pub fn lazy_map_code(map: &[(String, Vec<(Option<String>, Option<String>, Option<String>, Option<String>)>)]) -> String {
    let mut s = String::from(
        "// pledgepack lazy-chunk map (integrity-checked loads)\nvar P=globalThis.__pp||Object.defineProperty(globalThis,\"__pp\",{value:{m:{},c:{},chunks:{}}}).__pp;\nP.chunks=P.chunks||{};\nvar u=function(f){return new URL(f,import.meta.url).href};\n",
    );
    for (k, files) in map {
        let list: Vec<String> = files
            .iter()
            .map(|(js, jsi, css, csi)| {
                format!(
                    "[{},{},{},{}]",
                    js.as_ref().map_or("null".to_string(), |v| js_str(v)),
                    jsi.as_ref().map_or("null".to_string(), |v| js_str(v)),
                    css.as_ref().map_or("null".to_string(), |v| js_str(v)),
                    csi.as_ref().map_or("null".to_string(), |v| js_str(v))
                )
            })
            .collect();
        s.push_str(&format!("P.chunks[{}]=[{}];\n", js_str(k), list.join(",")));
    }
    s
}

/// Quote a string for embedding in generated JS.
///
/// `<` is escaped as `<` so the literal is safe to embed inside an
/// inline `<script>` block — a raw `</script>` or `<!--` in a filename,
/// route path, or package.json field would otherwise terminate the tag and
/// inject markup (supply-chain reachable via a malicious dependency).
fn js_str(s: &str) -> String {
    let mut out = String::with_capacity(s.len() + 2);
    out.push('"');
    for c in s.chars() {
        match c {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            '<' => out.push_str("\\u003c"),
            c if (c as u32) < 0x20 => out.push_str(&format!("\\u{:04x}", c as u32)),
            c => out.push(c),
        }
    }
    out.push('"');
    out
}

/// One textual edit on the generated code.
#[derive(Debug)]
struct Edit {
    start: u32,
    end: u32,
    text: String,
}

/// Collects expression-level edits anywhere in the tree:
/// `import()`, `import.meta`, and `require("...")` arguments.
struct ExprScanner<'a, R: FnMut(&str) -> SpecResolution> {
    edits: Vec<Edit>,
    /// Keys of dynamic-import targets resolved to bundle modules, in
    /// discovery order — the caller decides same-chunk vs `__pp.dyn`.
    dyn_specs: Vec<(Span, String, SpecResolution)>,
    resolve: &'a mut R,
}

/// Extract the specifier from a static-string expression — covers plain
/// string literals plus the no-substitution template literals the codegen
/// emits (`` import(`./x`) ``).
fn static_spec_expr(expr: &Expression) -> Option<String> {
    match expr {
        Expression::StringLiteral(l) => Some(l.value.to_string()),
        Expression::TemplateLiteral(t) if t.expressions.is_empty() && t.quasis.len() == 1 => {
            t.quasis[0].value.cooked.as_ref().map(|c| c.to_string())
        }
        _ => None,
    }
}

/// Same as [`static_spec_expr`] for a call `Argument`.
fn static_spec_arg(arg: &Argument) -> Option<String> {
    match arg {
        Argument::StringLiteral(l) => Some(l.value.to_string()),
        Argument::TemplateLiteral(t) if t.expressions.is_empty() && t.quasis.len() == 1 => {
            t.quasis[0].value.cooked.as_ref().map(|c| c.to_string())
        }
        _ => None,
    }
}

impl<'a, R: FnMut(&str) -> SpecResolution> ExprScanner<'a, R> {
    fn resolve_key(&mut self, spec: &str) -> SpecResolution {
        (self.resolve)(spec)
    }
}

impl<'a, R: FnMut(&str) -> SpecResolution> Visit<'a> for ExprScanner<'a, R> {
    fn visit_import_expression(&mut self, it: &ImportExpression<'a>) {
        if let Some(spec) = static_spec_expr(&it.source) {
            let res = self.resolve_key(&spec);
            self.dyn_specs.push((it.span, spec, res));
            // Replacement decided by the caller — record only.
        }
        oxc::ast_visit::walk::walk_import_expression(self, it);
    }

    fn visit_import_meta(&mut self, it: &ImportMeta) {
        self.edits.push(Edit {
            start: it.span.start,
            end: it.span.end,
            text: "__pp_meta".to_string(),
        });
        oxc::ast_visit::walk::walk_import_meta(self, it);
    }

    fn visit_call_expression(&mut self, it: &CallExpression<'a>) {
        // require("./x") → require("<module key>") for bundle-internal specs.
        if let Expression::Identifier(callee) = &it.callee
            && callee.name.as_str() == "require"
            && let Some(arg) = it.arguments.first()
            && let Some(spec) = static_spec_arg(arg)
            && let SpecResolution::Module(key) = self.resolve_key(&spec)
            && let Some(span) = arg_span(arg)
        {
            if key.ends_with(".json") && it.arguments.len() == 1 {
                // A JSON module is lowered as ESM (named exports + default);
                // CommonJS `require("./x.json")` means the JSON value itself,
                // as in Node and esbuild (tr46 iterates its required
                // mappingTable.json array).
                self.edits.push(Edit {
                    start: it.span.start,
                    end: it.span.end,
                    text: format!("require({}).default", js_str(&key)),
                });
                return;
            }
            self.edits.push(Edit {
                start: span.start,
                end: span.end,
                text: js_str(&key),
            });
        }
        oxc::ast_visit::walk::walk_call_expression(self, it);
    }
}

/// Span of a string-ish `Argument` (for the `require` argument rewrite).
fn arg_span(arg: &Argument) -> Option<Span> {
    match arg {
        Argument::StringLiteral(l) => Some(l.span),
        Argument::TemplateLiteral(t) => Some(t.span),
        _ => None,
    }
}

/// Extract the bound local names from a binding pattern (`const {a, b: [c]} = x`).
fn binding_names(pattern: &BindingPattern, out: &mut Vec<String>) {
    match pattern {
        BindingPattern::BindingIdentifier(id) => out.push(id.name.to_string()),
        BindingPattern::ObjectPattern(p) => {
            for prop in &p.properties {
                binding_names(&prop.value, out);
            }
            if let Some(rest) = &p.rest {
                binding_names(&rest.argument, out);
            }
        }
        BindingPattern::ArrayPattern(p) => {
            for el in p.elements.iter().flatten() {
                binding_names(el, out);
            }
            if let Some(rest) = &p.rest {
                binding_names(&rest.argument, out);
            }
        }
        BindingPattern::AssignmentPattern(p) => binding_names(&p.left, out),
    }
}

/// Name of a `ModuleExportName` as a property key (`exports.<x>` / `exports["x"]`).
fn export_key(name: &ModuleExportName) -> String {
    match name {
        ModuleExportName::IdentifierName(n) => n.name.to_string(),
        ModuleExportName::IdentifierReference(n) => n.name.to_string(),
        ModuleExportName::StringLiteral(l) => l.value.to_string(),
    }
}

/// `foo.bar` accessor for a `ModuleExportName` used as a *local* name inside
/// a re-export getter (`__pp_e0.<local>`).
fn local_access(temp: &str, name: &ModuleExportName) -> String {
    let key = export_key(name);
    if !matches!(name, ModuleExportName::StringLiteral(_))
        && key
            .chars()
            .next()
            .is_some_and(|c| c.is_ascii_alphabetic() || c == '_' || c == '$')
        && key
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '$')
    {
        format!("{temp}.{key}")
    } else {
        format!("{temp}[{}]", js_str(&key))
    }
}

/// Splice `edits` (absolute positions) into `code`. Edits must not overlap;
/// they are applied right-to-left.
#[cfg(test)]
fn apply_edits(code: &str, edits: Vec<Edit>) -> String {
    apply_edits_tracked(code, edits).0
}

/// [`apply_edits`], also returning the applied edits as
/// `(start, end, new_len)`, ascending.
fn apply_edits_tracked(code: &str, mut edits: Vec<Edit>) -> (String, Vec<(u32, u32, u32)>) {
    // An edit inside a replaced range is overridden by it (a dropped
    // declaration whose references were rewritten): applying both would
    // shift the outer range and leave fragments behind. Insertions at the
    // outer range's edges are kept.
    //
    // In order of position; at one position, insertions before the range
    // that starts there, the last one pushed first.
    edits.sort_by_key(|e| std::cmp::Reverse((e.start, e.end)));
    edits.reverse();
    let mut out = String::with_capacity(code.len() + 64);
    let mut applied = Vec::with_capacity(edits.len());
    // How far `code` is copied, and the range that got there.
    let mut done = 0;
    let mut i = 0;
    while i < edits.len() {
        let e = &edits[i];
        let (s, t) = (e.start as usize, e.end as usize);
        // The widest range that starts here replaces the others.
        let narrower = s < t && edits.get(i + 1).is_some_and(|n| n.start == e.start);
        if !narrower
            && s >= done
            && s <= t
            && let Some(kept) = code.get(done..s)
            && code.is_char_boundary(t)
            && t <= code.len()
        {
            out.push_str(kept);
            out.push_str(&e.text);
            applied.push((e.start, e.end, e.text.len() as u32));
            done = t;
        }
        i += 1;
    }
    out.push_str(&code[done..]);
    (out, applied)
}

// ── Source maps through lowering (ROADMAP-2 goal 132) ─────────────────────

const B64: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";

fn vlq_decode(seg: &str) -> Option<Vec<i64>> {
    let mut out = Vec::new();
    let (mut val, mut shift) = (0i64, 0u32);
    for c in seg.bytes() {
        let d = match c {
            b'A'..=b'Z' => c - b'A',
            b'a'..=b'z' => c - b'a' + 26,
            b'0'..=b'9' => c - b'0' + 52,
            b'+' => 62,
            b'/' => 63,
            _ => return None,
        } as i64;
        val |= (d & 31) << shift;
        if d & 32 != 0 {
            shift += 5;
            if shift > 60 {
                return None;
            }
        } else {
            out.push(if val & 1 == 1 { -(val >> 1) } else { val >> 1 });
            val = 0;
            shift = 0;
        }
    }
    (shift == 0).then_some(out)
}

fn vlq_encode(v: i64, out: &mut String) {
    let mut x = if v < 0 { ((-v) << 1) | 1 } else { v << 1 };
    loop {
        let mut d = x & 31;
        x >>= 5;
        if x > 0 {
            d |= 32;
        }
        out.push(B64[d as usize] as char);
        if x == 0 {
            break;
        }
    }
}

/// Byte offset ↔ (line, UTF-16 column) for one text, for positions
/// visited mostly in ascending order.
struct Positions<'a> {
    text: &'a str,
    line_starts: Vec<usize>,
    /// Then a column is a number of bytes. Counting instead takes as long
    /// as the line, and a minified module is one line.
    ascii: bool,
}

impl<'a> Positions<'a> {
    fn new(text: &'a str) -> Self {
        let mut line_starts = vec![0];
        line_starts.extend(text.match_indices('\n').map(|(i, _)| i + 1));
        Positions {
            text,
            line_starts,
            ascii: text.is_ascii(),
        }
    }

    fn to_byte(&self, line: usize, col16: usize) -> Option<usize> {
        let start = *self.line_starts.get(line)?;
        let end = self
            .line_starts
            .get(line + 1)
            .map_or(self.text.len(), |e| e - 1);
        if self.ascii {
            return Some((start + col16).min(end));
        }
        let mut units = 0;
        for (i, c) in self.text[start..end].char_indices() {
            if units >= col16 {
                return Some(start + i);
            }
            units += c.len_utf16();
        }
        Some(end)
    }

    fn to_line_col(&self, byte: usize) -> (usize, usize) {
        let line = self.line_starts.partition_point(|&s| s <= byte) - 1;
        let start = self.line_starts[line];
        if self.ascii {
            return (line, byte.min(self.text.len()) - start);
        }
        let col = self.text[start..byte.min(self.text.len())]
            .chars()
            .map(char::len_utf16)
            .sum();
        (line, col)
    }
}

/// Rewrite a module's source map (for `before`, the code given to
/// [`lower_module_with`]) so its generated positions point into the
/// lowered `body`. A rewritten token keeps its start; positions strictly
/// inside replaced text (removed `import`/`export` keywords) are dropped.
pub fn remap_source_map(map: &str, before: &str, lowered: &Lowered) -> Option<String> {
    let mut v: serde_json::Value = serde_json::from_str(map).ok()?;
    let mappings = v.get("mappings")?.as_str()?.to_string();
    let src = Positions::new(before);
    let dst = Positions::new(&lowered.body);
    // Applied edits do not overlap and ascend, so their ends ascend too:
    // prefix sums of the length change give the shift before any offset.
    let shifts = &lowered.shifts;
    let mut prefix = Vec::with_capacity(shifts.len() + 1);
    prefix.push(0i64);
    for &(s, e, len) in shifts {
        prefix.push(prefix.last().unwrap() + len as i64 - (e - s) as i64);
    }
    // Translate a byte offset of `before`; None when it was replaced.
    let translate = |o: usize| -> Option<usize> {
        let o = o as u32;
        // Edits wholly before `o` (insertions at `o` included).
        let before_n = shifts.partition_point(|&(_, e, _)| e <= o);
        if let Some(&(s, e, _)) = shifts.get(before_n)
            && s < o
            && o < e
        {
            return None;
        }
        Some((o as i64 + prefix[before_n]) as usize)
    };
    // Decode to absolute segments: (gen line, gen col, rest...)
    let mut segs: Vec<(usize, usize, Vec<i64>)> = Vec::new();
    let mut abs = [0i64; 4];
    for (line, l) in mappings.split(';').enumerate() {
        let mut col = 0i64;
        for seg in l.split(',').filter(|s| !s.is_empty()) {
            let f = vlq_decode(seg)?;
            col += f[0];
            let mut rest = Vec::new();
            for (i, d) in f.iter().skip(1).enumerate().take(4) {
                abs[i] += d;
                rest.push(abs[i]);
            }
            segs.push((line, col as usize, rest));
        }
    }
    let mut moved: Vec<(usize, usize, Vec<i64>)> = Vec::with_capacity(segs.len());
    for (line, col, rest) in segs {
        let Some(b) = src.to_byte(line, col) else {
            continue;
        };
        let Some(nb) = translate(b) else { continue };
        let (nl, nc) = dst.to_line_col(nb);
        moved.push((nl, nc, rest));
    }
    moved.sort_by_key(|m| (m.0, m.1));
    moved.dedup_by_key(|m| (m.0, m.1));
    // Re-encode.
    let mut out = String::new();
    let mut prev = [0i64; 4];
    let mut cur_line = 0usize;
    let mut prev_col = 0i64;
    let mut first = true;
    for (l, c, rest) in moved {
        while cur_line < l {
            out.push(';');
            cur_line += 1;
            prev_col = 0;
            first = true;
        }
        if !first {
            out.push(',');
        }
        first = false;
        vlq_encode(c as i64 - prev_col, &mut out);
        prev_col = c as i64;
        for (i, x) in rest.iter().enumerate() {
            vlq_encode(x - prev[i], &mut out);
            prev[i] = *x;
        }
    }
    v["mappings"] = serde_json::Value::String(out);
    Some(v.to_string())
}

/// What becomes of a statement that wraps a kept span (`export <decl>`,
/// `export default <x>`): dropped whole, or kept with the text around the
/// inner span replaced. Kept spans stay in place so the edits inside them
/// (and source-map positions, goal 132) keep their real offsets.
enum Out {
    Drop,
    Wrap(String, String),
}

impl Out {
    fn wrap(prefix: &str, suffix: &str) -> Self {
        Out::Wrap(prefix.to_string(), suffix.to_string())
    }

    fn push(self, edits: &mut Vec<Edit>, outer: Span, inner: Span) {
        match self {
            Out::Drop => edits.push(Edit {
                start: outer.start,
                end: outer.end,
                text: String::new(),
            }),
            Out::Wrap(prefix, suffix) => {
                edits.push(Edit {
                    start: outer.start,
                    end: inner.start,
                    text: prefix,
                });
                edits.push(Edit {
                    start: inner.end,
                    end: outer.end,
                    text: suffix,
                });
            }
        }
    }
}

/// Collect every `IdentifierReference` name in the program — used to decide
/// whether a top-level binding is still referenced after its export is
/// pruned. Over-counting is safe (the binding is kept, never wrongly
/// dropped); under-counting is not, so this visits references only, not
/// binding positions.
fn referenced_names(program: &Program) -> std::collections::HashSet<String> {
    struct V {
        names: std::collections::HashSet<String>,
    }
    impl<'a> Visit<'a> for V {
        fn visit_identifier_reference(&mut self, it: &IdentifierReference<'a>) {
            self.names.insert(it.name.to_string());
        }
    }
    let mut v = V {
        names: std::collections::HashSet::new(),
    };
    v.visit_program(program);
    v.names
}

/// Is `expr` free of run-time side effects — safe to drop when the binding
/// it initializes is dead. Mirrors the conservative classifier in
/// `pledgepack_optimizer::side_effects` (kept local: core cannot depend on
/// the optimizer crate).
fn pure_expr(expr: &Expression) -> bool {
    match expr {
        Expression::CallExpression(_)
        | Expression::NewExpression(_)
        | Expression::AwaitExpression(_)
        | Expression::AssignmentExpression(_)
        | Expression::UpdateExpression(_)
        | Expression::YieldExpression(_)
        | Expression::TaggedTemplateExpression(_)
        | Expression::ChainExpression(_)
        | Expression::ImportExpression(_) => false,
        Expression::ParenthesizedExpression(p) => pure_expr(&p.expression),
        Expression::UnaryExpression(u) => {
            !matches!(u.operator, UnaryOperator::Delete) && pure_expr(&u.argument)
        }
        Expression::BinaryExpression(b) => pure_expr(&b.left) && pure_expr(&b.right),
        Expression::TSAsExpression(e) => pure_expr(&e.expression),
        Expression::TSSatisfiesExpression(e) => pure_expr(&e.expression),
        Expression::TSNonNullExpression(e) => pure_expr(&e.expression),
        Expression::TSTypeAssertion(e) => pure_expr(&e.expression),
        Expression::TemplateLiteral(t) => t.expressions.iter().all(pure_expr),
        Expression::LogicalExpression(l) => pure_expr(&l.left) && pure_expr(&l.right),
        Expression::ConditionalExpression(c) => {
            pure_expr(&c.test) && pure_expr(&c.consequent) && pure_expr(&c.alternate)
        }
        Expression::SequenceExpression(s) => s.expressions.iter().all(pure_expr),
        Expression::ArrayExpression(a) => a.elements.iter().all(|el| match el {
            ArrayExpressionElement::SpreadElement(s) => pure_expr(&s.argument),
            e => e.as_expression().is_none_or(pure_expr),
        }),
        Expression::ObjectExpression(o) => o.properties.iter().all(|p| match p {
            ObjectPropertyKind::ObjectProperty(p) => pure_expr(&p.value),
            ObjectPropertyKind::SpreadProperty(s) => pure_expr(&s.argument),
        }),
        _ => true,
    }
}

/// Is a top-level declaration safe to drop entirely — nothing it evaluates
/// at module-eval time has an observable effect. `extends` clauses and
/// `static {}` blocks execute when the class is defined.
fn pure_decl(decl: &Declaration) -> bool {
    match decl {
        Declaration::VariableDeclaration(v) => v
            .declarations
            .iter()
            .all(|d| d.init.as_ref().is_none_or(pure_expr)),
        Declaration::FunctionDeclaration(_) => true,
        Declaration::ClassDeclaration(c) => {
            c.super_class.as_ref().is_none_or(|s| pure_expr(s))
                && c.body
                    .body
                    .iter()
                    .all(|el| !matches!(el, ClassElement::StaticBlock(_)))
        }
        // TS-only declarations never emit.
        Declaration::TSTypeAliasDeclaration(_)
        | Declaration::TSInterfaceDeclaration(_)
        | Declaration::TSEnumDeclaration(_)
        | Declaration::TSModuleDeclaration(_)
        | Declaration::TSImportEqualsDeclaration(_) => true,
        _ => false,
    }
}

/// Lower transformed `code` into a `__pp`-wrapped module body.
///
/// `resolve` maps each encountered specifier to a module key or external.
/// `dyn_target` decides, per dynamic import, the emitted form — called with
/// the resolved module key (or raw specifier for externals):
///   * `Ok(chunk_file)` — `__pp.dyn("key")` via manifest (caller ensures the
///     manifest maps the key; pass `None` for same-chunk targets)
///
/// `keep_exports` — `None` keeps every export (the default, used by all
/// non-optimizer paths). `Some(set)` enables statement-level export
/// pruning (PR-100 goal 33): export getters whose names
/// are absent from `set` are dropped, and an `export <decl>` whose
/// exported names are all unused is removed entirely when the declaration
/// is side-effect-free and its local bindings are referenced nowhere else
/// in the module. Callers must only pass `Some` for modules whose import
/// demand was fully tracked — the optimizer's `export_opaque` set marks
/// the modules (star imports, dynamic `import()`, unmatched edges,
/// entries) where pruning is *unsafe* and `None` must be passed instead.
///
/// Simpler contract: `resolve` returns the module key; the caller separately
/// tells us via `is_same_chunk` whether a dynamic target lives in this chunk.
pub fn lower_module<R, S>(
    code: &str,
    resolve: R,
    is_same_chunk: S,
    keep_exports: Option<&std::collections::HashSet<String>>,
) -> Lowered
where
    R: FnMut(&str) -> SpecResolution,
    S: FnMut(&str, &SpecResolution) -> bool,
{
    lower_module_with(
        code,
        resolve,
        is_same_chunk,
        keep_exports,
        &LowerOptions::default(),
    )
}

/// Per-module lowering options (ROADMAP-2 goals 156, 157).
#[derive(Default, Clone)]
pub struct LowerOptions<'o> {
    /// The importer is ESM in Node's sense (`.mjs`/`.mts`, or a `.js`/`.ts`
    /// file under a `"type": "module"` package): importing CommonJS follows
    /// Node — the default import is `module.exports`, whatever
    /// `__esModule` says. Otherwise bundler interop applies (`__esModule`
    /// picks `exports.default`).
    pub node_interop: bool,
    /// Module keys whose evaluation is asynchronous (top-level `await`, or
    /// a static import of such a module). Importing one awaits it.
    pub async_keys: Option<&'o std::collections::HashSet<String>>,
    /// Whether the module of a key is CommonJS: an `import()` of it gives a
    /// namespace whose `default` is `module.exports`, not `module.exports`.
    pub common_js: Option<&'o dyn Fn(&str) -> bool>,
    /// The `import.meta.env` object literal of this build (see
    /// [`meta_env_object`]); `None` means production with `BASE_URL` `/`.
    pub meta_env: Option<&'o str>,
}

/// The `import.meta.env` object a lowered module sees (BUGS-2026-12-17
/// pledgepack #28): `MODE`/`DEV`/`PROD` follow the build mode and
/// `BASE_URL` the `base` option. `SSR` comes first and is `false`; server
/// chunks flip it to `true` (see `SERVER_META_PREFIX` in the engine).
pub fn meta_env_object(production: bool, base: &str) -> String {
    let mode = if production {
        "production"
    } else {
        "development"
    };
    format!(
        "{{SSR:!1,MODE:{},DEV:{},PROD:{},BASE_URL:{}}}",
        js_str(mode),
        if production { "!1" } else { "!0" },
        if production { "!0" } else { "!1" },
        js_str(base)
    )
}

/// [`lower_module`] with [`LowerOptions`].
pub fn lower_module_with<R, S>(
    code: &str,
    mut resolve: R,
    mut is_same_chunk: S,
    keep_exports: Option<&std::collections::HashSet<String>>,
    opts: &LowerOptions<'_>,
) -> Lowered
where
    R: FnMut(&str) -> SpecResolution,
    S: FnMut(&str, &SpecResolution) -> bool,
{
    let allocator = Allocator::default();
    let ParserReturn {
        program, panicked, ..
    } = Parser::new(&allocator, code, SourceType::mjs()).parse();
    if panicked {
        return Lowered {
            body: code.to_string(),
            is_esm: false,
            lowered: false,
            has_top_level_await: false,
            shifts: Vec::new(),
        };
    }

    let has_top_level_await = has_top_level_await(&program);

    // Pass 1 — expression-level edits (dynamic import(), import.meta, require()).
    let mut scanner = ExprScanner {
        edits: Vec::new(),
        dyn_specs: Vec::new(),
        resolve: &mut resolve,
    };
    scanner.visit_program(&program);
    let mut expr_edits = std::mem::take(&mut scanner.edits);
    let uses_meta = expr_edits.iter().any(|e| e.text == "__pp_meta");
    // Take the dynamic-import records out of the scanner so its `&mut resolve`
    // borrow ends — Pass 2 calls `resolve` directly instead of
    // `scanner.resolve_key` (a partially-moved `scanner` can't be borrowed).
    let dyn_specs = std::mem::take(&mut scanner.dyn_specs);

    // Decide dynamic-import replacements now that we know resolutions.
    for (span, spec, res) in dyn_specs {
        let text = match &res {
            SpecResolution::Module(key) => {
                let key_text = js_str(key);
                // A top-level `await` is waited for, and makes the file an ES
                // module also without an `import` or `export`.
                let value = if opts.async_keys.is_some_and(|a| a.contains(key)) {
                    Some(format!("__pp.reqa({key_text})"))
                } else if opts.common_js.is_some_and(|is| is(key)) {
                    let node = u8::from(opts.node_interop);
                    Some(format!("__pp.ns({key_text},{node})"))
                } else {
                    None
                };
                let loaded = if is_same_chunk(&spec, &res) {
                    let value = value.unwrap_or_else(|| format!("__pp.req({key_text})"));
                    (String::from("Promise.resolve()"), Some(value))
                } else {
                    (format!("__pp.dyn({key_text})"), value)
                };
                match loaded {
                    (start, Some(value)) => {
                        format!("{start}.then(function(){{return {value}}})")
                    }
                    (start, None) => start,
                }
            }
            // External dynamic import: leave the specifier, keep native import().
            SpecResolution::External(raw) => format!("import({})", js_str(raw)),
        };
        expr_edits.push(Edit {
            start: span.start,
            end: span.end,
            text,
        });
    }

    // Pass 1b — imports (goals 156/157). Every import binding is read
    // through its module's exports at each use, never copied: ESM bindings
    // are live (a cycle, or an `export let` the exporter reassigns, is seen
    // as it is when read). Calls keep `this` undefined: `(0,t.f)(…)`.
    let is_async_key = |k: &str| opts.async_keys.is_some_and(|a| a.contains(k));
    let semantic = oxc::semantic::SemanticBuilder::new()
        .with_build_nodes(true)
        .build(&program)
        .semantic;
    let mut import_starts: Vec<String> = Vec::new();
    let mut import_awaits: Vec<String> = Vec::new();
    let mut import_binds: Vec<String> = Vec::new();
    // local name → expression that reads it (for `export { local }`).
    let mut import_access: std::collections::HashMap<String, String> =
        std::collections::HashMap::new();
    let mut awaits_import = false;
    {
        let scoping = semantic.scoping();
        let nodes = semantic.nodes();
        let mut ref_edits: Vec<Edit> = Vec::new();
        let mut n = 0usize;
        for stmt in &program.body {
            let Statement::ImportDeclaration(d) = stmt else {
                continue;
            };
            if d.import_kind == ImportOrExportKind::Type {
                continue;
            }
            let key = match resolve(&d.source.value) {
                SpecResolution::Module(k) | SpecResolution::External(k) => k,
            };
            let asynchronous = is_async_key(&key);
            let specs = d.specifiers.as_ref().map(|v| v.as_slice()).unwrap_or(&[]);
            let value_specs: Vec<&ImportDeclarationSpecifier> = specs
                .iter()
                .filter(|s| !matches!(s, ImportDeclarationSpecifier::ImportSpecifier(i) if i.import_kind == ImportOrExportKind::Type))
                .collect();
            if value_specs.is_empty() {
                if asynchronous {
                    let t = format!("__pp_i{n}");
                    n += 1;
                    import_starts.push(format!("var {t}=__pp.reqa({});", js_str(&key)));
                    import_awaits.push(format!("await {t};"));
                    awaits_import = true;
                } else {
                    import_starts.push(format!("__pp.req({});", js_str(&key)));
                }
                continue;
            }
            let t = format!("__pp_i{n}");
            n += 1;
            if asynchronous {
                import_starts.push(format!("var {t}=__pp.reqa({});", js_str(&key)));
                import_awaits.push(format!("{t}=await {t};"));
                awaits_import = true;
            } else {
                import_starts.push(format!("var {t}=__pp.req({});", js_str(&key)));
            }
            for spec in value_specs {
                let (local, access) = match spec {
                    ImportDeclarationSpecifier::ImportNamespaceSpecifier(ns) => {
                        // A namespace is an object: bind it once.
                        import_binds.push(format!(
                            "const {}=__pp.ns({},{});",
                            ns.local.name,
                            js_str(&key),
                            if opts.node_interop { 1 } else { 0 }
                        ));
                        continue;
                    }
                    ImportDeclarationSpecifier::ImportDefaultSpecifier(dflt) => (
                        &dflt.local,
                        if opts.node_interop {
                            format!("__pp.dn({})", js_str(&key))
                        } else {
                            format!("__pp.d({t})")
                        },
                    ),
                    ImportDeclarationSpecifier::ImportSpecifier(i) => {
                        let imported = match &i.imported {
                            ModuleExportName::IdentifierName(x) => x.name.to_string(),
                            ModuleExportName::IdentifierReference(x) => x.name.to_string(),
                            ModuleExportName::StringLiteral(l) => l.value.to_string(),
                        };
                        let access = if imported == "default" {
                            if opts.node_interop {
                                format!("__pp.dn({})", js_str(&key))
                            } else {
                                format!("__pp.d({t})")
                            }
                        } else {
                            local_access(&t, &i.imported)
                        };
                        (&i.local, access)
                    }
                };
                import_access.insert(local.name.to_string(), access.clone());
                let Some(symbol) = local.symbol_id.get() else {
                    continue;
                };
                for &rid in scoping.get_resolved_reference_ids(symbol) {
                    let node_id = scoping.get_reference(rid).node_id();
                    let oxc::ast::AstKind::IdentifierReference(ident) = nodes.kind(node_id) else {
                        continue;
                    };
                    let span = ident.span;
                    let text = match nodes.parent_kind(node_id) {
                        // `export { x }` statements are rewritten whole.
                        oxc::ast::AstKind::ExportSpecifier(_) => continue,
                        oxc::ast::AstKind::ObjectProperty(p) if p.shorthand => {
                            format!("{}:{access}", ident.name)
                        }
                        oxc::ast::AstKind::CallExpression(c) if c.callee.span() == span => {
                            format!("(0,{access})")
                        }
                        // `new X()` with X = `__pp.d(t)`: unparenthesized,
                        // `new __pp.d(t)()` constructs `__pp.d` instead.
                        oxc::ast::AstKind::NewExpression(ne) if ne.callee.span() == span => {
                            format!("({access})")
                        }
                        oxc::ast::AstKind::TaggedTemplateExpression(tt)
                            if tt.tag.span() == span =>
                        {
                            format!("(0,{access})")
                        }
                        _ => access.clone(),
                    };
                    ref_edits.push(Edit {
                        start: span.start,
                        end: span.end,
                        text,
                    });
                }
            }
        }
        // A reference inside an expression pass 1 already rewrote (an
        // `import()` argument) keeps the outer edit.
        ref_edits.retain(|r| {
            !expr_edits
                .iter()
                .any(|e| r.start < e.end && e.start < r.end)
        });
        expr_edits.extend(ref_edits);
    }

    // Pass 1c — CommonJS export pruning (ROADMAP-2 goal 124).
    let has_module_syntax = program.body.iter().any(|s| {
        matches!(
            s,
            Statement::ImportDeclaration(_)
                | Statement::ExportAllDeclaration(_)
                | Statement::ExportNamedDeclaration(_)
                | Statement::ExportDefaultDeclaration(_)
        )
    });
    if has_module_syntax {
        // An ES module has no `module` or `exports`. The wrapper function has
        // both, so a library asking `typeof exports` took its CommonJS path
        // (lodash-es picked Node's Buffer).
        let nodes = semantic.nodes();
        for name in ["module", "exports"] {
            for &rid in semantic
                .scoping()
                .root_unresolved_references()
                .get(name)
                .into_iter()
                .flatten()
            {
                let node_id = semantic.scoping().get_reference(rid).node_id();
                if let oxc::ast::AstKind::UnaryExpression(u) = nodes.parent_kind(node_id)
                    && u.operator == oxc::syntax::operator::UnaryOperator::Typeof
                    && !expr_edits
                        .iter()
                        .any(|e| u.span.start < e.end && e.start < u.span.end)
                {
                    expr_edits.push(Edit {
                        start: u.span.start,
                        end: u.span.end,
                        text: String::from("\"undefined\""),
                    });
                }
            }
        }
    }
    if !has_module_syntax
        && let Some(keep) = keep_exports
        && let Some(spans) = cjs_dead_export_statements(&program, &semantic, keep)
    {
        for span in spans {
            expr_edits.retain(|e| !(span.start <= e.start && e.end <= span.end));
            expr_edits.push(Edit {
                start: span.start,
                end: span.end,
                text: String::new(),
            });
        }
    }

    // Pass 2 — top-level module declarations.
    // When export pruning is on, we need the set of identifiers referenced
    // anywhere in the module to decide whether a dead export's declaration
    // is still used internally. Computed lazily (one pass) only then.
    let ref_names = keep_exports.map(|_| referenced_names(&program));
    let keep_name = |n: &str| keep_exports.is_none_or(|k| k.contains(n));
    let mut stmt_edits: Vec<Edit> = Vec::new();
    let mut export_getters: Vec<(String, String)> = Vec::new(); // (name, getter expr)
    let mut tmp = 0usize;
    let mut is_esm = false;

    for stmt in &program.body {
        match stmt {
            Statement::ImportDeclaration(d) => {
                is_esm = true;
                if d.import_kind == ImportOrExportKind::Type {
                    stmt_edits.push(Edit {
                        start: d.span.start,
                        end: d.span.end,
                        text: String::new(),
                    });
                    continue;
                }
                // Planned in pass 1b.
                stmt_edits.push(Edit {
                    start: d.span.start,
                    end: d.span.end,
                    text: String::new(),
                });
            }

            Statement::ExportAllDeclaration(d) => {
                is_esm = true;
                let text = if d.export_kind == ImportOrExportKind::Type {
                    String::new()
                } else {
                    let key = match resolve(&d.source.value) {
                        SpecResolution::Module(k) | SpecResolution::External(k) => k,
                    };
                    let req = if is_async_key(&key) {
                        awaits_import = true;
                        format!("(await __pp.reqa({}))", js_str(&key))
                    } else {
                        format!("__pp.req({})", js_str(&key))
                    };
                    match &d.exported {
                        None => format!("__pp.star(exports,{req});"),
                        Some(name) => format!("exports[{}]={req};", js_str(&export_key(name))),
                    }
                };
                stmt_edits.push(Edit {
                    start: d.span.start,
                    end: d.span.end,
                    text,
                });
            }

            Statement::ExportNamedDeclaration(d) => {
                is_esm = true;
                if d.export_kind == ImportOrExportKind::Type {
                    stmt_edits.push(Edit {
                        start: d.span.start,
                        end: d.span.end,
                        text: String::new(),
                    });
                    continue;
                }
                if let Some(src) = &d.source {
                    // export { a as b } from "m"
                    let key = match resolve(&src.value) {
                        SpecResolution::Module(k) | SpecResolution::External(k) => k,
                    };
                    let live: Vec<&oxc::ast::ast::ExportSpecifier> = d
                        .specifiers
                        .iter()
                        .filter(|s| keep_name(&export_key(&s.exported)))
                        .collect();
                    let text = if live.is_empty() {
                        // Every re-exported name is dead — still evaluate the
                        // target module (it may have side effects).
                        if is_async_key(&key) {
                            awaits_import = true;
                            format!("await __pp.reqa({});", js_str(&key))
                        } else {
                            format!("__pp.req({});", js_str(&key))
                        }
                    } else {
                        let tmp_name = format!("__pp_e{tmp}");
                        tmp += 1;
                        let mut text = if is_async_key(&key) {
                            awaits_import = true;
                            format!("var {tmp_name}=await __pp.reqa({});", js_str(&key))
                        } else {
                            format!("var {tmp_name}=__pp.req({});", js_str(&key))
                        };
                        for s in live {
                            let exported = export_key(&s.exported);
                            let access = local_access(&tmp_name, &s.local);
                            text.push_str(&format!(
                                "__pp.live(exports,{},function(){{return {access}}});",
                                js_str(&exported)
                            ));
                        }
                        text
                    };
                    stmt_edits.push(Edit {
                        start: d.span.start,
                        end: d.span.end,
                        text,
                    });
                } else if let Some(decl) = &d.declaration {
                    // export <decl> — keep the declaration, install getters at end.
                    let mut names = Vec::new();
                    match decl {
                        Declaration::VariableDeclaration(v) => {
                            for d in &v.declarations {
                                binding_names(&d.id, &mut names);
                            }
                        }
                        Declaration::FunctionDeclaration(f) => {
                            if let Some(id) = &f.id {
                                names.push(id.name.to_string());
                            }
                        }
                        Declaration::ClassDeclaration(c) => {
                            if let Some(id) = &c.id {
                                names.push(id.name.to_string());
                            }
                        }
                        _ => {}
                    }
                    // Statement-level DCE: when every exported name is dead,
                    // the declaration may be dropped entirely — but only if
                    // evaluating it is provably effect-free and none of its
                    // bindings are referenced elsewhere in the module.
                    let all_dead = !names.is_empty() && names.iter().all(|n| !keep_name(n));
                    let droppable = all_dead
                        && pure_decl(decl)
                        && names
                            .iter()
                            .all(|n| !ref_names.as_ref().is_some_and(|r| r.contains(n.as_str())));
                    if !all_dead {
                        for n in &names {
                            if keep_name(n) {
                                export_getters.push((n.clone(), n.clone()));
                            }
                        }
                    }
                    let out = if droppable {
                        Out::Drop
                    } else {
                        Out::wrap("", "")
                    };
                    out.push(&mut stmt_edits, d.span, decl.span());
                } else {
                    // export { a, b as c } — no source, no declaration.
                    for s in &d.specifiers {
                        let exported = export_key(&s.exported);
                        if !keep_name(&exported) {
                            continue;
                        }
                        let local = match &s.local {
                            ModuleExportName::IdentifierName(n) => n.name.to_string(),
                            ModuleExportName::IdentifierReference(n) => n.name.to_string(),
                            ModuleExportName::StringLiteral(l) => l.value.to_string(),
                        };
                        export_getters.push((exported, local));
                    }
                    stmt_edits.push(Edit {
                        start: d.span.start,
                        end: d.span.end,
                        text: String::new(),
                    });
                }
            }

            Statement::ExportDefaultDeclaration(d) => {
                is_esm = true;
                let span = d.span;
                // Statement-level DCE: a dead default export drops its
                // getter; the declaration/expression itself survives only
                // if it is referenced or effectful (see `export <decl>`).
                let default_dead = !keep_name("default");
                let (out, inner_span) = match &d.declaration {
                    ExportDefaultDeclarationKind::FunctionDeclaration(f) => (
                        match &f.id {
                            Some(id) => {
                                let name = id.name.to_string();
                                let referenced =
                                    ref_names.as_ref().is_none_or(|r| r.contains(name.as_str()));
                                if !default_dead {
                                    export_getters.push(("default".to_string(), name));
                                    Out::wrap("", "")
                                } else if referenced {
                                    Out::wrap("", "")
                                } else {
                                    Out::Drop
                                }
                            }
                            // An anonymous declaration becomes an expression
                            // statement: it needs its `;`, as minified code
                            // can continue on the same line.
                            None => {
                                if default_dead {
                                    Out::Drop
                                } else {
                                    Out::wrap("exports.default=", ";")
                                }
                            }
                        },
                        f.span,
                    ),
                    ExportDefaultDeclarationKind::ClassDeclaration(c) => (
                        match &c.id {
                            Some(id) => {
                                let name = id.name.to_string();
                                let referenced =
                                    ref_names.as_ref().is_none_or(|r| r.contains(name.as_str()));
                                // A static block / `extends <expr>` runs at
                                // class-definition time — keep it even when
                                // the binding itself is dead.
                                let effectful =
                                    c.super_class.as_ref().is_some_and(|s| !pure_expr(s))
                                        || c.body
                                            .body
                                            .iter()
                                            .any(|el| matches!(el, ClassElement::StaticBlock(_)));
                                if !default_dead {
                                    export_getters.push(("default".to_string(), name));
                                    Out::wrap("", "")
                                } else if referenced || effectful {
                                    Out::wrap("", "")
                                } else {
                                    Out::Drop
                                }
                            }
                            // An anonymous declaration becomes an expression
                            // statement: it needs its `;`, as minified code
                            // can continue on the same line.
                            None => {
                                if default_dead {
                                    Out::Drop
                                } else {
                                    Out::wrap("exports.default=", ";")
                                }
                            }
                        },
                        c.span,
                    ),
                    ExportDefaultDeclarationKind::TSInterfaceDeclaration(_) => (Out::Drop, span),
                    other => (
                        if default_dead {
                            // `export default <expr>` with a dead export: drop
                            // the assignment; keep the expression itself only
                            // when evaluating it has an observable effect.
                            if other.as_expression().is_none_or(pure_expr) {
                                Out::Drop
                            } else {
                                Out::wrap("", ";")
                            }
                        } else {
                            Out::wrap("exports.default=", ";")
                        },
                        other.span(),
                    ),
                };
                out.push(&mut stmt_edits, span, inner_span);
            }

            _ => {}
        }
    }

    // Collapse export getters into one __pp.live call. It runs first in the
    // factory, as ESM bindings exist before the module body runs: an
    // exported function declaration is callable from a cycle before its
    // module has evaluated, and an exported `let`/`const` read too early
    // throws (TDZ), as it does natively (goal 157).
    let mut live_block: Option<String> = None;
    if !export_getters.is_empty() {
        let mut s = String::from("__pp.live(exports");
        for (name, local) in export_getters {
            // `import { x } from …; export { x }` re-exports the live binding.
            let read = import_access.get(&local).cloned().unwrap_or(local);
            s.push_str(&format!(",{},function(){{return {read}}}", js_str(&name)));
        }
        s.push_str(");");
        live_block = Some(s);
    }

    // Insertion point for hoisted imports: after the directive prologue.
    let insert_pos = program.directives.last().map(|d| d.span.end).unwrap_or(0);
    let mut prologue = String::new();
    // `import.meta.url`: the page (or worker) URL in a browser, so
    // `new URL("/src/x.js", import.meta.url)` has a valid same-origin base
    // (goal 162); server chunks replace it with their own module URL.
    prologue.push('\n');
    if uses_meta {
        let default_env;
        let env = match opts.meta_env {
            Some(e) => e,
            None => {
                default_env = meta_env_object(true, "/");
                &default_env
            }
        };
        prologue.push_str("var __pp_meta={url:typeof location<\"u\"?location.href:\"\",env:");
        prologue.push_str(env);
        prologue.push_str("};\n");
    }
    if is_esm {
        // `__pp.E` marks the exports as ES module (`__esModule`, for CommonJS
        // consumers) and sets `module.esm`, which tells the interop helpers
        // this is real ESM, not CommonJS that sets `__esModule` (goal 156).
        prologue.push_str("__pp.E(module);\n");
    }
    if let Some(live) = &live_block {
        prologue.push_str(live);
        prologue.push('\n');
    }
    for imp in import_starts
        .iter()
        .chain(&import_awaits)
        .chain(&import_binds)
    {
        prologue.push_str(imp);
        prologue.push('\n');
    }
    stmt_edits.push(Edit {
        start: insert_pos,
        end: insert_pos,
        text: prologue,
    });

    expr_edits.extend(stmt_edits);
    let (body, shifts) = apply_edits_tracked(code, expr_edits);
    Lowered {
        body,
        is_esm,
        lowered: true,
        has_top_level_await: has_top_level_await || awaits_import,
        shifts,
    }
}

/// One element of a top-level statement (goal 124): its span, and
/// `Some((NAME, rhs is pure))` when it is an `exports.NAME = …` assignment.
type CjsElement = (Span, Option<(String, bool)>);

/// ROADMAP-2 goal 124: top-level `exports.NAME = <pure>;` statements of a
/// CommonJS module whose `NAME` no importer reads, when it is safe to drop
/// them: the module touches `exports` / `module.exports` only as
/// `exports.NAME` reads and writes and `Object.defineProperty(exports,
/// "__esModule", …)`, never as a whole object, has no top-level `this`
/// and no `eval`, and no importer takes the default (the whole
/// `module.exports`). `None` when nothing may be dropped.
fn cjs_dead_export_statements(
    program: &Program,
    semantic: &oxc::semantic::Semantic,
    keep: &std::collections::HashSet<String>,
) -> Option<Vec<Span>> {
    if keep.contains("default") {
        return None;
    }
    // `exports.NAME` or `module.exports.NAME` as a static member target:
    // (span of the `exports`/`module` identifier, NAME).
    fn export_member(m: &StaticMemberExpression) -> Option<(Span, String)> {
        match &m.object {
            Expression::Identifier(id) if id.name == "exports" => {
                Some((id.span, m.property.name.to_string()))
            }
            Expression::StaticMemberExpression(inner) if inner.property.name == "exports" => {
                match &inner.object {
                    Expression::Identifier(id) if id.name == "module" => {
                        Some((id.span, m.property.name.to_string()))
                    }
                    _ => None,
                }
            }
            _ => None,
        }
    }
    struct ThisOrEval {
        depth: usize,
        found: bool,
    }
    impl<'a> Visit<'a> for ThisOrEval {
        fn visit_this_expression(&mut self, _: &ThisExpression) {
            if self.depth == 0 {
                self.found = true;
            }
        }
        fn visit_identifier_reference(&mut self, it: &IdentifierReference<'a>) {
            if it.name == "eval" || (it.name == "arguments" && self.depth == 0) {
                self.found = true;
            }
        }
        fn visit_function(&mut self, f: &Function<'a>, flags: oxc::syntax::scope::ScopeFlags) {
            self.depth += 1;
            oxc::ast_visit::walk::walk_function(self, f, flags);
            self.depth -= 1;
        }
        fn visit_class(&mut self, c: &Class<'a>) {
            self.depth += 1;
            oxc::ast_visit::walk::walk_class(self, c);
            self.depth -= 1;
        }
    }
    let mut v = ThisOrEval {
        depth: 0,
        found: false,
    };
    v.visit_program(program);
    if v.found {
        return None;
    }

    // Candidates and the `exports` identifiers they own. The minifier
    // joins consecutive statements into one sequence (`exports.a=…,
    // exports.b=…;`), so each top-level statement is a list of elements:
    // (element span, Some((NAME, pure rhs)) for an `exports.NAME = …`).
    let mut allowed: std::collections::HashSet<u32> = std::collections::HashSet::new();
    let mut statements: Vec<(Span, Vec<CjsElement>)> = Vec::new();
    let classify = |expr: &Expression, allowed: &mut std::collections::HashSet<u32>| {
        match expr {
            Expression::AssignmentExpression(a) if a.operator == AssignmentOperator::Assign => {
                if let AssignmentTarget::StaticMemberExpression(m) = &a.left
                    && let Some((ident, name)) = export_member(m)
                {
                    allowed.insert(ident.start);
                    return Some((name, pure_expr(&a.right)));
                }
            }
            // Object.defineProperty(exports, "__esModule", { value: true })
            Expression::CallExpression(c) => {
                let is_define = matches!(&c.callee, Expression::StaticMemberExpression(m)
                    if m.property.name == "defineProperty"
                        && matches!(&m.object, Expression::Identifier(o) if o.name == "Object"));
                if is_define
                    && let (Some(Argument::Identifier(t)), Some(Argument::StringLiteral(k))) =
                        (c.arguments.first(), c.arguments.get(1))
                    && t.name == "exports"
                    && k.value == "__esModule"
                {
                    allowed.insert(t.span.start);
                }
            }
            _ => {}
        }
        None
    };
    for stmt in &program.body {
        let Statement::ExpressionStatement(e) = stmt else {
            continue;
        };
        let elements: Vec<CjsElement> = match &e.expression {
            Expression::SequenceExpression(seq) => seq
                .expressions
                .iter()
                .map(|x| (x.span(), classify(x, &mut allowed)))
                .collect(),
            x => vec![(x.span(), classify(x, &mut allowed))],
        };
        if elements.iter().any(|(_, c)| c.is_some()) {
            statements.push((e.span, elements));
        }
    }
    let candidates = statements.len();
    if candidates == 0 {
        return None;
    }

    // Every other use of `exports` / `module` must be an `exports.NAME`
    // read (that NAME stays) — anything else keeps the whole module.
    let scoping = semantic.scoping();
    let nodes = semantic.nodes();
    let mut read: std::collections::HashSet<String> = std::collections::HashSet::new();
    let mut global_starts: std::collections::HashSet<u32> = std::collections::HashSet::new();
    let unresolved = scoping.root_unresolved_references();
    for global in ["exports", "module"] {
        let Some(refs) = unresolved.get(global) else {
            continue;
        };
        for &rid in refs.iter() {
            let node_id = scoping.get_reference(rid).node_id();
            let oxc::ast::AstKind::IdentifierReference(ident) = nodes.kind(node_id) else {
                return None;
            };
            global_starts.insert(ident.span.start);
            if allowed.contains(&ident.span.start) {
                continue;
            }
            let parent = nodes.parent_id(node_id);
            let oxc::ast::AstKind::StaticMemberExpression(m) = nodes.kind(parent) else {
                return None;
            };
            if m.object.span() != ident.span {
                return None;
            }
            let member = if global == "module" {
                if m.property.name != "exports" {
                    return None;
                }
                let gp = nodes.parent_id(parent);
                match nodes.kind(gp) {
                    oxc::ast::AstKind::StaticMemberExpression(outer)
                        if outer.object.span() == m.span =>
                    {
                        outer
                    }
                    _ => return None,
                }
            } else {
                m
            };
            read.insert(member.property.name.to_string());
        }
    }
    // A candidate whose `exports`/`module` is a local binding is not the
    // CommonJS object: keep everything.
    if !allowed.is_subset(&global_starts) {
        return None;
    }
    let dead = |c: &Option<(String, bool)>| {
        c.as_ref()
            .is_some_and(|(name, pure)| *pure && !keep.contains(name) && !read.contains(name))
    };
    let mut drop: Vec<Span> = Vec::new();
    for (stmt_span, elements) in &statements {
        let Some(last_kept) = elements.iter().rposition(|(_, c)| !dead(c)) else {
            drop.push(*stmt_span);
            continue;
        };
        for (i, (span, c)) in elements.iter().enumerate() {
            if i < last_kept && dead(c) {
                // `a=…,` up to the next element.
                drop.push(Span::new(span.start, elements[i + 1].0.start));
            }
        }
        if last_kept + 1 < elements.len() {
            // `,b=…,c=…` after the last element that stays.
            drop.push(Span::new(
                elements[last_kept].0.end,
                elements[elements.len() - 1].0.end,
            ));
        }
    }
    (!drop.is_empty()).then_some(drop)
}

/// The helpers `code` calls that `runtime` does not have. Empty for every
/// build that works: the page would stop with "__pp.… is not a function".
pub fn missing_helpers(code: &str, runtime: &str) -> Vec<&'static str> {
    let mut missing: Vec<&'static str> = helpers_used(code)
        .into_iter()
        .filter(|h| !runtime.contains(&format!("P.{h}=function")))
        .collect();
    if missing.is_empty() {
        return missing;
    }
    // Only calls count, not a text that mentions one.
    #[derive(Default)]
    struct Calls(std::collections::HashSet<String>);
    impl<'a> Visit<'a> for Calls {
        fn visit_static_member_expression(&mut self, it: &StaticMemberExpression<'a>) {
            if matches!(&it.object, Expression::Identifier(o) if o.name == "__pp") {
                self.0.insert(it.property.name.to_string());
            }
            oxc::ast_visit::walk::walk_static_member_expression(self, it);
        }
    }
    let allocator = Allocator::default();
    let ret = Parser::new(&allocator, code, SourceType::mjs()).parse();
    let mut calls = Calls::default();
    calls.visit_program(&ret.program);
    missing.retain(|h| calls.0.contains(*h));
    missing.sort_unstable();
    missing
}

/// Goal 156: does lowering `code` need the interop helpers — a namespace
/// import, or (in Node-interop mode) a default import?
pub fn needs_interop_helpers(code: &str, node_interop: bool) -> bool {
    let b = code.as_bytes();
    let mut from = 0;
    while let Some(i) = code[from..].find("import") {
        let at = from + i;
        from = at + 6;
        if at > 0
            && (b[at - 1].is_ascii_alphanumeric()
                || b[at - 1] == b'_'
                || b[at - 1] == b'$'
                || b[at - 1] == b'.')
        {
            continue;
        }
        let rest = code[at + 6..].trim_start();
        match rest.as_bytes().first() {
            Some(b'*') => return true,
            Some(c) if node_interop && (c.is_ascii_alphabetic() || *c == b'_' || *c == b'$') => {
                // `import x from` / `import x, {…} from` (not `import type`)
                let word: String = rest
                    .chars()
                    .take_while(|c| c.is_alphanumeric() || *c == '_' || *c == '$')
                    .collect();
                if word != "type" && word != "from" {
                    return true;
                }
            }
            Some(b'{') if node_interop && rest.contains("default") => return true,
            _ => {}
        }
    }
    false
}

/// Goal 157: does `code` have a top-level `await`, and which specifiers
/// does it import statically (`import`, `export … from`)? `None` when the
/// code has no `await` at all (the common case, no parse needed) or does not
/// parse.
pub fn async_scan(code: &str) -> (bool, Vec<String>) {
    let allocator = Allocator::default();
    let ParserReturn {
        program, panicked, ..
    } = Parser::new(&allocator, code, SourceType::mjs()).parse();
    if panicked {
        return (false, Vec::new());
    }
    let tla = code.contains("await") && has_top_level_await(&program);
    let mut specs = Vec::new();
    for stmt in &program.body {
        match stmt {
            Statement::ImportDeclaration(d) if d.import_kind != ImportOrExportKind::Type => {
                specs.push(d.source.value.to_string())
            }
            Statement::ExportAllDeclaration(d) if d.export_kind != ImportOrExportKind::Type => {
                specs.push(d.source.value.to_string())
            }
            Statement::ExportNamedDeclaration(d) if d.export_kind != ImportOrExportKind::Type => {
                if let Some(src) = &d.source {
                    specs.push(src.value.to_string())
                }
            }
            _ => {}
        }
    }
    (tla, specs)
}

/// Whether `code` has an `import` or `export` of its own.
pub fn has_module_syntax(code: &str) -> bool {
    if !code.contains("import") && !code.contains("export") {
        return false;
    }
    let allocator = Allocator::default();
    let parsed = Parser::new(&allocator, code, SourceType::mjs()).parse();
    parsed.panicked || parsed.module_record.has_module_syntax
}

/// Wrap a lowered module body in its `__pp.def` registration.
///
/// `is_async` must be true when `body` has a top-level `await`
/// ([`Lowered::has_top_level_await`]) — the factory is invoked synchronously
/// by `P.req` (`f.call(m.exports,m,m.exports,P.req)`, return value discarded)
/// regardless of whether it's `async`, so marking it `async` here is safe for
/// every module: modules without top-level await behave exactly as before,
/// and modules with one get a function `await` is actually legal in, instead
/// of `SyntaxError: Unexpected reserved word` crashing the whole bundle.
pub fn wrap_module(key: &str, body: &str, is_async: bool) -> String {
    format!(
        "__pp.def({},{}function(module,exports,require){{\n{}\n}});\n",
        js_str(key),
        if is_async { "async " } else { "" },
        body
    )
}

/// Public string-quoting helper for emit code that needs to embed a JS
/// string literal.
pub fn js_str_pub(s: &str) -> String {
    js_str(s)
}

/// The manifest file: maps `import()` targets to the chunk files `__pp.dyn`
/// loads for them (one URL, or a list).
pub fn manifest_code(map: &[(String, Vec<String>)]) -> String {
    let mut s = String::from(
        "// pledgepack async-chunk manifest\nglobalThis.__pp||Object.defineProperty(globalThis,\"__pp\",{value:{m:{},c:{},chunks:{}}});\n__pp.chunks=__pp.chunks||{};\n",
    );
    for (k, files) in map {
        let files: Vec<String> = files.iter().map(|f| js_str(f)).collect();
        let v = match &files[..] {
            [one] => one.clone(),
            many => format!("[{}]", many.join(",")),
        };
        s.push_str(&format!("__pp.chunks[{}]={v};\n", js_str(k)));
    }
    s
}

/// Parse emitted chunk JS and return the parser's error messages.
/// Used by `build --verify`: emitted output must be syntactically valid.
pub fn chunk_syntax_errors(code: &str, filename: &str) -> Vec<String> {
    let allocator = Allocator::default();
    let ret = Parser::new(&allocator, code, SourceType::mjs()).parse();
    ret.diagnostics
        .iter()
        .map(|e| format!("{filename}: {e}"))
        .collect()
}

/// Scan already-emitted bundle code for specifiers that were *not* resolved —
/// used by `build --verify`. Returns every `from "x"` / `import("x")` /
/// `require("x")` string specifier still present.
pub fn scan_unresolved_specifiers(code: &str) -> Vec<String> {
    let allocator = Allocator::default();
    let ParserReturn {
        program, panicked, ..
    } = Parser::new(&allocator, code, SourceType::mjs()).parse();
    if panicked {
        return Vec::new();
    }
    struct V {
        specs: Vec<String>,
    }
    impl<'a> Visit<'a> for V {
        fn visit_import_expression(&mut self, it: &ImportExpression<'a>) {
            if let Some(spec) = static_spec_expr(&it.source) {
                self.specs.push(spec);
            }
            oxc::ast_visit::walk::walk_import_expression(self, it);
        }
        fn visit_import_declaration(&mut self, it: &ImportDeclaration<'a>) {
            self.specs.push(it.source.value.to_string());
            oxc::ast_visit::walk::walk_import_declaration(self, it);
        }
        fn visit_call_expression(&mut self, it: &CallExpression<'a>) {
            if let Expression::Identifier(c) = &it.callee
                && c.name.as_str() == "require"
                && let Some(arg) = it.arguments.first()
                && let Some(spec) = static_spec_arg(arg)
            {
                self.specs.push(spec);
            }
            oxc::ast_visit::walk::walk_call_expression(self, it);
        }
        fn visit_export_all_declaration(&mut self, it: &ExportAllDeclaration<'a>) {
            self.specs.push(it.source.value.to_string());
            oxc::ast_visit::walk::walk_export_all_declaration(self, it);
        }
        fn visit_export_named_declaration(&mut self, it: &ExportNamedDeclaration<'a>) {
            if let Some(s) = &it.source {
                self.specs.push(s.value.to_string());
            }
            oxc::ast_visit::walk::walk_export_named_declaration(self, it);
        }
    }
    let mut v = V { specs: Vec::new() };
    v.visit_program(&program);
    v.specs
}

/// Returns `true` when `offset` sits inside a string literal or comment in
/// `source`. Used to rescue the raw dep scanners: `import("x")` /
/// `require("x")` matches inside prose or error-message strings (e.g.
/// React's `lazy()` hint text) are not real dependencies.
///
/// Handles `'…'`, `"…"`, template literals with `${}` interpolation (nested
/// templates included), `//` and `/* */` comments, and `\` escapes. Regex
/// literals are not distinguished from division — a `/` containing quote or
/// comment bytes can skew the state — so callers should only use this to
/// *rescue* a specifier that already failed to resolve, never to drop one
/// that resolved fine.
pub(crate) fn in_string_or_comment(source: &str, offset: usize) -> bool {
    #[derive(Clone, Copy, PartialEq)]
    enum St {
        Code,
        Single,
        Double,
        Template,
        LineComment,
        BlockComment,
    }

    let bytes = source.as_bytes();
    let end = offset.min(bytes.len());
    let mut st = St::Code;
    // Brace depth of the innermost `${ }` interpolations, innermost last.
    let mut interp: Vec<usize> = Vec::new();
    let mut i = 0;
    while i < end {
        let b = bytes[i];
        let next = bytes.get(i + 1).copied();
        match st {
            St::Code => match b {
                b'\'' => st = St::Single,
                b'"' => st = St::Double,
                b'`' => st = St::Template,
                b'/' if next == Some(b'/') => {
                    st = St::LineComment;
                    i += 1;
                }
                b'/' if next == Some(b'*') => {
                    st = St::BlockComment;
                    i += 1;
                }
                b'{' if !interp.is_empty() => *interp.last_mut().unwrap() += 1,
                b'}' if !interp.is_empty() => {
                    let d = interp.last_mut().unwrap();
                    *d -= 1;
                    if *d == 0 {
                        interp.pop();
                        st = St::Template;
                    }
                }
                _ => {}
            },
            St::Single => {
                if b == b'\\' {
                    i += 2;
                    continue;
                }
                if b == b'\'' || b == b'\n' {
                    st = St::Code;
                }
            }
            St::Double => {
                if b == b'\\' {
                    i += 2;
                    continue;
                }
                if b == b'"' || b == b'\n' {
                    st = St::Code;
                }
            }
            St::Template => {
                if b == b'\\' {
                    i += 2;
                    continue;
                }
                if b == b'`' {
                    st = St::Code;
                } else if b == b'$' && next == Some(b'{') {
                    interp.push(1);
                    st = St::Code;
                    i += 1;
                }
            }
            St::LineComment => {
                if b == b'\n' {
                    st = St::Code;
                }
            }
            St::BlockComment => {
                if b == b'*' && next == Some(b'/') {
                    st = St::Code;
                    i += 1;
                }
            }
        }
        i += 1;
    }
    st != St::Code
}

/// Returns `true` when every quoted occurrence of `spec` in `source` sits
/// inside a string literal or comment — i.e. the raw scanners matched
/// `import('spec')`/`require('spec')` text inside prose, not real code.
/// Returns `false` when no quoted occurrence exists at all, so genuine
/// unresolved imports still fail the build.
pub(crate) fn specifier_only_in_strings(source: &str, spec: &str) -> bool {
    let mut found = false;
    for q in ['"', '\''] {
        let needle = format!("{q}{spec}{q}");
        let mut pos = 0;
        while let Some(rel) = source[pos..].find(&needle) {
            let abs = pos + rel;
            // The opening quote is inside another literal only when the
            // match is prose, not a real specifier.
            if !in_string_or_comment(source, abs) {
                return false;
            }
            found = true;
            pos = abs + needle.len();
        }
    }
    found
}

#[cfg(test)]
mod tests {
    use super::*;

    /// ROADMAP-2 goal 108: the v3 runtime stays under 1 kB brotli in every
    /// variant, parses, and production variants carry no unused paths:
    /// client chunks have no host-`require` fallback and builds without
    /// `import()` have no lazy loader.
    #[test]
    fn a_helper_the_runtime_lacks_is_noticed() {
        let small = compact_runtime(&runtime_prelude_v3_with(false, false, false, false));
        let code = "__pp.def(\"a\",function(){__pp.live(exports,\"x\",f);__pp.ns(\"b\",0);__pp.reqa(\"c\")});";
        assert_eq!(missing_helpers(code, &small), ["ns", "reqa"]);
        let full = compact_runtime(RUNTIME_PRELUDE_V3);
        assert!(missing_helpers(code, &full).is_empty());
        // A text about one is not a call.
        assert!(missing_helpers("log(\"__pp.ns(1)\")", &small).is_empty());
    }

    #[test]
    fn v3_runtime_is_under_1kb_brotli_without_unused_paths() {
        for server in [false, true] {
            for lazy in [false, true] {
                let r = runtime_prelude_v3(server, lazy);
                let br = crate::compression::brotli_bytes(r.as_bytes()).len();
                assert!(br < 1024, "server={server} lazy={lazy}: {br} bytes brotli");
                let alloc = oxc::allocator::Allocator::default();
                let ret =
                    oxc::parser::Parser::new(&alloc, &r, oxc::span::SourceType::mjs()).parse();
                assert!(!ret.diagnostics.has_errors(), "{r}");
                assert_eq!(r.contains("require(id)"), server, "server={server}");
                assert_eq!(r.contains("P.dyn="), lazy, "lazy={lazy}");
                assert_eq!(r.contains("createElement"), lazy, "lazy={lazy}");
            }
        }
        assert_eq!(runtime_prelude_v3(true, true), RUNTIME_PRELUDE_V3);
        // The client runtime without lazy loading is the smallest variant.
        // The client runtime without lazy loading, async modules or
        // interop helpers is the smallest variant.
        let min = crate::compression::brotli_bytes(
            runtime_prelude_v3_with(false, false, false, false).as_bytes(),
        )
        .len();
        assert!(min < 512, "{min} bytes brotli");
        let small = runtime_prelude_v3_with(false, false, false, false);
        assert!(
            !small.contains("P.reqa") && !small.contains("P.ns=") && !small.contains("P.dn="),
            "{small}"
        );
        assert!(
            oxc::parser::Parser::new(
                &oxc::allocator::Allocator::default(),
                &small,
                oxc::span::SourceType::mjs()
            )
            .parse()
            .diagnostics
            .is_empty()
        );
    }

    #[test]
    fn an_insertion_stays_before_the_range_that_starts_there() {
        let edit = |start, end, text: &str| Edit {
            start,
            end,
            text: text.into(),
        };
        // `export default class{}export function f(){}`, minified.
        let out = apply_edits(
            "class{}export f",
            vec![edit(0, 0, "d="), edit(7, 7, ";"), edit(7, 14, "")],
        );
        assert_eq!(out, "d=class{};f");
    }

    #[test]
    fn edits_inside_a_dropped_range_do_not_leave_fragments() {
        let code = "function b(){return 1}export function c(){return a()}";
        let start = code.find("export function c").unwrap() as u32;
        let a = code.find("a()").unwrap() as u32;
        let out = apply_edits(
            code,
            vec![
                Edit {
                    start: a,
                    end: a + 1,
                    text: "(0,__pp_i0.a)".into(),
                },
                Edit {
                    start,
                    end: code.len() as u32,
                    text: String::new(),
                },
                Edit {
                    start: code.len() as u32,
                    end: code.len() as u32,
                    text: ";x".into(),
                },
            ],
        );
        assert_eq!(out, "function b(){return 1};x");
    }

    #[test]
    fn specifier_in_error_message_string_is_ignored() {
        // React's lazy() hint text contains literal `import('./MyComponent')`.
        let src = r#"const msg = "Use lazy(() => import('./MyComponent'))";"#;
        assert!(specifier_only_in_strings(src, "./MyComponent"));
    }

    #[test]
    fn specifier_in_line_comment_is_ignored() {
        let src = "// usage: require('./polyfill')\nconst x = 1;";
        assert!(specifier_only_in_strings(src, "./polyfill"));
    }

    #[test]
    fn specifier_in_block_comment_is_ignored() {
        let src = "/* require('./polyfill') */\nconst x = 1;";
        assert!(specifier_only_in_strings(src, "./polyfill"));
    }

    #[test]
    fn specifier_in_template_literal_is_ignored() {
        let src = "const tpl = `see import('./inner') for details`;";
        assert!(specifier_only_in_strings(src, "./inner"));
    }

    #[test]
    fn real_import_is_not_ignored() {
        let src = "import { x } from './real';\nexport { x };";
        assert!(!specifier_only_in_strings(src, "./real"));
    }

    #[test]
    fn real_require_is_not_ignored() {
        let src = "const dep = require('./dep');";
        assert!(!specifier_only_in_strings(src, "./dep"));
    }

    #[test]
    fn real_dynamic_import_is_not_ignored() {
        let src = "const lazy = () => import('./lazy');";
        assert!(!specifier_only_in_strings(src, "./lazy"));
    }

    #[test]
    fn mixed_string_and_code_occurrences_are_not_ignored() {
        // Same specifier in prose AND real code → the real occurrence must
        // keep resolution failures fatal.
        let src = "const doc = \"import('./dup')\";\nimport('./dup');";
        assert!(!specifier_only_in_strings(src, "./dup"));
    }

    #[test]
    fn absent_specifier_is_not_ignored() {
        let src = "const x = 1;";
        assert!(!specifier_only_in_strings(src, "./nope"));
    }

    fn lower(src: &str) -> Lowered {
        lower_module(
            src,
            |spec| SpecResolution::Module(spec.trim_start_matches("./").to_string()),
            |_, _| true,
            None,
        )
    }

    #[test]
    fn anonymous_default_declarations_end_their_statement() {
        // Minified modules continue on the same line (found by goal 61's
        // conformance corpus).
        for src in [
            "export default function(t){return t}console.log(1)",
            "export default class{}console.log(1)",
        ] {
            let body = wrap_module("m", &lower(src).body, false);
            assert!(chunk_syntax_errors(&body, "m.js").is_empty(), "{body}");
        }
    }

    /// BUGS-2026-12-17 pledgepack #28: `import.meta.env` follows the build
    /// mode and `base` instead of hard-coded production values.
    #[test]
    fn import_meta_env_follows_mode_and_base() {
        let env = meta_env_object(false, "/app/");
        let l = lower_module_with(
            "export const b = import.meta.env.BASE_URL;",
            |spec| SpecResolution::Module(spec.to_string()),
            |_, _| true,
            None,
            &LowerOptions {
                meta_env: Some(&env),
                ..Default::default()
            },
        );
        assert!(l.body.contains(r#"BASE_URL:"/app/""#), "{}", l.body);
        assert!(
            l.body.contains(r#"MODE:"development",DEV:!0,PROD:!1"#),
            "{}",
            l.body
        );
        // Default stays production at `/`, with SSR first so server chunks
        // can flip it.
        let d = lower("export const m = import.meta.env;");
        assert!(
            d.body
                .contains(r#"env:{SSR:!1,MODE:"production",DEV:!1,PROD:!0,BASE_URL:"/"}"#),
            "{}",
            d.body
        );
    }

    /// BUGS-2026-12-17 pledgepack #29: a module whose factory throws is not
    /// left half-initialised in the cache; the next require re-runs it.
    #[test]
    fn module_factory_throw_is_not_cached() {
        for runtime in [
            RUNTIME_PRELUDE.to_string(),
            runtime_prelude_v3(false, false),
        ] {
            assert!(
                runtime.contains("catch(e){delete P.c[id];throw e}"),
                "{runtime}"
            );
            let dir = tempfile::tempdir().unwrap();
            let script = format!(
                "{runtime}var n=0;__pp.def(\"m\",function(module,exports){{exports.early=1;if(++n===1)throw new Error(\"boom\");exports.late=2}});\n\
                 try{{__pp.req(\"m\")}}catch(e){{}}\nconsole.log(JSON.stringify(__pp.req(\"m\")));\n"
            );
            std::fs::write(dir.path().join("t.js"), script).unwrap();
            let Ok(o) = std::process::Command::new("node")
                .arg("t.js")
                .current_dir(dir.path())
                .output()
            else {
                eprintln!("node not installed; skipping the run");
                return;
            };
            assert!(o.status.success(), "{}", String::from_utf8_lossy(&o.stderr));
            assert_eq!(
                String::from_utf8_lossy(&o.stdout).trim(),
                r#"{"early":1,"late":2}"#
            );
        }
    }

    fn lower_keep(src: &str, keep: &[&str]) -> Lowered {
        let keep: std::collections::HashSet<String> = keep.iter().map(|s| s.to_string()).collect();
        lower_module(
            src,
            |spec| SpecResolution::Module(spec.trim_start_matches("./").to_string()),
            |_, _| true,
            Some(&keep),
        )
    }

    #[test]
    fn top_level_await_of_dynamic_import_is_detected_and_wrapped_async() {
        // The exact real-world shape this bug came from: a source module
        // awaiting a lowered `import()` at its top level.
        let lowered = lower("const { lazy } = await import('./lazy.ts');\nlazy();");
        assert!(
            lowered.has_top_level_await,
            "await at module top level must be detected"
        );
        let wrapped = wrap_module("entry", &lowered.body, lowered.has_top_level_await);
        assert!(
            wrapped.contains("async function"),
            "wrapper must be `async function` when the body has top-level await: {wrapped}"
        );
        // The lowered await must still be there — this is what previously
        // crashed with `SyntaxError: Unexpected reserved word` because the
        // wrapper stayed a plain `function`.
        assert!(wrapped.contains("await"));
    }

    #[test]
    fn for_await_of_at_top_level_is_detected() {
        let lowered = lower("for await (const x of gen()) { use(x); }");
        assert!(lowered.has_top_level_await);
    }

    #[test]
    fn plain_module_without_await_stays_a_sync_wrapper() {
        let lowered = lower("export const x = 1;\nconsole.log(x);");
        assert!(!lowered.has_top_level_await);
        let wrapped = wrap_module("m", &lowered.body, lowered.has_top_level_await);
        assert!(
            !wrapped.contains("async function"),
            "must not gain `async` when there's no top-level await: {wrapped}"
        );
    }

    #[test]
    fn await_inside_a_nested_async_function_is_not_top_level_await() {
        // The nested function's own `async` covers its own `await` — the
        // *module* itself never suspends, so its wrapper must stay sync
        // (this is also what keeps `__pp.req()`'s synchronous-require
        // contract working for every module that merely *contains* async
        // code without awaiting anything at its own top level).
        let lowered = lower("async function f() { await g(); }\nexport { f };");
        assert!(
            !lowered.has_top_level_await,
            "await inside a nested async function must not count as top-level"
        );
    }

    #[test]
    fn await_inside_a_nested_arrow_function_is_not_top_level_await() {
        let lowered = lower("const f = async () => { await g(); };\nexport { f };");
        assert!(!lowered.has_top_level_await);
    }

    #[test]
    fn await_inside_an_if_block_at_top_level_is_still_top_level() {
        // Not inside any function — nesting in ordinary control flow doesn't
        // create a new async boundary the way a function body does.
        let lowered = lower("if (cond) { await ready(); }");
        assert!(lowered.has_top_level_await);
    }

    // Statement-level export DCE (PR-100 goals 33/36):
    // `keep_exports` drops provably-dead export declarations and getters.

    #[test]
    fn pruning_removes_an_unused_named_export_from_a_kept_module() {
        // The goal-36 regression shape: `used` is imported, `unused` is not —
        // the unused declaration must disappear from the emitted body.
        let lowered = lower_keep(
            "export const used = 1;\nexport const unused = \"PAYLOAD_MARKER\";",
            &["used"],
        );
        assert!(lowered.body.contains("const used = 1"), "{}", lowered.body);
        assert!(
            !lowered.body.contains("PAYLOAD_MARKER"),
            "dead export must be dropped: {}",
            lowered.body
        );
        // The surviving export still gets its live-binding getter.
        assert!(lowered.body.contains("__pp.live(exports,\"used\""));
        assert!(!lowered.body.contains("\"unused\""));
    }

    #[test]
    fn pruning_keeps_a_dead_export_referenced_elsewhere_in_the_module() {
        // `dead` is not exported on demand, but `used` reads it — dropping
        // the declaration would break the module. The getter alone goes.
        let lowered = lower_keep(
            "const dead = 42;\nexport { dead };\nexport const used = dead + 1;",
            &["used"],
        );
        assert!(lowered.body.contains("const dead = 42"), "{}", lowered.body);
        assert!(!lowered.body.contains("\"dead\""));
        assert!(lowered.body.contains("__pp.live(exports,\"used\""));
    }

    #[test]
    fn pruning_keeps_a_dead_export_with_side_effectful_init() {
        // `register()` runs at module-eval time — the export is dead but
        // the call's effect must survive.
        let lowered = lower_keep(
            "export const tag = register();\nexport const used = 1;",
            &["used"],
        );
        assert!(lowered.body.contains("register()"), "{}", lowered.body);
        assert!(!lowered.body.contains("\"tag\""));
    }

    #[test]
    fn pruning_drops_default_export_expression_when_pure() {
        let lowered = lower_keep(
            "export default { huge: true };\nexport const used = 1;",
            &["used"],
        );
        assert!(
            !lowered.body.contains("exports.default"),
            "{}",
            lowered.body
        );
        assert!(!lowered.body.contains("huge"), "{}", lowered.body);
    }

    #[test]
    fn pruning_keeps_default_export_expression_when_effectful() {
        // The assignment dies; the call must still run.
        let lowered = lower_keep("export default init();\nexport const used = 1;", &["used"]);
        assert!(
            !lowered.body.contains("exports.default"),
            "{}",
            lowered.body
        );
        assert!(lowered.body.contains("init();"), "{}", lowered.body);
    }

    #[test]
    fn pruning_keeps_class_with_static_block_even_when_dead() {
        let lowered = lower_keep(
            "export default class C { static { boot(); } }\nexport const used = 1;",
            &["used"],
        );
        assert!(lowered.body.contains("boot()"), "{}", lowered.body);
    }

    #[test]
    fn pruning_filters_export_list_getters() {
        let lowered = lower_keep("const a = 1; const b = 2;\nexport { a, b };", &["a"]);
        assert!(
            lowered.body.contains("__pp.live(exports,\"a\""),
            "{}",
            lowered.body
        );
        assert!(!lowered.body.contains("\"b\""), "{}", lowered.body);
    }

    #[test]
    fn pruning_reexport_with_no_live_specifiers_still_evaluates_target() {
        // `export { a } from './m'` with `a` dead: the getter goes, but the
        // target module must still be required — it may have side effects.
        let lowered = lower_keep("export { a } from './m';", &[]);
        assert!(lowered.body.contains("__pp.req(\"m\")"), "{}", lowered.body);
        assert!(!lowered.body.contains("__pp.live"), "{}", lowered.body);
    }

    #[test]
    fn no_keep_set_preserves_every_export() {
        // `None` (all non-optimizer paths) must not prune anything.
        let lowered = lower("export const used = 1;\nexport const unused = 2;");
        assert!(lowered.body.contains("__pp.live(exports,\"used\""));
        assert!(lowered.body.contains("\"unused\""));
    }
}
