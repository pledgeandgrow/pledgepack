// Environment variable replacement, define, import.meta.glob expansion

use crate::config::PledgeConfig;
use crate::env::EnvVars;
use oxc::ast::AstBuilder;
use oxc::ast::ast::{Expression, Program};
use oxc::ast_visit::VisitMut;
use oxc::ast_visit::walk_mut;
use oxc::span::SPAN;
use std::path::Path;

/// Replace import.meta.env.* with actual environment variable values from .env files
pub(super) fn replace_env_vars(code: &str, config: &PledgeConfig) -> String {
    if !code.contains("import.meta.env") {
        return code.to_string();
    }

    let mode = if config.mode == crate::config::BuildMode::Production {
        crate::config::BuildMode::Production
    } else {
        crate::config::BuildMode::Development
    };

    let env = EnvVars::load_shared(&config.root, mode, &config.env_prefix);
    // A Node (server) build is SSR; the built-in default is `false`.
    let server = matches!(
        config.target,
        crate::config::TargetConfig::Single(crate::config::Target::Node)
    );
    if server && code.contains("import.meta.env.SSR") {
        let code = crate::env::replace_member_access(code, "import.meta.env.SSR", "true");
        return env.inject_into_code(&code, &config.env_prefix);
    }
    env.inject_into_code(code, &config.env_prefix)
}

/// Inline `process.env.*` variables sourced from the real build-time OS
/// environment (`process.env.API_URL`, etc. — not `NODE_ENV`, which is
/// handled separately and earlier by [`inline_node_env`], at the AST level,
/// so dead branches it creates can be folded away by the minifier).
///
/// This part stays a plain text substitution: unlike `NODE_ENV`, these
/// values are arbitrary and not known until build time, and nothing depends
/// on constant-folding them away (no `if (process.env.API_URL) {}` dead-code
/// pattern to worry about here).
pub(crate) fn inline_process_env(
    code: &str,
    _is_production: bool,
    env_prefix: &[String],
) -> String {
    let mut result = code.to_string();

    let mut env_vars_to_replace: Vec<(String, String)> = Vec::new();
    let mut search_pos = 0;
    while let Some(pos) = result[search_pos..].find("process.env.") {
        let abs_pos = search_pos + pos;
        let after = &result[abs_pos + "process.env.".len()..];
        let var_name: String = after
            .chars()
            .take_while(|c| c.is_alphanumeric() || *c == '_')
            .collect();
        // Security: only variables matching `env_prefix` are inlined. Reading
        // an unprefixed name like `process.env.AWS_SECRET_ACCESS_KEY`
        // previously pulled the real secret out of the OS environment and
        // baked it into the shipped client bundle — the same exposure rule
        // as `import.meta.env` now applies. Unmatched references are left as
        // `process.env.X`, which is an `undefined` read at runtime rather
        // than a leak. Internal build-only vars (signing seeds, the dev
        // token) match the default PLEDGE_ prefix — denylist overrides.
        let allowed = !var_name.is_empty()
            && var_name != "NODE_ENV"
            && !crate::env::is_internal_env(&var_name)
            && env_prefix.iter().any(|p| var_name.starts_with(p.as_str()));
        if allowed {
            let pattern = format!("process.env.{}", var_name);
            if !env_vars_to_replace.iter().any(|(p, _)| p == &pattern)
                && let Ok(value) = std::env::var(&var_name)
            {
                env_vars_to_replace.push((pattern, value));
            }
        }
        search_pos = abs_pos + "process.env.".len();
    }

    for (pattern, value) in env_vars_to_replace {
        // serde_json produces a fully escaped JS string literal — escaping `\`
        // before `"` manually still left newlines/control chars able to break
        // out of the literal.
        let replacement = if value == "true" || value == "false" || value.parse::<f64>().is_ok() {
            value.clone()
        } else {
            serde_json::to_string(&value).unwrap_or_else(|_| "\"\"".to_string())
        };
        // Boundary-aware: `process.env.PLEDGE_AB` is a prefix of
        // `process.env.PLEDGE_ABCD` — a plain replace corrupts the longer
        // identifier into `<value>CD`.
        result = replace_ident_boundary(&result, &pattern, &replacement);
    }

    result
}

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

/// SECURITY-100 #70 / ROADMAP goal 43: in client builds, replace every read
/// of an environment variable the client may not see with `undefined`, so
/// its *name* does not ship either. `process.env.X` is kept only when `X`
/// passes the same rule as [`inline_process_env`] (it is inlined later);
/// `import.meta.env.X` only when `X` is one of `public` (the prefixed `.env`
/// variables, inlined later) or a built-in (`DEV`, `PROD`, `MODE`, `SSR`,
/// `BASE_URL`, `PLEDGE_DEV`, `PLEDGE_PROD`, `PLEDGE_MODE`). Without this a
/// private name such as `DB_PASSWORD` stayed in the shipped JavaScript.
///
/// ROADMAP-2 goal 130: public reads are folded here too, before the
/// minifier runs, so `if (import.meta.env.PLEDGE_FEATURE_X === "true")`
/// becomes a literal comparison and the minifier drops the dead branch —
/// and with it the `import()`/`require()` of the disabled feature, which
/// then never reaches the module graph (the link phase skips deps whose
/// specifier is gone from the output). Values are the same ones the later
/// text passes would inline: `.env` values for `import.meta.env.X`, the
/// build-time OS environment for `process.env.X`, and the built-ins.
pub(super) fn fold_private_env_reads<'a>(
    program: &mut Program<'a>,
    ast: AstBuilder<'a>,
    env_prefix: &[String],
    public: &std::collections::HashMap<String, String>,
    builtins: &[(&str, EnvLiteral)],
) {
    let mut visitor = PrivateEnvFolder {
        ast,
        env_prefix,
        public,
        builtins,
    };
    visitor.visit_program(program);
}

/// A literal an env read folds to.
#[derive(Debug, Clone)]
pub(super) enum EnvLiteral {
    Bool(bool),
    Str(String),
}

/// The `import.meta.env` built-ins for a client build, matching
/// [`EnvVars::inject_into_code`].
pub(super) fn meta_env_builtins(env: &EnvVars) -> Vec<(&'static str, EnvLiteral)> {
    let dev = env.get("PLEDGE_DEV").unwrap_or("false") == "true";
    let mode = env.get("PLEDGE_MODE").unwrap_or("development").to_string();
    vec![
        ("PLEDGE_DEV", EnvLiteral::Bool(dev)),
        ("PLEDGE_PROD", EnvLiteral::Bool(!dev)),
        ("DEV", EnvLiteral::Bool(dev)),
        ("PROD", EnvLiteral::Bool(!dev)),
        ("SSR", EnvLiteral::Bool(false)),
        ("PLEDGE_MODE", EnvLiteral::Str(mode.clone())),
        ("MODE", EnvLiteral::Str(mode)),
    ]
}

struct PrivateEnvFolder<'a, 'b> {
    ast: AstBuilder<'a>,
    env_prefix: &'b [String],
    public: &'b std::collections::HashMap<String, String>,
    builtins: &'b [(&'b str, EnvLiteral)],
}

impl<'a> PrivateEnvFolder<'a, '_> {
    // Deprecated pending oxc's new AstBuilder interface
    // (oxc-project/oxc#23043); see `NodeEnvInliner`.
    #[allow(deprecated)]
    fn literal(&self, lit: &EnvLiteral) -> Expression<'a> {
        match lit {
            EnvLiteral::Bool(b) => self.ast.expression_boolean_literal(SPAN, *b),
            EnvLiteral::Str(s) => {
                let s = self.ast.str(s);
                Expression::StringLiteral(self.ast.alloc_string_literal(SPAN, s, None))
            }
        }
    }
}

const BUILTIN_META_ENV: &[&str] = &[
    "DEV",
    "PROD",
    "MODE",
    "SSR",
    "BASE_URL",
    "PLEDGE_DEV",
    "PLEDGE_PROD",
    "PLEDGE_MODE",
];

impl<'a> VisitMut<'a> for PrivateEnvFolder<'a, '_> {
    fn visit_expression(&mut self, it: &mut Expression<'a>) {
        if let Expression::StaticMemberExpression(outer) = &*it
            && !outer.optional
            && let Expression::StaticMemberExpression(inner) = &outer.object
            && !inner.optional
            && inner.property.name.as_str() == "env"
        {
            let name = outer.property.name.as_str();
            // Public values fold to literals (goal 130).
            let folded = match &inner.object {
                Expression::ImportMeta(_) => self
                    .public
                    .get(name)
                    .map(|v| EnvLiteral::Str(v.clone()))
                    .or_else(|| {
                        self.builtins
                            .iter()
                            .find(|(n, _)| *n == name)
                            .map(|(_, l)| l.clone())
                    }),
                Expression::Identifier(id)
                    if id.name.as_str() == "process"
                        && name != "NODE_ENV"
                        && !crate::env::is_internal_env(name)
                        && self.env_prefix.iter().any(|p| name.starts_with(p.as_str())) =>
                {
                    // Same rule as `inline_process_env`: booleans stay
                    // booleans; other values are strings (numbers keep the
                    // later text pass, which writes them unquoted).
                    std::env::var(name).ok().and_then(|v| match v.as_str() {
                        "true" => Some(EnvLiteral::Bool(true)),
                        "false" => Some(EnvLiteral::Bool(false)),
                        _ if v.parse::<f64>().is_ok() => None,
                        _ => Some(EnvLiteral::Str(v)),
                    })
                }
                _ => None,
            };
            if let Some(lit) = folded {
                *it = self.literal(&lit);
                return;
            }
            let private = match &inner.object {
                Expression::Identifier(id) if id.name.as_str() == "process" => {
                    name != "NODE_ENV"
                        && (crate::env::is_internal_env(name)
                            || !self.env_prefix.iter().any(|p| name.starts_with(p.as_str())))
                }
                Expression::ImportMeta(_) => {
                    !self.public.contains_key(name) && !BUILTIN_META_ENV.contains(&name)
                }
                _ => false,
            };
            if private {
                // Deprecated pending oxc's new AstBuilder interface
                // (oxc-project/oxc#23043); see `NodeEnvInliner`.
                #[allow(deprecated)]
                let undefined = self.ast.expression_identifier(SPAN, "undefined");
                *it = undefined;
                return;
            }
        }
        walk_mut::walk_expression(self, it);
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

/// Replace compile-time constants defined in config.define.
/// Replaces all occurrences of each key with its corresponding value.
/// Values are JSON-parsed to determine if they should be string literals, numbers, or booleans.
pub(super) fn apply_define(
    code: &str,
    define: &std::collections::HashMap<String, String>,
) -> String {
    let mut result = code.to_string();
    // Longest key first, then by name: `process.env.API` must be replaced
    // before `process.env`, and the output must not depend on HashMap order.
    let mut entries: Vec<(&String, &String)> = define.iter().collect();
    entries.sort_by(|(a, _), (b, _)| b.len().cmp(&a.len()).then_with(|| a.cmp(b)));
    for (key, value) in entries {
        // A JSON value (number, boolean, null, string, object, array) is
        // already an expression and goes in as written (BUGS-2026-12-17
        // pledgepack #30: `{"a":1}` became the string "{\"a\":1}").
        let replacement = if value.parse::<f64>().is_ok()
            || value.starts_with('\'')
            || serde_json::from_str::<serde_json::Value>(value).is_ok()
        {
            value.clone()
        } else {
            serde_json::to_string(&value).unwrap_or_else(|_| "\"\"".to_string())
        };
        // Boundary-aware: a define key `APP` must not rewrite inside `APPLY`
        // or `myAPP` — the chars on both sides must not be identifier
        // characters. (Keys like `process.env.NODE_ID` contain dots, which
        // is why we don't require the key itself be a bare identifier.)
        // A property access is not the global either: `pkg.VERSION` keeps
        // its `VERSION` (#30), while a spread `...VERSION` is replaced.
        result = replace_define_boundary(&result, key, &replacement);
    }
    result
}

/// [`replace_ident_boundary`] that also skips a match that is a property
/// name (preceded by `.` or `?.`, but not by the `...` spread).
fn replace_define_boundary(code: &str, pattern: &str, replacement: &str) -> String {
    let is_ident =
        |c: Option<char>| c.is_some_and(|c| c.is_ascii_alphanumeric() || c == '_' || c == '$');
    let mut out = String::with_capacity(code.len());
    let mut rest = code;
    let mut consumed = 0;
    while let Some(pos) = rest.find(pattern) {
        let end = pos + pattern.len();
        let before_text = &code[..consumed + pos];
        let before = before_text.chars().next_back();
        let after = rest[end..].chars().next();
        let member = before_text.ends_with('.') && !before_text.ends_with("...");
        out.push_str(&rest[..pos]);
        if is_ident(before) || is_ident(after) || member {
            out.push_str(&rest[pos..end]);
        } else {
            out.push_str(replacement);
        }
        rest = &rest[end..];
        consumed += end;
    }
    out.push_str(rest);
    out
}

/// Replace `pattern` only where it is not immediately preceded or followed
/// by an identifier character (`[A-Za-z0-9_$]`).
fn replace_ident_boundary(code: &str, pattern: &str, replacement: &str) -> String {
    let is_ident =
        |c: Option<char>| c.is_some_and(|c| c.is_ascii_alphanumeric() || c == '_' || c == '$');
    let mut out = String::with_capacity(code.len());
    let mut rest = code;
    while let Some(pos) = rest.find(pattern) {
        let end = pos + pattern.len();
        let before = rest[..pos].chars().next_back();
        let after = rest[end..].chars().next();
        out.push_str(&rest[..pos]);
        if is_ident(before) || is_ident(after) {
            out.push_str(&rest[pos..end]);
        } else {
            out.push_str(replacement);
        }
        rest = &rest[end..];
    }
    out.push_str(rest);
    out
}

/// Expand import.meta.glob() calls into static module maps.
///
/// Supports two forms:
///   - `import.meta.glob('./pages/*.tsx')` → `{ './pages/Home.tsx': () => import('./pages/Home.tsx') }`
///   - `import.meta.glob('./pages/*.tsx', { eager: true })` → `{ './pages/Home.tsx': module0 }` with static imports
///
/// Also supports `{ query: '?raw', import: 'default' }` options for raw string imports.
pub(super) fn expand_import_meta_glob(
    code: &str,
    file_path: &str,
    config: &PledgeConfig,
) -> String {
    if !code.contains("import.meta.glob") {
        return code.to_string();
    }

    let file_dir = Path::new(file_path).parent().unwrap_or(Path::new("."));
    let root = &config.root;

    let mut result = code.to_string();
    let mut imports_prefix = String::new();

    while let Some(pos) = result.find("import.meta.glob(") {
        let args_start = pos + "import.meta.glob(".len();
        let mut depth = 1;
        let mut args_end = args_start;
        for (i, ch) in result[args_start..].char_indices() {
            match ch {
                '(' => depth += 1,
                ')' => {
                    depth -= 1;
                    if depth == 0 {
                        args_end = args_start + i;
                        break;
                    }
                }
                _ => {}
            }
        }

        if depth != 0 {
            break;
        }

        let args_str = &result[args_start..args_end];

        let glob_pattern = match extract_glob_pattern(args_str) {
            Some(p) => p,
            None => {
                result.replace_range(pos..args_end + 1, "{}");
                continue;
            }
        };

        let eager = args_str.contains("eager:") && args_str.contains("true");
        let is_raw = args_str.contains("query:") && args_str.contains("raw");
        let import_filter = if args_str.contains("import:") {
            extract_import_filter(args_str)
        } else {
            "default"
        };

        let matched_files = glob_files(&glob_pattern, file_dir, root);

        if matched_files.is_empty() {
            result.replace_range(pos..args_end + 1, "{}");
            continue;
        }

        let mut map_entries = Vec::new();
        for (i, (rel_path, spec, abs_path)) in matched_files.iter().enumerate() {
            if eager {
                let var_name = format!("__pledge_glob_{}", i);
                if is_raw {
                    // Design note: transforms run on rayon workers, not the tokio
                    // runtime, so this synchronous read blocks only its own worker
                    // thread. A read failure is logged (not silently turned into an
                    // empty string) and the glob entry falls back to "".
                    let content = std::fs::read_to_string(abs_path).unwrap_or_else(|e| {
                        tracing::warn!(
                            "import.meta.glob ?raw: cannot read {}: {}",
                            crate::display_path(abs_path),
                            e
                        );
                        String::new()
                    });
                    imports_prefix.push_str(&format!(
                        "const {} = {};\n",
                        var_name,
                        serde_json::to_string(&content).unwrap_or_else(|_| "\"\"".to_string())
                    ));
                } else {
                    imports_prefix.push_str(&format!(
                        "import * as {} from {};\n",
                        var_name,
                        crate::bundle::js_str_pub(spec)
                    ));
                }
                let export_value = if import_filter == "default" {
                    format!("{}.default", var_name)
                } else if import_filter == "*" {
                    var_name.clone()
                } else {
                    format!("{}.{}", var_name, import_filter)
                };
                map_entries.push(format!(
                    "{}: {}",
                    serde_json::to_string(rel_path).unwrap_or_else(|_| "\"\"".to_string()),
                    export_value
                ));
            } else {
                if is_raw {
                    // Non-eager + raw: generate a lazy runtime import instead of
                    // reading the file synchronously at build time. This avoids
                    // blocking the transform worker thread on file I/O for files
                    // that are only needed on demand at runtime.
                    // The `?raw` suffix is a convention for raw string imports.
                    map_entries.push(format!(
                        "{}: () => import({}).then(m => m.default)",
                        serde_json::to_string(rel_path).unwrap_or_else(|_| "\"\"".to_string()),
                        crate::bundle::js_str_pub(&format!("{}?raw", spec))
                    ));
                } else {
                    map_entries.push(format!(
                        "{}: () => import({})",
                        serde_json::to_string(rel_path).unwrap_or_else(|_| "\"\"".to_string()),
                        crate::bundle::js_str_pub(spec)
                    ));
                }
            }
        }

        let map_str = format!("{{ {} }}", map_entries.join(", "));
        result.replace_range(pos..args_end + 1, &map_str);
    }

    if !imports_prefix.is_empty() {
        format!("{}\n{}", imports_prefix, result)
    } else {
        result
    }
}

/// Extract the glob pattern string from import.meta.glob arguments
fn extract_glob_pattern(args: &str) -> Option<String> {
    let trimmed = args.trim();
    for quote in ['"', '\''] {
        if trimmed.starts_with(quote)
            && let Some(end) = trimmed[1..].find(quote)
        {
            return Some(trimmed[1..1 + end].to_string());
        }
    }
    None
}

/// Extract the import filter from options (e.g., { import: 'default' })
fn extract_import_filter(args: &str) -> &str {
    if let Some(pos) = args.find("import:") {
        let rest = &args[pos + 7..];
        let trimmed = rest.trim();
        for quote in ['"', '\''] {
            if trimmed.starts_with(quote)
                && let Some(end) = trimmed[1..].find(quote)
            {
                let val = &trimmed[1..1 + end];
                return match val {
                    "default" => "default",
                    "*" => "*",
                    "named" => "named",
                    _ => "default",
                };
            }
        }
    }
    "default"
}

/// One `import.meta.glob` match: `(map key, import specifier, absolute path)`.
type GlobMatch = (String, String, std::path::PathBuf);

/// Lexically resolve `.` / `..` components without touching the filesystem.
/// Keeps the root / Windows drive prefix (BUGS-2026-12-17 pledgepack #22:
/// rebuilding the base from non-empty string parts dropped it).
fn lexical_normalize(p: &Path) -> std::path::PathBuf {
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
fn glob_files(pattern: &str, importer_dir: &Path, root: &Path) -> Vec<GlobMatch> {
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

/// Generate a `pledge-env.d.ts` file declaring `import.meta.env` types.
///
/// This produces TypeScript ambient declarations so editors and `tsc` know
/// the shape of `import.meta.env` at build time. Each env var is typed based on
/// its value: numbers → `number`, booleans → `boolean`, everything else → `string`.
///
/// This complements [`EnvVars::generate_dts`] (which includes built-in vars and
/// is used during the build) by providing a standalone, config-driven entry
/// point that the transform pipeline can call when `config.env_dts` is enabled.
pub fn generate_env_dts(env_vars: &[(String, String)]) -> String {
    let mut content = String::from("/// <reference types=\"vite/client\" />\n\n");
    content.push_str("interface ImportMetaEnv {\n");
    for (key, value) in env_vars {
        let type_str = if value.parse::<i64>().is_ok() {
            "number"
        } else if value.parse::<bool>().is_ok() {
            "boolean"
        } else {
            "string"
        };
        content.push_str(&format!("  readonly {}: {}\n", key, type_str));
    }
    content.push_str("}\n\n");
    content.push_str("interface ImportMeta {\n");
    content.push_str("  readonly env: ImportMetaEnv;\n");
    content.push_str("}\n");
    content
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
    /// BUGS-2026-12-17 pledgepack #30: `define` leaves property names alone
    /// and keeps JSON values as written.
    #[test]
    fn define_skips_member_access_and_keeps_json() {
        let mut define = std::collections::HashMap::new();
        define.insert("VERSION".to_string(), "\"1.0\"".to_string());
        define.insert("CFG".to_string(), r#"{"a":[1,null]}"#.to_string());
        define.insert("FLAG".to_string(), "null".to_string());
        let out = super::apply_define(
            "a(VERSION, pkg.VERSION, o?.VERSION, [...VERSION], CFG.a, FLAG);",
            &define,
        );
        assert_eq!(
            out,
            r#"a("1.0", pkg.VERSION, o?.VERSION, [..."1.0"], {"a":[1,null]}.a, null);"#
        );
        // Non-JSON text is still a string literal.
        let mut d = std::collections::HashMap::new();
        d.insert("MODE".to_string(), "staging".to_string());
        assert_eq!(super::apply_define("x=MODE", &d), r#"x="staging""#);
    }

    /// PJ-74 contract: process.env.* inlining honors the internal denylist —
    /// `process.env.PLEDGE_DIST_SIGN_KEY` must stay a runtime-undefined read,
    /// never a baked-in seed. `inline_process_env` reads the OS env directly,
    /// so the var is set here to prove the deny isn't just var-absence.
    #[test]
    fn process_env_inline_respects_internal_denylist() {
        const KEY: &str = "PLEDGE_DIST_SIGN_KEY";
        let code = format!("const k = process.env.{KEY};");
        // SAFETY: this is the only test in the crate touching this var.
        unsafe { std::env::set_var(KEY, "denylist-test-seed") };
        let out = super::inline_process_env(&code, false, &["PLEDGE_".to_string()]);
        unsafe { std::env::remove_var(KEY) };
        assert_eq!(out, code, "internal seed must not be inlined");
    }

    /// Sanity check the deny isn't a blanket: a normal prefixed var still
    /// inlines when present in the OS env.
    #[test]
    fn process_env_inline_still_inlines_public_vars() {
        const KEY: &str = "PLEDGE_TEST_PUBLIC_INLINE";
        let code = format!("const u = process.env.{KEY};");
        unsafe { std::env::set_var(KEY, "https://api.example") };
        let out = super::inline_process_env(&code, false, &["PLEDGE_".to_string()]);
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
        assert!(escape.contains("const m = {}"), "{escape}");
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
