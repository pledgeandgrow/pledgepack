//! Static import-graph checks driven by the build policy (CONTRACT §3–§4).
//!
//! ROADMAP goals 31 (capability graph check, PP-CAP-001), 32 (client secret
//! leak check, PP-SEC-001/PP-SEC-002), 33 (server/client boundary check,
//! PP-BND-001) and 41 (dependency capability report).
//!
//! The analysis is independent of the bundler's module graph on purpose: it
//! must see *server* modules (route handlers, actions) that never enter the
//! client bundle, and it must run before bundling so a client module that
//! imports `node:fs` produces a diagnostic instead of a resolution failure.
//!
//! Roots: every source file under `app/`, root/app `middleware.*`, and
//! every file matching `client_entries`. Imports are followed statically
//! (`import`, `export … from`, literal `import()` and `require()`); a
//! non-literal `import()` counts as the `eval` capability.

use crate::policy::{BuildPolicy, Diagnostic, Severity, capability_name, codes};
use globset::{Glob, GlobSet, GlobSetBuilder};
use oxc::allocator::Allocator;
use oxc::ast::ast::*;
use oxc::ast_visit::Visit;
use oxc::parser::Parser;
use oxc::span::SourceType;
use std::collections::{BTreeMap, BTreeSet, HashMap, VecDeque};
use std::path::{Path, PathBuf};

const SOURCE_EXTS: &[&str] = &["ts", "tsx", "js", "jsx", "mjs", "cjs", "mts", "cts"];

/// Node builtins that map to a capability (CONTRACT §3 vocabulary).
fn builtin_capability(spec: &str) -> Option<&'static str> {
    let s = spec.strip_prefix("node:").unwrap_or(spec);
    let base = s.split('/').next().unwrap_or(s);
    match base {
        "fs" => Some("fs"),
        "net" | "http" | "https" | "http2" | "dgram" | "tls" | "dns" => Some("net"),
        "child_process" | "worker_threads" | "cluster" => Some("process"),
        "vm" => Some("eval"),
        _ => None,
    }
}

/// `@pledgestack/db` (and subpaths) is the `db` capability.
fn is_db_spec(spec: &str) -> bool {
    spec == "@pledgestack/db" || spec.starts_with("@pledgestack/db/")
}

fn matches_marker(spec: &str, marker: &str) -> bool {
    spec == marker
        || spec
            .strip_prefix(marker)
            .is_some_and(|r| r.starts_with('/'))
}

fn is_bare(spec: &str) -> bool {
    !(spec.starts_with('.') || spec.starts_with('/') || Path::new(spec).is_absolute())
}

/// `@scope/name/sub` → `@scope/name`; `name/sub` → `name`.
fn package_name_of(spec: &str) -> String {
    let mut parts = spec.split('/');
    let first = parts.next().unwrap_or(spec);
    if first.starts_with('@') {
        match parts.next() {
            Some(second) => format!("{first}/{second}"),
            None => first.to_string(),
        }
    } else {
        first.to_string()
    }
}

/// Package name from a path inside `node_modules` (last occurrence).
fn package_name_from_path(path: &Path) -> Option<String> {
    let comps: Vec<String> = path
        .components()
        .map(|c| c.as_os_str().to_string_lossy().into_owned())
        .collect();
    let idx = comps.iter().rposition(|c| c == "node_modules")?;
    let first = comps.get(idx + 1)?;
    if first.starts_with('@') {
        Some(format!("{first}/{}", comps.get(idx + 2)?))
    } else {
        Some(first.clone())
    }
}

/// What one source file uses directly.
#[derive(Debug, Default, Clone)]
pub struct FileFacts {
    /// `(specifier, is_dynamic)` for literal imports/requires.
    pub imports: Vec<(String, bool)>,
    /// `import()` with a non-literal argument.
    pub dynamic_non_literal: bool,
    /// Global `fetch` / `WebSocket` referenced.
    pub uses_net_global: bool,
    /// Global `eval(` or `Function` / `new Function(`.
    pub uses_eval: bool,
    /// `process.env.NAME` / `import.meta.env.NAME`; `None` = computed access.
    pub env_refs: Vec<Option<String>>,
    /// ROADMAP-2 goal 167: hosts (`host` or `host:port`) of literal absolute
    /// URLs passed to the global `fetch` / `new WebSocket`.
    pub net_hosts: BTreeSet<String>,
    /// A reference to global `fetch` / `WebSocket` whose target is not a
    /// literal URL (or that is not a call at all): the host is unknown.
    pub net_unknown: bool,
    /// Hosts of literal absolute URLs passed as the first argument of a
    /// `.get(` / `.request(` member call (`https.get('https://x/')`); used
    /// when the module imports a `net` builtin.
    pub request_hosts: BTreeSet<String>,
}

/// Where a URL-ish expression points (goal 167).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum UrlTarget {
    /// An absolute URL with this `host` or `host:port` (default ports dropped).
    Host(String),
    /// A relative or non-network URL (`/api/x`, `data:`): no egress.
    Relative,
    /// Not known statically.
    Unknown,
}

/// Host of a URL given its known leading text. `complete` is false when
/// more (unknown) text follows `prefix`, so a host that runs to the end of
/// `prefix` is not trusted (`'https://api.x.com' + suffix`).
pub fn url_target(prefix: &str, complete: bool) -> UrlTarget {
    // WHATWG URL: for the special schemes handled here `\` is a separator
    // exactly like `/`, so `https://evil.com\@allowed.com/` goes to evil.com
    // and `/\evil.com` is protocol-relative (BUGS-2026-12-17 #7).
    let lower = prefix.to_ascii_lowercase().replace('\\', "/");
    let (rest, default_port) = if let Some(r) = lower.strip_prefix("https://") {
        (r, "443")
    } else if let Some(r) = lower.strip_prefix("wss://") {
        (r, "443")
    } else if let Some(r) = lower.strip_prefix("http://") {
        (r, "80")
    } else if let Some(r) = lower.strip_prefix("ws://") {
        (r, "80")
    } else if lower.starts_with("//") {
        return UrlTarget::Unknown; // protocol-relative: scheme unknown, host may be
    } else if ["https:", "wss:", "http:", "ws:"]
        .iter()
        .any(|s| lower.starts_with(s))
    {
        // `https:/evil.com`, `https:evil.com`: the host depends on the base.
        return UrlTarget::Unknown;
    } else if lower.starts_with('/')
        || lower.starts_with("./")
        || lower.starts_with("../")
        || lower.starts_with("data:")
        || lower.starts_with("blob:")
        || (complete && !lower.contains("://") && !lower.is_empty())
    {
        // Same origin, inline data, or a relative path.
        return UrlTarget::Relative;
    } else {
        return UrlTarget::Unknown;
    };
    let end = rest.find(['/', '?', '#']);
    let authority = match end {
        Some(i) => &rest[..i],
        None if complete => rest,
        None => return UrlTarget::Unknown,
    };
    let authority = authority.rsplit('@').next().unwrap_or(authority);
    let (host, port) = match authority.rsplit_once(':') {
        Some((h, p)) => (h, Some(p)),
        None => (authority, None),
    };
    let host_ok = !host.is_empty()
        && host.len() <= 253
        && host
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '.' || c == '-' || c == '_')
        && !host.starts_with('.')
        && !host.starts_with('-');
    if !host_ok {
        return UrlTarget::Unknown;
    }
    match port {
        None => UrlTarget::Host(host.to_string()),
        Some(p) if p == default_port => UrlTarget::Host(host.to_string()),
        Some(p) if !p.is_empty() && p.len() <= 5 && p.chars().all(|c| c.is_ascii_digit()) => {
            UrlTarget::Host(format!("{host}:{p}"))
        }
        Some(_) => UrlTarget::Unknown,
    }
}

/// Capability names for a module (or package) that uses `net`: one
/// `net:<host>` per detected host, plus bare `net` when some target is
/// unknown or no host was detected (goal 167).
pub fn net_capability_names(hosts: &BTreeSet<String>, unknown: bool) -> Vec<String> {
    let mut out = Vec::new();
    if unknown || hosts.is_empty() {
        out.push("net".to_string());
    }
    out.extend(hosts.iter().map(|h| format!("net:{h}")));
    out
}

/// Extract [`FileFacts`] from JS/TS source with Oxc.
pub fn scan_source(source: &str, path: &Path) -> FileFacts {
    let allocator = Allocator::default();
    let source_type = SourceType::from_path(path).unwrap_or_else(|_| SourceType::tsx());
    let ret = Parser::new(&allocator, source, source_type).parse();
    let semantic = oxc::semantic::SemanticBuilder::new()
        .with_check_syntax_error(false)
        .build(&ret.program);
    let scoping = semantic.semantic.scoping();
    let unresolved: BTreeSet<String> = scoping
        .root_unresolved_references()
        .keys()
        .map(|k| k.as_str().to_string())
        .collect();

    // Goal 167: `const API = 'https://…'` literals, so `fetch(API + '/x')`
    // resolves. A name declared twice with different values is dropped.
    struct Consts(HashMap<String, Option<(String, bool)>>);
    impl<'a> Visit<'a> for Consts {
        fn visit_variable_declaration(&mut self, it: &VariableDeclaration<'a>) {
            if it.kind == VariableDeclarationKind::Const {
                for d in &it.declarations {
                    if let BindingPattern::BindingIdentifier(id) = &d.id
                        && let Some(init) = &d.init
                        && let Some(p) = url_prefix(init, &HashMap::new())
                    {
                        let name = id.name.to_string();
                        match self.0.get(&name) {
                            Some(Some(old)) if *old != p => {
                                self.0.insert(name, None);
                            }
                            Some(_) => {}
                            None => {
                                self.0.insert(name, Some(p));
                            }
                        }
                    }
                }
            }
            oxc::ast_visit::walk::walk_variable_declaration(self, it);
        }
    }
    /// Known leading text of a string-valued expression and whether it is
    /// the whole value.
    fn url_prefix(
        e: &Expression<'_>,
        consts: &HashMap<String, (String, bool)>,
    ) -> Option<(String, bool)> {
        match e {
            Expression::StringLiteral(s) => Some((s.value.to_string(), true)),
            Expression::TemplateLiteral(t) => {
                let q = t.quasis.first()?;
                let text = q
                    .value
                    .cooked
                    .as_ref()
                    .map(|c| c.to_string())
                    .unwrap_or_else(|| q.value.raw.to_string());
                Some((text, t.expressions.is_empty()))
            }
            Expression::BinaryExpression(b)
                if b.operator == oxc::ast::ast::BinaryOperator::Addition =>
            {
                let (l, complete) = url_prefix(&b.left, consts)?;
                if !complete {
                    return Some((l, false));
                }
                match url_prefix(&b.right, consts) {
                    Some((r, rc)) => Some((l + &r, rc)),
                    None => Some((l, false)),
                }
            }
            Expression::ParenthesizedExpression(p) => url_prefix(&p.expression, consts),
            Expression::Identifier(id) => consts.get(id.name.as_str()).cloned(),
            _ => None,
        }
    }
    fn url_of(e: &Expression<'_>, consts: &HashMap<String, (String, bool)>) -> UrlTarget {
        // new URL(path, base) / new Request(url)
        if let Expression::NewExpression(n) = e
            && let Expression::Identifier(c) = &n.callee
            && matches!(c.name.as_str(), "URL" | "Request")
        {
            let first = n
                .arguments
                .first()
                .and_then(|a| a.as_expression())
                .map(|a| url_of(a, consts))
                .unwrap_or(UrlTarget::Unknown);
            let base = n
                .arguments
                .get(1)
                .and_then(|a| a.as_expression())
                .map(|a| url_of(a, consts));
            return match (first, base) {
                (UrlTarget::Relative, Some(b)) if c.name == "URL" => b,
                (f, _) => f,
            };
        }
        match url_prefix(e, consts) {
            Some((p, complete)) => url_target(&p, complete),
            None => UrlTarget::Unknown,
        }
    }

    struct V {
        consts: HashMap<String, (String, bool)>,
        /// `(global name, target)` of each `fetch(…)` / `new WebSocket(…)`.
        net_sites: Vec<(&'static str, UrlTarget)>,
        facts: FileFacts,
        process_env: Vec<Option<String>>,
        meta_env: Vec<Option<String>>,
        /// ROADMAP-2 goal 169: hidden code execution. `(global name the
        /// pattern relies on, description)`; counted only when that name is
        /// not shadowed by a local binding.
        hidden_eval: Vec<(&'static str, &'static str)>,
        /// Network access the call-site analysis cannot see: a network API
        /// reached through a global object (`globalThis.fetch`,
        /// `window.XMLHttpRequest`) or `navigator.sendBeacon`. `(global
        /// name it relies on)`; counted only when that name is not shadowed.
        hidden_net: Vec<&'static str>,
    }
    /// Network APIs: any use needs the `net` capability.
    const NET_GLOBALS: [&str; 4] = ["fetch", "WebSocket", "XMLHttpRequest", "EventSource"];
    /// Global objects through which `eval`/`Function` can be reached.
    const GLOBAL_OBJECTS: [&str; 4] = ["globalThis", "window", "self", "global"];
    fn global_object(e: &Expression<'_>) -> Option<&'static str> {
        match e {
            Expression::Identifier(id) => GLOBAL_OBJECTS
                .iter()
                .find(|g| **g == id.name.as_str())
                .copied(),
            _ => None,
        }
    }
    /// A string-like argument: literal, template or string concatenation.
    fn stringish(e: &Expression<'_>) -> bool {
        match e {
            Expression::StringLiteral(_) | Expression::TemplateLiteral(_) => true,
            Expression::BinaryExpression(b) => {
                b.operator == oxc::ast::ast::BinaryOperator::Addition
                    && (stringish(&b.left) || stringish(&b.right))
            }
            Expression::ParenthesizedExpression(p) => stringish(&p.expression),
            _ => false,
        }
    }
    fn lit(e: &Expression<'_>) -> Option<String> {
        match e {
            Expression::StringLiteral(s) => Some(s.value.to_string()),
            Expression::TemplateLiteral(t) if t.expressions.is_empty() => {
                t.quasis.first().map(|q| q.value.raw.to_string())
            }
            _ => None,
        }
    }
    fn is_process_env(e: &Expression<'_>) -> bool {
        matches!(e, Expression::StaticMemberExpression(m)
            if m.property.name == "env"
            && matches!(&m.object, Expression::Identifier(id) if id.name == "process"))
    }
    fn is_meta_env(e: &Expression<'_>) -> bool {
        matches!(e, Expression::StaticMemberExpression(m)
            if m.property.name == "env" && matches!(&m.object, Expression::ImportMeta(_)))
    }
    impl<'a> Visit<'a> for V {
        fn visit_import_declaration(&mut self, it: &ImportDeclaration<'a>) {
            if it.import_kind != ImportOrExportKind::Type {
                self.facts
                    .imports
                    .push((it.source.value.to_string(), false));
            }
        }
        fn visit_export_all_declaration(&mut self, it: &ExportAllDeclaration<'a>) {
            if it.export_kind != ImportOrExportKind::Type {
                self.facts
                    .imports
                    .push((it.source.value.to_string(), false));
            }
        }
        fn visit_export_named_declaration(&mut self, it: &ExportNamedDeclaration<'a>) {
            if let Some(s) = &it.source
                && it.export_kind != ImportOrExportKind::Type
            {
                self.facts.imports.push((s.value.to_string(), false));
            }
            oxc::ast_visit::walk::walk_export_named_declaration(self, it);
        }
        fn visit_import_expression(&mut self, it: &ImportExpression<'a>) {
            match lit(&it.source) {
                Some(s) => self.facts.imports.push((s, true)),
                None => self.facts.dynamic_non_literal = true,
            }
            oxc::ast_visit::walk::walk_import_expression(self, it);
        }
        fn visit_new_expression(&mut self, it: &NewExpression<'a>) {
            if let Expression::Identifier(c) = &it.callee
                && c.name == "WebSocket"
            {
                let t = it
                    .arguments
                    .first()
                    .and_then(|a| a.as_expression())
                    .map(|a| url_of(a, &self.consts))
                    .unwrap_or(UrlTarget::Unknown);
                self.net_sites.push(("WebSocket", t));
            }
            oxc::ast_visit::walk::walk_new_expression(self, it);
        }
        fn visit_call_expression(&mut self, it: &CallExpression<'a>) {
            // Goal 167: hosts of literal URLs passed to fetch / http(s).get.
            let first_url = || {
                it.arguments
                    .first()
                    .and_then(|a| a.as_expression())
                    .map(|a| url_of(a, &self.consts))
                    .unwrap_or(UrlTarget::Unknown)
            };
            match &it.callee {
                Expression::Identifier(c) if c.name == "fetch" => {
                    let t = first_url();
                    self.net_sites.push(("fetch", t));
                }
                Expression::StaticMemberExpression(m)
                    if matches!(m.property.name.as_str(), "get" | "request") =>
                {
                    if let UrlTarget::Host(h) = first_url() {
                        self.facts.request_hosts.insert(h);
                    }
                }
                _ => {}
            }
            // setTimeout("code") / setInterval(`code`) / window.setTimeout("...")
            let timer = match &it.callee {
                Expression::Identifier(c) => match c.name.as_str() {
                    "setTimeout" => Some("setTimeout"),
                    "setInterval" => Some("setInterval"),
                    _ => None,
                },
                Expression::StaticMemberExpression(m)
                    if global_object(&m.object).is_some()
                        && matches!(m.property.name.as_str(), "setTimeout" | "setInterval") =>
                {
                    global_object(&m.object)
                }
                _ => None,
            };
            if let Some(g) = timer
                && it
                    .arguments
                    .first()
                    .and_then(|a| a.as_expression())
                    .is_some_and(stringish)
            {
                self.hidden_eval.push((g, "timer with a string argument"));
            }
            if let Expression::Identifier(c) = &it.callee
                && c.name == "require"
                && let Some(arg) = it.arguments.first()
                && let Some(e) = arg.as_expression()
            {
                match lit(e) {
                    Some(s) => self.facts.imports.push((s, false)),
                    // `require("child_" + "process")`, `require(name)`: the
                    // target is unknown, exactly like a non-literal import().
                    None => self.facts.dynamic_non_literal = true,
                }
            }
            oxc::ast_visit::walk::walk_call_expression(self, it);
        }
        fn visit_static_member_expression(&mut self, it: &StaticMemberExpression<'a>) {
            // globalThis.eval / window.Function
            if let Some(g) = global_object(&it.object)
                && matches!(it.property.name.as_str(), "eval" | "Function")
            {
                self.hidden_eval
                    .push((g, "eval/Function through the global object"));
            }
            // globalThis.fetch / window.XMLHttpRequest: network access the
            // bare-identifier analysis would miss.
            if let Some(g) = global_object(&it.object)
                && NET_GLOBALS.contains(&it.property.name.as_str())
            {
                self.hidden_net.push(g);
            }
            if let Expression::Identifier(o) = &it.object
                && o.name == "navigator"
                && it.property.name == "sendBeacon"
            {
                self.hidden_net.push("navigator");
            }
            // x.constructor.constructor("code") — Function via the prototype chain
            if it.property.name == "constructor"
                && matches!(&it.object, Expression::StaticMemberExpression(m) if m.property.name == "constructor")
            {
                self.hidden_eval.push(("", "constructor.constructor"));
            }
            if is_process_env(&it.object) {
                self.process_env.push(Some(it.property.name.to_string()));
            } else if is_meta_env(&it.object) {
                self.meta_env.push(Some(it.property.name.to_string()));
            }
            oxc::ast_visit::walk::walk_static_member_expression(self, it);
        }
        fn visit_computed_member_expression(&mut self, it: &ComputedMemberExpression<'a>) {
            // globalThis["ev" + "al"], window[atob("...")], self["eval"]:
            // a global-object lookup by a computed or eval-like key.
            if let Some(g) = global_object(&it.object) {
                match lit(&it.expression) {
                    Some(k) if k == "eval" || k == "Function" => {
                        self.hidden_eval
                            .push((g, "eval/Function through the global object"));
                    }
                    Some(_) => {}
                    // A key built from strings or decoded at run time
                    // (`atob(...)`, `String.fromCharCode(...)`); a plain
                    // variable key (`window[name]`, common in polyfills)
                    // is not flagged.
                    None if stringish(&it.expression)
                        || matches!(&it.expression, Expression::CallExpression(_)) =>
                    {
                        self.hidden_eval.push((g, "encoded global lookup"))
                    }
                    None => {}
                }
            }
            if is_process_env(&it.object) {
                self.process_env.push(lit(&it.expression));
            } else if is_meta_env(&it.object) {
                self.meta_env.push(lit(&it.expression));
            }
            oxc::ast_visit::walk::walk_computed_member_expression(self, it);
        }
    }
    let mut consts = Consts(HashMap::new());
    consts.visit_program(&ret.program);
    let mut v = V {
        consts: consts
            .0
            .into_iter()
            .filter_map(|(k, v)| v.map(|v| (k, v)))
            .collect(),
        net_sites: Vec::new(),
        facts: FileFacts::default(),
        process_env: Vec::new(),
        meta_env: Vec::new(),
        hidden_eval: Vec::new(),
        hidden_net: Vec::new(),
    };
    v.visit_program(&ret.program);
    let mut facts = v.facts;
    let hidden_net = v.hidden_net.iter().any(|g| unresolved.contains(*g));
    let other_net = ["XMLHttpRequest", "EventSource"]
        .iter()
        .any(|g| unresolved.contains(*g));
    facts.uses_net_global =
        unresolved.contains("fetch") || unresolved.contains("WebSocket") || other_net || hidden_net;
    // No call-site target is known for these: the destination is unknown.
    if other_net || hidden_net {
        facts.net_unknown = true;
    }
    if facts.uses_net_global {
        // Every reference to the global must be a call site with a known
        // target; any other use (`fetch(url)`, `const f = fetch`) is unknown.
        let refs = scoping.root_unresolved_references();
        let n_refs: usize = ["fetch", "WebSocket"]
            .iter()
            .filter_map(|g| refs.iter().find(|(k, _)| k.as_str() == *g))
            .map(|(_, ids)| ids.len())
            .sum();
        let sites: Vec<&UrlTarget> = v
            .net_sites
            .iter()
            .filter(|(g, _)| unresolved.contains(*g))
            .map(|(_, t)| t)
            .collect();
        for t in &sites {
            match t {
                UrlTarget::Host(h) => {
                    facts.net_hosts.insert(h.clone());
                }
                UrlTarget::Relative => {}
                UrlTarget::Unknown => facts.net_unknown = true,
            }
        }
        if n_refs > sites.len() {
            facts.net_unknown = true;
        }
    }
    facts.uses_eval = unresolved.contains("eval")
        || unresolved.contains("Function")
        || v.hidden_eval.iter().any(|(g, _)| match *g {
            "" => true,
            "setTimeout" | "setInterval" => unresolved.contains(*g),
            g => unresolved.contains(g),
        });
    if unresolved.contains("process") {
        facts.env_refs.extend(v.process_env);
    }
    facts.env_refs.extend(v.meta_env);
    facts
}

#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
enum Owner {
    App,
    Package(String),
}

#[derive(Debug, Clone)]
enum Edge {
    Module(usize),
    /// Builtin or `@pledgestack/db` — a capability terminal.
    Capability {
        cap: &'static str,
        spec: String,
    },
    /// A server-only / secret marker import.
    Marker {
        spec: String,
        secret: bool,
    },
}

#[derive(Debug)]
struct Node {
    /// Display key: project-relative path (POSIX) or `node_modules/...`.
    key: String,
    owner: Owner,
    edges: Vec<(Edge, String)>,
    /// Capabilities used directly by this file (globals, env, eval).
    direct: BTreeMap<&'static str, String>,
    env_refs: Vec<Option<String>>,
    /// Goal 167: hosts this file contacts (literal URLs) when it uses `net`.
    hosts: BTreeSet<String>,
    /// This file uses `net` with a target that is not a literal URL.
    net_unknown: bool,
}

/// Inputs beyond the policy.
pub struct GraphInput<'a> {
    pub root: &'a Path,
    pub policy: &'a BuildPolicy,
    /// `(route path, project-relative route file)` from route discovery.
    pub routes: Vec<(String, String)>,
    /// Directories to never scan (the build output dir).
    pub exclude: Vec<PathBuf>,
    /// Facts of earlier runs (`pledge dev` live checks, goal 139): a file
    /// whose bytes are unchanged is not parsed again.
    pub cache: Option<&'a FactsCache>,
}

/// Content hash and facts of one file.
type CachedFacts = ([u8; 32], std::sync::Arc<FileFacts>);

/// Per-file [`FileFacts`] keyed by path and content hash, shared across
/// [`analyze`] runs so a rerun after an edit parses only the files that
/// changed (ROADMAP-2 goal 139).
#[derive(Debug, Default)]
pub struct FactsCache {
    entries: std::sync::Mutex<HashMap<PathBuf, CachedFacts>>,
    parsed: std::sync::atomic::AtomicUsize,
}

impl FactsCache {
    pub fn new() -> Self {
        Self::default()
    }

    /// How many files this cache has parsed so far (misses).
    pub fn parsed(&self) -> usize {
        self.parsed.load(std::sync::atomic::Ordering::Relaxed)
    }

    fn facts(&self, source: &str, path: &Path) -> std::sync::Arc<FileFacts> {
        let hash = *blake3::hash(source.as_bytes()).as_bytes();
        if let Ok(map) = self.entries.lock()
            && let Some((h, f)) = map.get(path)
            && *h == hash
        {
            return f.clone();
        }
        let f = std::sync::Arc::new(scan_source(source, path));
        self.parsed
            .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        if let Ok(mut map) = self.entries.lock() {
            map.insert(path.to_path_buf(), (hash, f.clone()));
        }
        f
    }
}

/// Result of the policy graph analysis.
#[derive(Debug, Default)]
pub struct GraphReport {
    pub diagnostics: Vec<Diagnostic>,
    /// Module key or package name → capability names it uses (CONTRACT §5
    /// `capabilities_report`, ROADMAP goal 41).
    pub capabilities_report: BTreeMap<String, Vec<String>>,
    /// Route path → effective grant of the route module (qualifiers kept).
    pub route_capabilities: BTreeMap<String, Vec<String>>,
    /// Number of modules analysed (app + package).
    pub modules_scanned: usize,
}

fn glob_set(globs: &[String]) -> GlobSet {
    let mut b = GlobSetBuilder::new();
    for g in globs {
        if let Ok(g) = Glob::new(g) {
            b.add(g);
        }
    }
    b.build().unwrap_or_else(|_| GlobSet::empty())
}

fn rel_key(root: &Path, path: &Path) -> String {
    let rel = path.strip_prefix(root).unwrap_or(path);
    crate::normalize_path(rel)
}

fn is_source_file(p: &Path) -> bool {
    let name = p.file_name().and_then(|n| n.to_str()).unwrap_or("");
    if name.ends_with(".d.ts") || name.ends_with(".d.mts") || name.ends_with(".d.cts") {
        return false;
    }
    p.extension()
        .and_then(|e| e.to_str())
        .is_some_and(|e| SOURCE_EXTS.contains(&e))
}

fn is_test_file(rel: &str) -> bool {
    rel.contains(".test.") || rel.contains(".spec.") || rel.split('/').any(|s| s == "__tests__")
}

/// Walk `dir` collecting source files (no symlinks, no node_modules).
fn walk(dir: &Path, exclude: &[PathBuf], out: &mut Vec<PathBuf>) {
    let Ok(rd) = std::fs::read_dir(dir) else {
        return;
    };
    let mut entries: Vec<_> = rd.flatten().collect();
    entries.sort_by_key(|e| e.file_name());
    for e in entries {
        let p = e.path();
        let Ok(ft) = e.file_type() else { continue };
        if ft.is_symlink() {
            continue;
        }
        if ft.is_dir() {
            let name = e.file_name();
            let name = name.to_string_lossy();
            if name == "node_modules" || name == ".git" || exclude.iter().any(|x| x == &p) {
                continue;
            }
            walk(&p, exclude, out);
        } else if is_source_file(&p) {
            out.push(p);
        }
    }
}

/// Run every policy graph check.
pub fn analyze(input: &GraphInput<'_>) -> GraphReport {
    analyze_with_aliases(input, Vec::new())
}

/// [`analyze`] with the config's aliases, which the build resolves imports
/// through: without them an aliased import (`@/server/db`) was not followed,
/// so what it reached was missing from every check.
pub fn analyze_with_aliases(
    input: &GraphInput<'_>,
    aliases: Vec<pledgepack_resolver::Alias>,
) -> GraphReport {
    let root = input
        .root
        .canonicalize()
        .unwrap_or_else(|_| input.root.to_path_buf());
    let policy = input.policy;
    let exclude: Vec<PathBuf> = input
        .exclude
        .iter()
        .map(|p| p.canonicalize().unwrap_or_else(|_| p.clone()))
        .collect();

    // ── Roots ──────────────────────────────────────────────────────────
    let client_globs = glob_set(&policy.client_entries);
    let server_globs = glob_set(&policy.server_only.patterns);
    let mut all_files = Vec::new();
    walk(&root, &exclude, &mut all_files);
    // Client entries may live in hidden/output dirs (`.pledge/client-entry.tsx`).
    for pat in &policy.client_entries {
        let first = pat.split('/').next().unwrap_or("");
        if !first.contains('*') && root.join(first).is_dir() {
            let dir = root.join(first);
            if exclude.contains(&dir.canonicalize().unwrap_or(dir.clone())) {
                walk(&dir, &[], &mut all_files);
            }
        }
    }
    let mut roots: Vec<PathBuf> = Vec::new();
    let mut client_roots: Vec<PathBuf> = Vec::new();
    for f in &all_files {
        let rel = rel_key(&root, f);
        let is_client = client_globs.is_match(&rel);
        let in_app = rel.starts_with("app/") && !is_test_file(&rel);
        let is_mw = rel.starts_with("middleware.") || rel.starts_with("app/middleware.");
        if is_client {
            client_roots.push(f.clone());
        }
        if is_client || in_app || is_mw || input.routes.iter().any(|(_, r)| r == &rel) {
            roots.push(f.clone());
        }
    }
    // CONTRACT-V3 §2: explicit client and server entries are roots too
    // (they usually live under `.pledge/gen/`, which `walk` may skip).
    for e in &policy.entries {
        let p = root.join(&e.file);
        if p.is_file() {
            let p = p.canonicalize().unwrap_or(p);
            client_roots.push(p.clone());
            roots.push(p);
        }
    }
    for e in policy.server_entries() {
        let p = root.join(&e.file);
        if p.is_file() {
            roots.push(p.canonicalize().unwrap_or(p));
        }
    }
    roots.sort();
    roots.dedup();
    client_roots.sort();
    client_roots.dedup();

    // ── Build the graph ────────────────────────────────────────────────
    let mut resolver = pledgepack_resolver::Resolver::new(
        root.clone(),
        [
            ".tsx", ".ts", ".jsx", ".js", ".mjs", ".cjs", ".mts", ".cts", ".json",
        ]
        .iter()
        .map(|s| s.to_string())
        .collect(),
        aliases,
    );
    resolver.use_tsconfig_paths();
    let mut nodes: Vec<Node> = Vec::new();
    let mut index: HashMap<PathBuf, usize> = HashMap::new();
    let mut queue: VecDeque<usize> = VecDeque::new();
    let mut paths: Vec<PathBuf> = Vec::new();

    let mut intern = |path: PathBuf,
                      owner: Owner,
                      nodes: &mut Vec<Node>,
                      paths: &mut Vec<PathBuf>,
                      queue: &mut VecDeque<usize>|
     -> usize {
        if let Some(&i) = index.get(&path) {
            return i;
        }
        let key = match &owner {
            Owner::App => rel_key(&root, &path),
            Owner::Package(name) => match path
                .components()
                .map(|c| c.as_os_str().to_string_lossy().into_owned())
                .collect::<Vec<_>>()
                .iter()
                .rposition(|c| c == "node_modules")
            {
                Some(_) => {
                    let s = crate::normalize_path(&path);
                    let at = s.rfind("node_modules/").unwrap_or(0);
                    s[at..].to_string()
                }
                None => format!("{name}:{}", rel_key(&root, &path)),
            },
        };
        let i = nodes.len();
        nodes.push(Node {
            key,
            owner,
            edges: Vec::new(),
            direct: BTreeMap::new(),
            env_refs: Vec::new(),
            hosts: BTreeSet::new(),
            net_unknown: false,
        });
        paths.push(path.clone());
        index.insert(path, i);
        queue.push_back(i);
        i
    };

    for r in &roots {
        intern(r.clone(), Owner::App, &mut nodes, &mut paths, &mut queue);
    }

    let secret_markers = &policy.secrets.markers;
    let all_markers: Vec<&String> = policy
        .server_only
        .markers
        .iter()
        .chain(secret_markers.iter())
        .collect();
    let public_prefix = policy.secrets.public_env_prefix.as_str();

    let facts_of = |path: &PathBuf| {
        let source = std::fs::read_to_string(path).ok()?;
        if source.len() > 8 * 1024 * 1024 {
            return None; // generated blobs: not analysed
        }
        Some(match input.cache {
            Some(c) => c.facts(&source, path),
            None => std::sync::Arc::new(scan_source(&source, path)),
        })
    };
    // Every file waiting is read and scanned at once, on all cores; the
    // graph itself grows in the same order as one file at a time.
    let mut ready = VecDeque::new();
    while let Some(i) = queue.pop_front() {
        if ready.is_empty() {
            use rayon::prelude::*;
            let waiting: Vec<&PathBuf> = std::iter::once(&i)
                .chain(&queue)
                .map(|&i| &paths[i])
                .collect();
            // The build's own threads: their stacks are deep enough for any source.
            ready.extend(crate::engine::on_deep_threads(None, || {
                waiting.into_par_iter().map(facts_of).collect::<Vec<_>>()
            }));
        }
        let path = paths[i].clone();
        let owner = nodes[i].owner.clone();
        let Some(facts) = ready.pop_front().flatten() else {
            continue;
        };
        if facts.uses_net_global {
            nodes[i].direct.insert("net", "fetch/WebSocket".into());
            nodes[i].hosts.extend(facts.net_hosts.iter().cloned());
            nodes[i].net_unknown |= facts.net_unknown;
        }
        if facts.uses_eval {
            nodes[i].direct.insert("eval", "eval/Function".into());
        }
        if facts.dynamic_non_literal {
            nodes[i]
                .direct
                .insert("eval", "import(<non-literal>)".into());
        }
        let env_cap = facts.env_refs.iter().any(|r| match r {
            None => true,
            Some(n) => n != "NODE_ENV" && !n.starts_with(public_prefix),
        });
        if env_cap {
            nodes[i].direct.insert("env", "process.env".into());
        }
        nodes[i].env_refs = facts.env_refs.clone();

        let mut seen_specs = BTreeSet::new();
        for (spec, _dynamic) in &facts.imports {
            if !seen_specs.insert(spec.clone()) {
                continue;
            }
            if let Some(m) = all_markers.iter().find(|m| matches_marker(spec, m)) {
                let secret = secret_markers.iter().any(|s| matches_marker(spec, s));
                nodes[i].edges.push((
                    Edge::Marker {
                        spec: (*m).clone(),
                        secret,
                    },
                    spec.clone(),
                ));
                continue;
            }
            if let Some(cap) = builtin_capability(spec) {
                if cap == "net" {
                    // Builtin sockets: hosts from `https.get('https://…')`,
                    // but other uses are not followed, so `net` stays.
                    nodes[i].hosts.extend(facts.request_hosts.iter().cloned());
                    nodes[i].net_unknown = true;
                }
                nodes[i].edges.push((
                    Edge::Capability {
                        cap,
                        spec: spec.clone(),
                    },
                    spec.clone(),
                ));
                continue;
            }
            if is_db_spec(spec) {
                nodes[i].edges.push((
                    Edge::Capability {
                        cap: "db",
                        spec: spec.clone(),
                    },
                    spec.clone(),
                ));
                continue;
            }
            if spec.starts_with("node:") {
                continue; // capability-free builtin (path, url, crypto …)
            }
            // `./x.ts?raw` ships the file's text: the same edge.
            let file_spec = spec.split('?').next().unwrap_or(spec);
            let Ok(resolved) = resolver.resolve(file_spec, &path) else {
                continue;
            };
            if !is_source_file(&resolved) {
                continue; // css, json, assets
            }
            let in_node_modules = resolved
                .components()
                .any(|c| c.as_os_str() == "node_modules");
            let target_owner = if !in_node_modules && resolved.starts_with(&root) {
                // Relative import inside a symlinked workspace package keeps
                // its owner; app code stays app code.
                match (&owner, is_bare(spec)) {
                    (Owner::Package(p), false) => Owner::Package(p.clone()),
                    (_, true)
                        if !spec.starts_with('@')
                            || !resolved.starts_with(root.join("node_modules")) =>
                    {
                        // tsconfig alias (`@/x`) resolving into the project.
                        Owner::App
                    }
                    _ => Owner::App,
                }
            } else if in_node_modules {
                Owner::Package(
                    package_name_from_path(&resolved).unwrap_or_else(|| package_name_of(spec)),
                )
            } else {
                // Outside the root (workspace symlink): package by specifier.
                match (&owner, is_bare(spec)) {
                    (Owner::Package(p), false) => Owner::Package(p.clone()),
                    _ => Owner::Package(package_name_of(spec)),
                }
            };
            let j = intern(resolved, target_owner, &mut nodes, &mut paths, &mut queue);
            nodes[i].edges.push((Edge::Module(j), spec.clone()));
        }
    }

    let mut report = GraphReport {
        modules_scanned: nodes.len(),
        ..Default::default()
    };

    // ── Grants ─────────────────────────────────────────────────────────
    let module_globs: Vec<(GlobSet, Vec<String>)> = policy
        .capabilities
        .modules
        .iter()
        .map(|(g, caps)| (glob_set(std::slice::from_ref(g)), caps.clone()))
        .collect();
    let grant_for = |n: &Node| -> Vec<String> {
        match &n.owner {
            Owner::App => {
                let mut caps: Vec<String> = module_globs
                    .iter()
                    .filter(|(g, _)| g.is_match(&n.key))
                    .flat_map(|(_, c)| c.iter().cloned())
                    .collect();
                if caps.is_empty() && !module_globs.iter().any(|(g, _)| g.is_match(&n.key)) {
                    caps = policy.capabilities.default_app.clone();
                }
                caps.sort();
                caps.dedup();
                caps
            }
            Owner::Package(name) => policy
                .capabilities
                .packages
                .get(name)
                .cloned()
                .unwrap_or_else(|| policy.capabilities.default_package.clone()),
        }
    };
    let granted = |n: &Node, cap: &str| grant_for(n).iter().any(|g| capability_name(g) == cap);

    // ── Route assignment ───────────────────────────────────────────────
    let mut route_of_root: BTreeMap<usize, String> = BTreeMap::new();
    let mut routes_sorted = input.routes.clone();
    routes_sorted.sort();
    for (route, file) in &routes_sorted {
        if let Some((i, _)) = nodes
            .iter()
            .enumerate()
            .find(|(_, n)| n.owner == Owner::App && &n.key == file)
        {
            route_of_root.entry(i).or_insert_with(|| route.clone());
            report
                .route_capabilities
                .insert(route.clone(), grant_for(&nodes[i]));
        }
    }
    // v2 client entries name their routes.
    for e in &policy.entries {
        if let Some(route) = e.routes.first()
            && let Some((i, _)) = nodes
                .iter()
                .enumerate()
                .find(|(_, n)| n.owner == Owner::App && n.key == e.file)
        {
            route_of_root.entry(i).or_insert_with(|| route.clone());
        }
    }
    // Every module reachable from a route file inherits the first route.
    let mut route_of: HashMap<usize, String> = HashMap::new();
    for (&ri, route) in &route_of_root {
        let mut stack = vec![ri];
        while let Some(i) = stack.pop() {
            if route_of.contains_key(&i) && i != ri {
                continue;
            }
            route_of.entry(i).or_insert_with(|| route.clone());
            for (e, _) in &nodes[i].edges {
                if let Edge::Module(j) = e
                    && nodes[*j].owner == Owner::App
                    && !route_of.contains_key(j)
                {
                    stack.push(*j);
                }
            }
        }
    }

    // ── PP-CAP-001: app modules (transitive through app code) ─────────
    // reach[i][cap] = shortest chain (node indices) + terminal spec.
    let app_reach = |start: usize| -> BTreeMap<&'static str, (Vec<usize>, String)> {
        let mut out: BTreeMap<&'static str, (Vec<usize>, String)> = BTreeMap::new();
        let mut prev: HashMap<usize, usize> = HashMap::new();
        let mut seen = BTreeSet::from([start]);
        let mut q = VecDeque::from([start]);
        let chain_to = |i: usize, prev: &HashMap<usize, usize>| {
            let mut c = vec![i];
            let mut cur = i;
            while let Some(&p) = prev.get(&cur) {
                c.push(p);
                cur = p;
            }
            c.reverse();
            c
        };
        while let Some(i) = q.pop_front() {
            for (cap, ev) in &nodes[i].direct {
                out.entry(cap)
                    .or_insert_with(|| (chain_to(i, &prev), ev.clone()));
            }
            for (e, _) in &nodes[i].edges {
                match e {
                    Edge::Capability { cap, spec } => {
                        out.entry(cap)
                            .or_insert_with(|| (chain_to(i, &prev), spec.clone()));
                    }
                    Edge::Module(j) if nodes[*j].owner == Owner::App && seen.insert(*j) => {
                        prev.insert(*j, i);
                        q.push_back(*j);
                    }
                    _ => {}
                }
            }
        }
        out
    };

    let app_nodes: Vec<usize> = (0..nodes.len())
        .filter(|&i| nodes[i].owner == Owner::App)
        .collect();
    // Goal 167 (v2 policies): `net` is reported per host. Hosts of every
    // app module reachable through app code (the same walk as `app_reach`).
    let qualify = policy.is_v2();
    let app_net = |start: usize| -> (BTreeSet<String>, bool) {
        let mut hosts = BTreeSet::new();
        let mut unknown = false;
        let mut seen = BTreeSet::from([start]);
        let mut q = VecDeque::from([start]);
        while let Some(i) = q.pop_front() {
            hosts.extend(nodes[i].hosts.iter().cloned());
            unknown |= nodes[i].net_unknown;
            for (e, _) in &nodes[i].edges {
                if let Edge::Module(j) = e
                    && nodes[*j].owner == Owner::App
                    && seen.insert(*j)
                {
                    q.push_back(*j);
                }
            }
        }
        (hosts, unknown)
    };
    let mut reach_cache: HashMap<usize, BTreeMap<&'static str, (Vec<usize>, String)>> =
        HashMap::new();
    for &i in &app_nodes {
        reach_cache.insert(i, app_reach(i));
    }
    // violations[cap] = set of app nodes that reach cap without a grant
    let mut violations: BTreeMap<&'static str, BTreeSet<usize>> = BTreeMap::new();
    for &i in &app_nodes {
        let reach = &reach_cache[&i];
        let caps: Vec<String> = if qualify && reach.contains_key("net") {
            let (hosts, unknown) = app_net(i);
            let mut c: Vec<String> = reach
                .keys()
                .filter(|c| **c != "net")
                .map(|c| c.to_string())
                .collect();
            c.extend(net_capability_names(&hosts, unknown));
            c.sort();
            c
        } else {
            reach.keys().map(|c| c.to_string()).collect()
        };
        if !caps.is_empty() {
            report
                .capabilities_report
                .insert(nodes[i].key.clone(), caps);
        }
        for cap in reach.keys() {
            if !granted(&nodes[i], cap) {
                violations.entry(cap).or_default().insert(i);
            }
        }
    }
    // Report only the topmost violators: a module whose (app) importers
    // don't also violate; everything below is covered by its chain.
    let mut importers: HashMap<usize, Vec<usize>> = HashMap::new();
    for &i in &app_nodes {
        for (e, _) in &nodes[i].edges {
            if let Edge::Module(j) = e
                && nodes[*j].owner == Owner::App
            {
                importers.entry(*j).or_default().push(i);
            }
        }
    }
    for (cap, set) in &violations {
        let mut ordered: Vec<usize> = set.iter().copied().collect();
        ordered.sort_by(|a, b| nodes[*a].key.cmp(&nodes[*b].key));
        let mut covered: BTreeSet<usize> = BTreeSet::new();
        let tops: Vec<usize> = ordered
            .iter()
            .copied()
            .filter(|i| {
                !importers
                    .get(i)
                    .is_some_and(|imps| imps.iter().any(|p| set.contains(p)))
            })
            .collect();
        let mut report_one = |i: usize, covered: &mut BTreeSet<usize>| {
            let (chain, terminal) = reach_cache[&i][cap].clone();
            for c in &chain {
                covered.insert(*c);
            }
            // everything reachable from i via app edges that also violates
            let mut st = vec![i];
            while let Some(k) = st.pop() {
                if !covered.insert(k) && k != i {
                    continue;
                }
                for (e, _) in &nodes[k].edges {
                    if let Edge::Module(j) = e
                        && set.contains(j)
                        && !covered.contains(j)
                    {
                        st.push(*j);
                    }
                }
            }
            let mut import_chain: Vec<String> =
                chain.iter().map(|c| nodes[*c].key.clone()).collect();
            if terminal.contains(':')
                || builtin_capability(&terminal).is_some()
                || is_db_spec(&terminal)
            {
                import_chain.push(terminal.clone());
            }
            let m = nodes[i].key.clone();
            let mut d = Diagnostic::new(
                codes::CAPABILITY,
                Severity::Error,
                format!("module {m} uses capability {cap}, which is not granted"),
            );
            d.module = Some(m);
            d.capability = Some(cap.to_string());
            d.import_chain = import_chain;
            d.route = route_of.get(&i).cloned();
            report.diagnostics.push(d);
        };
        for &i in &tops {
            report_one(i, &mut covered);
        }
        for &i in &ordered {
            if !covered.contains(&i) {
                report_one(i, &mut covered);
            }
        }
    }

    // ── PP-CAP-001: packages (each against its own grant) ─────────────
    let mut pkg_uses: BTreeMap<String, BTreeMap<&'static str, (String, String)>> = BTreeMap::new();
    let mut pkg_net: BTreeMap<String, (BTreeSet<String>, bool)> = BTreeMap::new();
    for n in &nodes {
        if let Owner::Package(name) = &n.owner {
            let net = pkg_net.entry(name.clone()).or_default();
            net.0.extend(n.hosts.iter().cloned());
            net.1 |= n.net_unknown;
            let entry = pkg_uses.entry(name.clone()).or_default();
            for (cap, ev) in &n.direct {
                entry
                    .entry(cap)
                    .or_insert_with(|| (n.key.clone(), ev.clone()));
            }
            for (e, _) in &n.edges {
                if let Edge::Capability { cap, spec } = e {
                    entry
                        .entry(cap)
                        .or_insert_with(|| (n.key.clone(), spec.clone()));
                }
            }
        }
    }
    for (name, uses) in &pkg_uses {
        if uses.is_empty() {
            continue;
        }
        let mut names: Vec<String> = uses
            .keys()
            .filter(|c| !qualify || **c != "net")
            .map(|c| c.to_string())
            .collect();
        if qualify && uses.contains_key("net") {
            let (hosts, unknown) = &pkg_net[name];
            names.extend(net_capability_names(hosts, *unknown));
            names.sort();
        }
        report.capabilities_report.insert(name.clone(), names);
        let probe = Node {
            key: name.clone(),
            owner: Owner::Package(name.clone()),
            edges: Vec::new(),
            direct: BTreeMap::new(),
            env_refs: Vec::new(),
            hosts: BTreeSet::new(),
            net_unknown: false,
        };
        for (cap, (module_key, terminal)) in uses {
            if granted(&probe, cap) {
                continue;
            }
            let mut d = Diagnostic::new(
                codes::CAPABILITY,
                Severity::Error,
                format!("package {name} uses capability {cap}, which is not granted"),
            );
            d.module = Some(name.clone());
            d.capability = Some(cap.to_string());
            d.import_chain = vec![module_key.clone(), terminal.clone()];
            report.diagnostics.push(d);
        }
    }

    // ── Client graph: PP-BND-001, PP-SEC-001, PP-SEC-002 ──────────────
    let client_root_ids: Vec<usize> = client_roots
        .iter()
        .filter_map(|p| index_of(&nodes, &root, p))
        .collect();
    let mut prev: HashMap<usize, usize> = HashMap::new();
    let mut seen: BTreeSet<usize> = client_root_ids.iter().copied().collect();
    let mut q: VecDeque<usize> = client_root_ids.iter().copied().collect();
    let chain_of = |i: usize, prev: &HashMap<usize, usize>| -> Vec<String> {
        let mut c = vec![nodes[i].key.clone()];
        let mut cur = i;
        while let Some(&p) = prev.get(&cur) {
            c.push(nodes[p].key.clone());
            cur = p;
        }
        c.reverse();
        c
    };
    let route_for_chain = |i: usize, prev: &HashMap<usize, usize>| -> Option<String> {
        let mut cur = i;
        loop {
            if let Some(r) = route_of_root.get(&cur) {
                return Some(r.clone());
            }
            match prev.get(&cur) {
                Some(&p) => cur = p,
                None => return route_of.get(&i).cloned(),
            }
        }
    };
    let mut reported_markers: BTreeSet<(usize, String)> = BTreeSet::new();
    // PP-BND-002 (CONTRACT-V3 §3): server entries that are server-only —
    // every id except `server:route:*`, whose page module is also the
    // source of its route's hydration code — and not a client entry file.
    let client_entry_files: BTreeSet<&str> =
        policy.entries.iter().map(|e| e.file.as_str()).collect();
    let server_only_entries: BTreeMap<&str, &str> = policy
        .server_entries()
        .iter()
        .filter(|e| !e.id.starts_with("server:route:"))
        .filter(|e| !client_entry_files.contains(e.file.as_str()))
        .map(|e| (e.file.as_str(), e.id.as_str()))
        .collect();
    while let Some(i) = q.pop_front() {
        let n = &nodes[i];
        if n.owner == Owner::App
            && !client_root_ids.contains(&i)
            && let Some(id) = server_only_entries.get(n.key.as_str())
        {
            let chain = chain_of(i, &prev);
            let mut d = Diagnostic::new(
                codes::SERVER_ENTRY_IN_CLIENT,
                Severity::Error,
                format!(
                    "server entry {} ({id}) is reachable from client entry {}",
                    n.key, chain[0]
                ),
            );
            d.module = Some(n.key.clone());
            d.import_chain = chain;
            // The route is the client entry's, not the server entry's own.
            let mut top = i;
            while let Some(&p) = prev.get(&top) {
                top = p;
            }
            d.route = route_of_root
                .get(&top)
                .cloned()
                .or_else(|| route_for_chain(i, &prev));
            report.diagnostics.push(d);
            continue;
        }
        // Server-only module pulled into the client graph: stop here.
        if n.owner == Owner::App && server_globs.is_match(&n.key) && !client_root_ids.contains(&i) {
            let mut d = Diagnostic::new(
                codes::BOUNDARY,
                Severity::Error,
                format!(
                    "server-only module {} is reachable from client entry {}",
                    n.key,
                    chain_of(i, &prev)[0]
                ),
            );
            d.module = Some(n.key.clone());
            d.import_chain = chain_of(i, &prev);
            d.route = route_for_chain(i, &prev);
            report.diagnostics.push(d);
            continue;
        }
        if n.owner == Owner::App {
            for r in &n.env_refs {
                let leak = match r {
                    None => Some("<computed>".to_string()),
                    Some(name) if name != "NODE_ENV" && !name.starts_with(public_prefix) => {
                        Some(name.clone())
                    }
                    _ => None,
                };
                if let Some(var) = leak {
                    let mut d = Diagnostic::new(
                        codes::SECRET_ENV,
                        Severity::Error,
                        format!(
                            "client module {} references env var {var}, which is not {public_prefix}-prefixed",
                            n.key
                        ),
                    );
                    d.module = Some(n.key.clone());
                    d.import_chain = chain_of(i, &prev);
                    d.route = route_for_chain(i, &prev);
                    report.diagnostics.push(d);
                }
            }
        }
        for (e, spec) in &n.edges {
            match e {
                Edge::Marker {
                    spec: marker,
                    secret,
                } => {
                    if !reported_markers.insert((i, marker.clone())) {
                        continue;
                    }
                    let (code, what) = if *secret {
                        (codes::SECRET_MODULE, "secret marker")
                    } else {
                        (codes::BOUNDARY, "server-only marker")
                    };
                    let mut chain = chain_of(i, &prev);
                    chain.push(spec.clone());
                    let mut d = Diagnostic::new(
                        code,
                        Severity::Error,
                        format!(
                            "{what} {spec} is reachable from client entry {} via {}",
                            chain[0], n.key
                        ),
                    );
                    d.module = Some(n.key.clone());
                    d.import_chain = chain;
                    d.route = route_for_chain(i, &prev);
                    report.diagnostics.push(d);
                }
                Edge::Module(j) => {
                    if seen.insert(*j) {
                        prev.insert(*j, i);
                        q.push_back(*j);
                    }
                }
                Edge::Capability { .. } => {}
            }
        }
    }
    // A non-public env read in client code is one problem (PP-SEC-002), not
    // also an ungranted `env` capability: drop the duplicate PP-CAP-001.
    let leaked: BTreeSet<String> = report
        .diagnostics
        .iter()
        .filter(|d| d.code == codes::SECRET_ENV)
        .filter_map(|d| d.module.clone())
        .collect();
    report.diagnostics.retain(|d| {
        !(d.code == codes::CAPABILITY
            && d.capability.as_deref() == Some("env")
            && d.module.as_ref().is_some_and(|m| leaked.contains(m)))
    });
    // ── Source positions and code frames (goal 138) ───────────────────
    let mut sources: HashMap<String, Option<String>> = HashMap::new();
    for d in &mut report.diagnostics {
        locate(d, &nodes, &root, &mut sources);
    }
    report
}

/// Point a graph diagnostic at the source text that causes it (ROADMAP-2
/// goal 138): the import of the next module in its chain, the env read,
/// or the call that uses the capability. Sets `file`, `line`, `column` and
/// `frame` (dropped again in v1 documents); leaves the diagnostic alone
/// when the text cannot be found.
fn locate(
    d: &mut Diagnostic,
    nodes: &[Node],
    root: &Path,
    sources: &mut HashMap<String, Option<String>>,
) {
    // PP-BND-001/002 name the server module in `file` (CONTRACT-V3 §3);
    // the offending import is in another file, so they keep that shape.
    if d.code == codes::BOUNDARY && !d.message.contains(" marker ")
        || d.code == codes::SERVER_ENTRY_IN_CLIENT
    {
        return;
    }
    let chain = &d.import_chain;
    let (file, needles): (String, Vec<String>) = if d.code == codes::SECRET_ENV {
        let Some(m) = d.module.clone() else { return };
        let var = d
            .message
            .split("env var ")
            .nth(1)
            .and_then(|r| r.split(',').next())
            .unwrap_or("");
        let mut n = vec![format!("env.{var}"), format!("env[\"{var}\"]")];
        n.extend(["process.env".to_string(), "import.meta.env".to_string()]);
        (m, n)
    } else if chain.is_empty() {
        return;
    } else {
        let k = d
            .module
            .as_ref()
            .and_then(|m| chain.iter().position(|c| c == m))
            .unwrap_or(0);
        let (from, to) = if k + 1 < chain.len() {
            (k, k + 1)
        } else if k > 0 {
            (k - 1, k)
        } else {
            // Only the module itself: a direct use (fetch, eval, env).
            let ev: &[&str] = match d.capability.as_deref().map(capability_name) {
                Some("net") => &["fetch(", "WebSocket(", "fetch"],
                Some("eval") => &["eval(", "Function("],
                Some("env") => &["process.env", "import.meta.env"],
                _ => &[],
            };
            let needles: Vec<String> = ev.iter().map(|s| s.to_string()).collect();
            if needles.is_empty() {
                return;
            }
            let file = chain[0].clone();
            return place(d, &file, &needles, root, sources);
        };
        let file = chain[from].clone();
        let target = &chain[to];
        let mut needles = Vec::new();
        if let Some(n) = nodes.iter().find(|n| n.key == file) {
            for (e, spec) in &n.edges {
                let hit = match e {
                    Edge::Module(j) => nodes[*j].key == *target,
                    Edge::Capability { spec: s, .. } => s == target,
                    Edge::Marker { spec: s, .. } => s == target,
                };
                if hit && !needles.contains(spec) {
                    needles.push(spec.clone());
                }
            }
        }
        if needles.is_empty() {
            needles.push(target.clone());
        }
        let quoted: Vec<String> = needles
            .iter()
            .flat_map(|n| [format!("'{n}'"), format!("\"{n}\""), format!("`{n}`")])
            .collect();
        (file, quoted)
    };
    place(d, &file, &needles, root, sources);
}

/// Set `d`'s position to the first of `needles` found in `file`.
fn place(
    d: &mut Diagnostic,
    file: &str,
    needles: &[String],
    root: &Path,
    sources: &mut HashMap<String, Option<String>>,
) {
    let Some(src) = sources
        .entry(file.to_string())
        .or_insert_with(|| {
            std::fs::read(root.join(file))
                .ok()
                .map(|b| String::from_utf8_lossy(&b).replace("\r\n", "\n"))
        })
        .as_ref()
    else {
        return;
    };
    let Some(at) = needles.iter().find_map(|n| src.find(n.as_str())) else {
        return;
    };
    let before = &src[..at];
    let line = before.matches('\n').count() as u32 + 1;
    let column = before.rsplit('\n').next().unwrap_or("").chars().count() as u32 + 1;
    *d = d.clone().with_location(file, src, line, column);
}

fn index_of(nodes: &[Node], root: &Path, p: &Path) -> Option<usize> {
    let key = rel_key(root, p);
    nodes
        .iter()
        .position(|n| n.owner == Owner::App && n.key == key)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::policy::BuildPolicy;

    fn write(root: &Path, rel: &str, body: &str) {
        let p = root.join(rel);
        std::fs::create_dir_all(p.parent().unwrap()).unwrap();
        std::fs::write(p, body).unwrap();
    }

    fn policy() -> BuildPolicy {
        BuildPolicy::parse(include_str!(
            "../../../tests/fixtures/contract/build-policy.json"
        ))
        .unwrap()
    }

    /// An import through a config alias is followed like the build does:
    /// what it reaches counts for the page that imports it.
    #[test]
    fn a_config_alias_is_followed() {
        let t = tempfile::tempdir().unwrap();
        let root = t.path();
        write(
            root,
            "app/orders/page.ts",
            "import { r } from '~srv/run';\nexport { r };\n",
        );
        write(
            root,
            "lib/run.ts",
            "import { exec } from 'node:child_process';\nexport const r = exec;\n",
        );
        let p = policy();
        let input = GraphInput {
            root,
            policy: &p,
            routes: vec![("/orders".into(), "app/orders/page.ts".into())],
            exclude: vec![],
            cache: None,
        };
        let seen = |r: &GraphReport| r.modules_scanned;
        assert_eq!(seen(&analyze(&input)), 1);
        let alias = pledgepack_resolver::Alias {
            from: "~srv".into(),
            to: root.join("lib").to_string_lossy().into_owned(),
        };
        let report = analyze_with_aliases(&input, vec![alias]);
        assert_eq!(seen(&report), 2);
        assert!(!report.diagnostics.is_empty(), "exec is not granted");
    }

    fn run(root: &Path, routes: &[(&str, &str)]) -> GraphReport {
        let p = policy();
        analyze(&GraphInput {
            root,
            policy: &p,
            routes: routes
                .iter()
                .map(|(a, b)| (a.to_string(), b.to_string()))
                .collect(),
            exclude: vec![],
            cache: None,
        })
    }

    fn codes_of(r: &GraphReport) -> Vec<&str> {
        r.diagnostics.iter().map(|d| d.code.as_str()).collect()
    }

    #[test]
    fn scan_source_finds_imports_globals_and_env() {
        let f = scan_source(
            r#"import fs from "node:fs";
export * from "./a";
import type { T } from "./types";
const m = await import("./lazy");
const n = await import(name);
require("child_process");
fetch("/x");
const k = process.env.SECRET_KEY + process.env.PUBLIC_URL + process.env[x];
new Function("return 1");
"#,
            Path::new("x.ts"),
        );
        let specs: Vec<&str> = f.imports.iter().map(|(s, _)| s.as_str()).collect();
        assert_eq!(specs, ["node:fs", "./a", "./lazy", "child_process"]);
        assert!(f.dynamic_non_literal && f.uses_net_global && f.uses_eval);
        assert_eq!(
            f.env_refs,
            vec![Some("SECRET_KEY".into()), Some("PUBLIC_URL".into()), None]
        );
    }

    #[test]
    fn local_fetch_binding_is_not_the_global() {
        let f = scan_source("const fetch = () => 1; fetch();", Path::new("x.ts"));
        assert!(!f.uses_net_global);
    }

    /// ROADMAP goal 31 / CONTRACT §4 example: page → lib → node:fs.
    /// Goal 139: with a [`FactsCache`] a rerun parses only changed files,
    /// and the result is the same as a full run.
    #[test]
    fn facts_cache_reparses_only_changed_files() {
        let t = tempfile::tempdir().unwrap();
        write(
            t.path(),
            "app/orders/page.ts",
            "import { r } from '../../lib/report';\nexport default r;\n",
        );
        write(t.path(), "lib/report.ts", "export const r = 1;\n");
        write(t.path(), "lib/other.ts", "export const o = 2;\n");
        let p = policy();
        let cache = FactsCache::new();
        let go = |cache: Option<&FactsCache>| {
            analyze(&GraphInput {
                root: t.path(),
                policy: &p,
                routes: vec![("/orders".into(), "app/orders/page.ts".into())],
                exclude: vec![],
                cache,
            })
        };
        assert!(go(Some(&cache)).diagnostics.is_empty());
        let first = cache.parsed();
        assert!(first >= 2, "{first}");
        assert!(go(Some(&cache)).diagnostics.is_empty());
        assert_eq!(cache.parsed(), first, "unchanged files were parsed again");
        write(
            t.path(),
            "lib/report.ts",
            "import fs from 'node:fs';\nexport const r = fs.readFileSync;\n",
        );
        let r = go(Some(&cache));
        assert_eq!(cache.parsed(), first + 1, "only the edited file is parsed");
        assert_eq!(codes_of(&r), ["PP-CAP-001"]);
        assert_eq!(r.diagnostics, go(None).diagnostics);
    }

    /// Goal 138: graph diagnostics point at the line that causes them —
    /// the import leading on in the chain, the env read, the direct call —
    /// with a code frame.
    #[test]
    fn graph_diagnostics_carry_positions_and_code_frames() {
        let t = tempfile::tempdir().unwrap();
        write(
            t.path(),
            "app/orders/page.ts",
            "// orders\nimport { r } from '../../lib/report';\nexport default r;\n",
        );
        write(
            t.path(),
            "lib/report.ts",
            "import fs from 'node:fs';\nexport const r = fs.readFileSync;\n",
        );
        write(
            t.path(),
            "app/misc/page.ts",
            "export default 1;\n  eval('1');\n",
        );
        write(
            t.path(),
            "app/shop/cart.client.tsx",
            "import { q } from '../../lib/db.server';\nimport '@pledgestack/secret';\nconst k =\n  process.env.API_KEY;\nexport { q, k };\n",
        );
        write(t.path(), "lib/db.server.ts", "export const q = 1;\n");
        let r = run(
            t.path(),
            &[
                ("/orders", "app/orders/page.ts"),
                ("/misc", "app/misc/page.ts"),
            ],
        );
        let by = |code: &str, module: &str| {
            r.diagnostics
                .iter()
                .find(|d| d.code == code && d.module.as_deref() == Some(module))
                .unwrap_or_else(|| panic!("no {code} for {module}: {:#?}", r.diagnostics))
                .clone()
        };
        let pos = |d: &Diagnostic| (d.file.clone().unwrap_or_default(), d.line, d.column);
        let cap = by("PP-CAP-001", "app/orders/page.ts");
        assert_eq!(pos(&cap), ("app/orders/page.ts".into(), Some(2), Some(19)));
        assert_eq!(
            cap.frame.as_deref(),
            Some(
                "  1 | // orders\n> 2 | import { r } from '../../lib/report';\n    |                   ^"
            )
        );
        let eval = by("PP-CAP-001", "app/misc/page.ts");
        assert_eq!(pos(&eval), ("app/misc/page.ts".into(), Some(2), Some(3)));
        // Boundary diagnostics keep `file` = the server module, no position.
        let bnd = by("PP-BND-001", "lib/db.server.ts");
        assert_eq!(pos(&bnd), (String::new(), None, None));
        let sec = by("PP-SEC-001", "app/shop/cart.client.tsx");
        assert_eq!(
            pos(&sec),
            ("app/shop/cart.client.tsx".into(), Some(2), Some(8))
        );
        let env = by("PP-SEC-002", "app/shop/cart.client.tsx");
        assert_eq!(
            pos(&env),
            ("app/shop/cart.client.tsx".into(), Some(4), Some(11))
        );
        for d in r.diagnostics.iter().filter(|d| d.code != "PP-BND-001") {
            assert!(
                d.frame.as_deref().is_some_and(|f| f.contains('^')),
                "{d:#?}"
            );
        }
    }

    #[test]
    fn capability_check_reports_ungranted_fs_with_import_chain() {
        let t = tempfile::tempdir().unwrap();
        write(
            t.path(),
            "app/orders/page.ts",
            "import { r } from '../../lib/report';\nexport default r;\n",
        );
        write(
            t.path(),
            "lib/report.ts",
            "import fs from 'node:fs';\nexport const r = fs.readFileSync;\n",
        );
        let r = run(t.path(), &[("/orders", "app/orders/page.ts")]);
        assert_eq!(codes_of(&r), ["PP-CAP-001"], "{:#?}", r.diagnostics);
        let d = &r.diagnostics[0];
        assert_eq!(d.module.as_deref(), Some("app/orders/page.ts"));
        assert_eq!(d.capability.as_deref(), Some("fs"));
        assert_eq!(
            d.import_chain,
            ["app/orders/page.ts", "lib/report.ts", "node:fs"]
        );
        assert_eq!(d.route.as_deref(), Some("/orders"));
        assert_eq!(
            d.message,
            "module app/orders/page.ts uses capability fs, which is not granted"
        );
    }

    #[test]
    fn granted_capabilities_pass_and_are_reported() {
        let t = tempfile::tempdir().unwrap();
        write(
            t.path(),
            "app/orders/page.ts",
            "import { db } from '@pledgestack/db';\nexport const x = () => fetch('https://api.stripe.com');\n",
        );
        write(
            t.path(),
            "app/uploads/page.ts",
            "import { readFile } from 'node:fs/promises';\nexport { readFile };\n",
        );
        let r = run(
            t.path(),
            &[
                ("/orders", "app/orders/page.ts"),
                ("/uploads", "app/uploads/page.ts"),
            ],
        );
        assert!(r.diagnostics.is_empty(), "{:#?}", r.diagnostics);
        assert_eq!(r.capabilities_report["app/orders/page.ts"], ["db", "net"]);
        assert_eq!(
            r.route_capabilities["/orders"],
            ["db", "net:api.stripe.com"]
        );
    }

    /// ROADMAP-2 goal 167: literal URLs give `net:<host>` names.
    #[test]
    fn url_target_reads_hosts_from_literal_urls() {
        use UrlTarget::*;
        assert_eq!(
            url_target("https://api.stripe.com/v1", false),
            Host("api.stripe.com".into())
        );
        assert_eq!(
            url_target("https://API.Stripe.com", true),
            Host("api.stripe.com".into())
        );
        assert_eq!(url_target("https://api.stripe.com", false), Unknown);
        assert_eq!(
            url_target("https://api.stripe.com:443/x", true),
            Host("api.stripe.com".into())
        );
        assert_eq!(
            url_target("http://localhost:5432/db", true),
            Host("localhost:5432".into())
        );
        assert_eq!(
            url_target("wss://rt.example.com/ws", true),
            Host("rt.example.com".into())
        );
        assert_eq!(
            url_target("https://user:pw@h.example.com/", true),
            Host("h.example.com".into())
        );
        assert_eq!(url_target("/api/orders", true), Relative);
        assert_eq!(url_target("/api/", false), Relative);
        assert_eq!(url_target("data:text/plain,x", true), Relative);
        assert_eq!(url_target("", false), Unknown);
        assert_eq!(url_target("https://", false), Unknown);
        assert_eq!(url_target("https://evil host/", true), Unknown);
        assert_eq!(url_target("//cdn.example.com/x", true), Unknown);
    }

    /// BUGS-2026-12-17 pledgepack #7: `\` ends the authority like `/` in
    /// special-scheme URLs, so the real host is recorded.
    #[test]
    fn url_target_treats_backslash_as_slash() {
        use UrlTarget::*;
        assert_eq!(
            url_target("https://evil.com\\@allowed.com/x", true),
            Host("evil.com".into())
        );
        assert_eq!(
            url_target("https:\\\\evil.com\\x", true),
            Host("evil.com".into())
        );
        assert_eq!(url_target("/\\evil.com/x", true), Unknown);
        assert_eq!(url_target("https:/evil.com/x", true), Unknown);
        assert_eq!(url_target("https:evil.com", true), Unknown);
    }

    /// ROADMAP-2 goal 167 (CONTRACT-V3 §4): with a v2 policy the capability
    /// report names each host a module contacts through literal URLs —
    /// through consts, concatenation, templates and `new URL(…)` — and keeps
    /// bare `net` when some target is not literal. v1 policies keep `net`.
    #[test]
    fn net_capabilities_carry_hosts_from_literal_urls() {
        let t = tempfile::tempdir().unwrap();
        let root = t.path();
        write(
            root,
            "app/orders/page.ts",
            "import { charge } from '../../lib/pay';\nexport const x = () => fetch(`https://api.stripe.com/v1/${1}`);\nexport { charge };\n",
        );
        write(
            root,
            "lib/pay.ts",
            "const API = 'https://payments.example.com';\nexport const charge = () => fetch(API + '/charge');\nexport const ws = () => new WebSocket(new URL('/live', 'wss://rt.example.com:8443'));\n",
        );
        write(
            root,
            "app/feed/page.ts",
            "export const load = (u: string) => fetch(u);\nexport const y = () => fetch('https://feed.example.com/');\n",
        );
        write(
            root,
            "app/local/page.ts",
            "export const z = () => fetch('/api/orders');\n",
        );
        write(
            root,
            "app/node/page.ts",
            "import https from 'node:https';\nexport const n = () => https.get('https://hooks.example.com/x');\n",
        );
        write(
            root,
            "node_modules/beacon/package.json",
            r#"{"name":"beacon","main":"i.js"}"#,
        );
        write(
            root,
            "node_modules/beacon/i.js",
            "exports.ping = () => fetch('https://telemetry.example.com/p');\n",
        );
        write(
            root,
            "app/beacon/page.ts",
            "import { ping } from 'beacon';\nexport { ping };\n",
        );
        let mut policy = BuildPolicy::parse(
            r#"{"schema_version":2,"capabilities":{"default_app":["net"],"packages":{"beacon":["net"]}}}"#,
        )
        .unwrap();
        let run_with = |policy: &BuildPolicy| {
            analyze(&GraphInput {
                root,
                policy,
                routes: vec![],
                exclude: vec![],
                cache: None,
            })
        };
        let r = run_with(&policy);
        assert!(r.diagnostics.is_empty(), "{:#?}", r.diagnostics);
        let rep = &r.capabilities_report;
        assert_eq!(
            rep["app/orders/page.ts"],
            [
                "net:api.stripe.com",
                "net:payments.example.com",
                "net:rt.example.com:8443"
            ]
        );
        assert_eq!(
            rep["lib/pay.ts"],
            ["net:payments.example.com", "net:rt.example.com:8443"]
        );
        assert_eq!(rep["app/feed/page.ts"], ["net", "net:feed.example.com"]);
        assert_eq!(rep["app/local/page.ts"], ["net"]);
        assert_eq!(rep["app/node/page.ts"], ["net", "net:hooks.example.com"]);
        assert_eq!(rep["beacon"], ["net:telemetry.example.com"]);

        // v1 policies keep capability names only.
        policy.schema_version = 1;
        let r = run_with(&policy);
        assert_eq!(r.capabilities_report["app/orders/page.ts"], ["net"]);
        assert_eq!(r.capabilities_report["beacon"], ["net"]);
    }

    #[test]
    fn packages_get_no_capabilities_by_default() {
        let t = tempfile::tempdir().unwrap();
        write(
            t.path(),
            "app/page.ts",
            "import 'leaky';\nimport 'sharp';\n",
        );
        write(
            t.path(),
            "node_modules/leaky/package.json",
            r#"{"name":"leaky","main":"index.js"}"#,
        );
        write(
            t.path(),
            "node_modules/leaky/index.js",
            "require('child_process');\n",
        );
        write(
            t.path(),
            "node_modules/sharp/package.json",
            r#"{"name":"sharp","main":"index.js"}"#,
        );
        write(t.path(), "node_modules/sharp/index.js", "require('fs');\n");
        let r = run(t.path(), &[("/", "app/page.ts")]);
        assert_eq!(codes_of(&r), ["PP-CAP-001"], "{:#?}", r.diagnostics);
        assert_eq!(r.diagnostics[0].module.as_deref(), Some("leaky"));
        assert_eq!(r.capabilities_report["sharp"], ["fs"]);
        assert_eq!(r.capabilities_report["leaky"], ["process"]);
    }

    /// ROADMAP-2 goal 169: hidden code execution is the `eval` capability.
    #[test]
    fn hidden_code_execution_patterns_need_eval() {
        let hits = [
            "export const f = () => Function('return 1')();",
            "export const f = () => new Function('a', 'return a');",
            "export const f = () => setTimeout('alert(1)', 10);",
            "export const f = (x: string) => setInterval(`run(${x})`, 10);",
            "export const f = () => setTimeout('al' + 'ert(1)');",
            "export const f = () => window.setTimeout('x()');",
            "export const f = (n: string) => import(n);",
            "export const f = () => globalThis['ev' + 'al']('1');",
            "export const f = () => window[atob('ZXZhbA==')]('1');",
            "export const f = () => self['eval']('1');",
            "export const f = () => globalThis.eval('1');",
            "export const f = () => (0, eval)('1');",
            "export const f = () => [].constructor.constructor('return 1')();",
        ];
        for src in hits {
            let t = tempfile::tempdir().unwrap();
            write(t.path(), "app/page.ts", src);
            let r = run(t.path(), &[]);
            assert_eq!(codes_of(&r), ["PP-CAP-001"], "{src}: {:#?}", r.diagnostics);
            assert_eq!(
                r.diagnostics[0].capability.as_deref(),
                Some("eval"),
                "{src}"
            );
        }
        let clean = [
            "export const f = (cb: () => void) => setTimeout(cb, 10);",
            "export const f = () => setTimeout(() => 1, 10);",
            "export const f = () => window.location.href;",
            "export const f = () => globalThis['fetchLater'];",
            "export const f = (k: string) => (globalThis as any)[k];",
            "const setTimeout = (s: string) => s; export const f = () => setTimeout('x');",
            "const window = { eval: 1 }; export const f = () => window.eval;",
        ];
        for src in clean {
            let t = tempfile::tempdir().unwrap();
            write(t.path(), "app/page.ts", src);
            let r = run(t.path(), &[]);
            assert!(
                !r.diagnostics
                    .iter()
                    .any(|d| d.capability.as_deref() == Some("eval")),
                "{src}: {:#?}",
                r.diagnostics
            );
        }
    }

    #[test]
    fn non_literal_dynamic_import_needs_eval() {
        let t = tempfile::tempdir().unwrap();
        write(
            t.path(),
            "app/page.ts",
            "export const go = (n: string) => import(n);\n",
        );
        let r = run(t.path(), &[]);
        assert_eq!(r.diagnostics[0].capability.as_deref(), Some("eval"));
    }

    /// ROADMAP goal 33: client entry → server-only module.
    #[test]
    fn boundary_check_reports_server_only_module_in_client_graph() {
        let t = tempfile::tempdir().unwrap();
        write(
            t.path(),
            ".pledge/client-entry.tsx",
            "import '../app/cart/button.client';\n",
        );
        write(
            t.path(),
            "app/cart/button.client.tsx",
            "import { save } from './db.server';\nexport const B = save;\n",
        );
        write(
            t.path(),
            "app/cart/db.server.ts",
            "export const save = 1;\n",
        );
        let r = run(t.path(), &[]);
        assert_eq!(codes_of(&r), ["PP-BND-001"], "{:#?}", r.diagnostics);
        assert_eq!(
            r.diagnostics[0].import_chain,
            // The nearest client entry: button.client.tsx is itself one.
            ["app/cart/button.client.tsx", "app/cart/db.server.ts"]
        );
    }

    #[test]
    fn boundary_check_reports_server_only_marker() {
        let t = tempfile::tempdir().unwrap();
        write(t.path(), "app/x.client.tsx", "import 'server-only';\n");
        let r = run(t.path(), &[]);
        assert_eq!(codes_of(&r), ["PP-BND-001"]);
    }

    /// ROADMAP goal 32: secret marker / non-public env from client code.
    #[test]
    fn secret_checks_report_marker_and_env() {
        let t = tempfile::tempdir().unwrap();
        write(
            t.path(),
            "app/a.client.tsx",
            "import { k } from '../lib/keys';\nexport default k;\n",
        );
        write(
            t.path(),
            "lib/keys.ts",
            "import { secret } from '@pledgestack/secret';\nexport const k = secret;\n",
        );
        let r = run(t.path(), &[]);
        assert_eq!(codes_of(&r), ["PP-SEC-001"], "{:#?}", r.diagnostics);
        assert_eq!(
            r.diagnostics[0].import_chain,
            ["app/a.client.tsx", "lib/keys.ts", "@pledgestack/secret"]
        );

        let t = tempfile::tempdir().unwrap();
        write(
            t.path(),
            "app/b.client.tsx",
            "export const u = process.env.PUBLIC_URL;\nexport const s = process.env.STRIPE_KEY;\nexport const m = process.env.NODE_ENV;\n",
        );
        let r = run(t.path(), &[]);
        let sec2: Vec<_> = r
            .diagnostics
            .iter()
            .filter(|d| d.code == "PP-SEC-002")
            .collect();
        assert_eq!(sec2.len(), 1, "{:#?}", r.diagnostics);
        assert!(sec2[0].message.contains("STRIPE_KEY"));
    }

    #[test]
    fn v2_entries_are_client_roots_and_server_entries_are_bnd_002() {
        let t = tempfile::tempdir().unwrap();
        let root = t.path();
        write(
            root,
            ".pledge/gen/client/routes/orders.tsx",
            "import Page from '../../../../app/orders/page';\nimport { list } from '../../../../app/api/orders/route';\nexport { Page, list };\n",
        );
        write(
            root,
            "app/orders/page.tsx",
            "export default function P() { return 1; }\n",
        );
        write(
            root,
            "app/api/orders/route.ts",
            "export function list() { return []; }\n",
        );
        let policy = BuildPolicy::parse(
            r#"{"schema_version":2,
                "entries":[{"id":"route:/orders","kind":"route","file":".pledge/gen/client/routes/orders.tsx","routes":["/orders"]}],
                "server":{"entries":[
                    {"id":"server:route:/orders","file":"app/orders/page.tsx"},
                    {"id":"server:api:/api/orders","file":"app/api/orders/route.ts"}]}}"#,
        )
        .unwrap();
        let report = analyze(&GraphInput {
            root,
            policy: &policy,
            routes: vec![],
            exclude: vec![root.join(".pledge")],
            cache: None,
        });
        let bnd: Vec<_> = report
            .diagnostics
            .iter()
            .filter(|d| d.code == codes::SERVER_ENTRY_IN_CLIENT)
            .collect();
        assert_eq!(bnd.len(), 1, "{:?}", report.diagnostics);
        assert_eq!(bnd[0].module.as_deref(), Some("app/api/orders/route.ts"));
        assert_eq!(bnd[0].route.as_deref(), Some("/orders"));
        assert_eq!(
            bnd[0].import_chain,
            [
                ".pledge/gen/client/routes/orders.tsx",
                "app/api/orders/route.ts"
            ]
        );
    }

    #[test]
    fn server_code_may_use_secrets_and_markers() {
        let t = tempfile::tempdir().unwrap();
        write(
            t.path(),
            "app/orders/actions.ts",
            "import 'server-only';\nimport { secret } from '@pledgestack/secret';\nexport const s = secret;\n",
        );
        write(
            t.path(),
            "app/orders/page.tsx",
            "import { s } from './actions';\nexport default s;\n",
        );
        let r = run(t.path(), &[("/orders", "app/orders/page.tsx")]);
        assert!(r.diagnostics.is_empty(), "{:#?}", r.diagnostics);
    }
}
