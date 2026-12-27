// Dependency pre-bundling — scan node_modules and pre-bundle dependencies
//
// This module identifies bare imports (e.g., `import React from "react"`) in the
// project source, resolves them from node_modules, and pre-bundles them into
// optimized ESM modules. This converts CJS dependencies to ESM and deduplicates
// shared dependencies.
//
// Similar to Vite's dep pre-bundling (which uses esbuild), this module:
//   1. Scans entry points for bare imports
//   2. Resolves each dependency via the resolver
//   3. Converts CJS → ESM using interop wrappers
//   4. Writes pre-bundled deps to node_modules/.pledge-deps

use crate::config::PledgeConfig;
use anyhow::Result;
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use tracing::{info, warn};

/// Pre-bundled dependency information
#[derive(Debug, Clone)]
pub struct PreBundledDep {
    /// The original bare specifier (e.g., "react")
    pub specifier: String,
    /// The resolved path in node_modules
    pub source_path: PathBuf,
    /// The pre-bundled ESM output path
    pub output_path: PathBuf,
    /// Where the browser loads it from
    pub url: String,
    /// Whether this was a CJS module that needed interop
    pub was_cjs: bool,
    /// Size of the pre-bundled output in bytes
    pub size: usize,
}

/// Dep pre-bundler
pub struct DepBundler {
    deps: HashMap<String, PreBundledDep>,
    /// Names handed out in `.pledge-deps`, and the file each stands for.
    files: HashMap<String, PathBuf>,
}

impl DepBundler {
    pub fn new() -> Self {
        Self {
            deps: HashMap::new(),
            files: HashMap::new(),
        }
    }

    /// Scan source files for bare imports and pre-bundle them.
    /// Returns the list of pre-bundled dependencies.
    pub fn pre_bundle(&mut self, config: &PledgeConfig) -> Result<Vec<PreBundledDep>> {
        let resolver = crate::engine::module_resolver(config);
        let scan = scan_project(config, &resolver);
        info!("Pre-bundling {} dependencies", scan.len());
        for (specifier, found) in &scan {
            match self.dependency(specifier, &found.importer, config, &resolver) {
                Ok(dep) => info!(
                    "  ✓ {} ({} bytes{})",
                    dep.specifier,
                    dep.size,
                    if dep.was_cjs { " [CJS→ESM]" } else { "" }
                ),
                Err(e) if found.reachable => {
                    warn!("  ✗ Failed to pre-bundle {}: {}", specifier, e);
                }
                Err(e) => tracing::debug!("not pre-bundled: {specifier}: {e}"),
            }
        }
        Ok(self.deps.values().cloned().collect())
    }

    /// The dependency `specifier` names in `importer`, pre-bundled now
    /// unless it already is. The dev server calls this for an import the
    /// start-up scan did not see: a new package, or one only used in a
    /// folder nothing imported yet.
    pub fn dependency(
        &mut self,
        specifier: &str,
        importer: &Path,
        config: &PledgeConfig,
        resolver: &pledgepack_resolver::Resolver,
    ) -> Result<PreBundledDep> {
        // Resolve through the shared resolver: exports conditions, subpaths,
        // workspace packages and pnpm layouts all come for free.
        let path = resolver
            .resolve_fresh(specifier, importer)
            .map_err(|e| anyhow::anyhow!("could not resolve dependency {specifier}: {e}"))?;
        if let Some(dep) = self.deps.get(specifier)
            && dep.source_path == path
            && dep.output_path.exists()
        {
            return Ok(dep.clone());
        }
        // Two packages can depend on different versions of a third: the
        // first one seen keeps the plain name.
        let key = if self.deps.contains_key(specifier) {
            format!(
                "{specifier}@{}",
                &blake3::hash(path.to_string_lossy().as_bytes()).to_hex()[..8]
            )
        } else {
            specifier.to_string()
        };
        if let Some(dep) = self.deps.get(&key)
            && dep.output_path.exists()
            && key != specifier
        {
            return Ok(dep.clone());
        }
        let dep = self.pre_bundle_dep(specifier, path, config, resolver)?;
        self.deps.insert(key, dep.clone());
        Ok(dep)
    }

    /// File name a specifier is pre-bundled to inside `.pledge-deps`
    /// (`react-dom/client` → `react-dom_client.js`, `@org/pkg` → `org_pkg.js`).
    pub fn dep_file_name(specifier: &str) -> String {
        format!("{}.js", specifier.replace('/', "_").replace('@', ""))
    }

    /// URL path a pre-bundled specifier is served at (`/node_modules/.pledge-deps/<file>`).
    pub fn dep_url(specifier: &str) -> String {
        format!(
            "/node_modules/.pledge-deps/{}",
            Self::dep_file_name(specifier)
        )
    }

    /// [`dep_file_name`](Self::dep_file_name), made unique when the name
    /// already stands for another file: `a/b` and `a_b`, or two versions of
    /// one package.
    fn unique_file_name(&mut self, specifier: &str, path: &Path) -> String {
        let plain = Self::dep_file_name(specifier);
        let taken = self.files.get(&plain).is_some_and(|p| p != path);
        let name = if taken {
            let hash = blake3::hash(format!("{specifier}\0{}", path.display()).as_bytes());
            format!(
                "{}.{}.js",
                plain.trim_end_matches(".js"),
                &hash.to_hex()[..8]
            )
        } else {
            plain
        };
        self.files.insert(name.clone(), path.to_path_buf());
        name
    }

    /// Pre-bundle a single dependency
    fn pre_bundle_dep(
        &mut self,
        specifier: &str,
        dep_path: PathBuf,
        config: &PledgeConfig,
        resolver: &pledgepack_resolver::Resolver,
    ) -> Result<PreBundledDep> {
        let root = &config.root;
        let node_modules = root
            .join("node_modules")
            .canonicalize()
            .unwrap_or_else(|_| root.join("node_modules"));
        let done = |url: String, size: usize| PreBundledDep {
            specifier: specifier.to_string(),
            output_path: dep_path.clone(),
            source_path: dep_path.clone(),
            url,
            was_cjs: false,
            size,
        };
        // A stylesheet, an image, … of a package: the browser loads the file.
        if !crate::import_scan::is_script(crate::module::ModuleKind::from_path(&dep_path))
            && !pledgepack_resolver::is_browser_disabled_module(&dep_path)
        {
            let url = project_file_url(&dep_path, root)
                .unwrap_or_else(|| Self::dep_web_url(&dep_path, &node_modules));
            let size = std::fs::metadata(&dep_path).map_or(0, |m| m.len() as usize);
            return Ok(done(url, size));
        }

        // Read the source
        let source = read_dep_source(&dep_path)?;

        // Check if it's CJS or ESM: by syntax, not substrings — a comment
        // mentioning `import ` used to turn a CJS package into a broken ESM
        // shim (BUGS-2026-12-17 pledgepack #35).
        let shape = esm_shape(&source);
        let is_cjs = source.trim().is_empty() || is_commonjs(&source);

        // An alias (`@/components/Button`) looks like a package but is the
        // app's own file: the browser loads it from its own address, so it
        // is transformed, hot-reloaded and exists once.
        if (!is_cjs || source.trim().is_empty())
            && let Some(url) = project_file_url(&dep_path, root)
        {
            return Ok(done(url, source.len()));
        }

        // CJS deps are bundled with every file they `require` into one ES
        // module over a shared registry (ROADMAP-2 goals 133/134: React,
        // ReactDOM and the refresh runtime share one React instance). ESM
        // deps get a re-export shim pointing at the canonical node_modules
        // URL — a raw copy into .pledge-deps would break the dep's own
        // relative imports.
        let (esm_code, was_cjs) = if is_cjs {
            (
                Self::bundle_cjs(specifier, &dep_path, &node_modules, resolver)?,
                true,
            )
        } else {
            (
                Self::esm_shim(specifier, &dep_path, &node_modules, shape.has_default),
                false,
            )
        };

        // Write pre-bundled output
        let deps_dir = root.join("node_modules").join(".pledge-deps");
        std::fs::create_dir_all(&deps_dir)?;
        let name = self.unique_file_name(specifier, &dep_path);
        let output_path = deps_dir.join(&name);
        if std::fs::read(&output_path).ok().as_deref() != Some(esm_code.as_bytes()) {
            std::fs::write(&output_path, &esm_code)?;
        }

        Ok(PreBundledDep {
            specifier: specifier.to_string(),
            source_path: dep_path,
            output_path,
            url: format!("/node_modules/.pledge-deps/{name}"),
            was_cjs,
            size: esm_code.len(),
        })
    }

    /// URL path a module file is served at: `/node_modules/<rel>` when it
    /// lives under the canonical node_modules dir, `/@fs/<abs>` otherwise
    /// (e.g. a workspace package outside the project root).
    fn dep_web_url(dep_path: &Path, node_modules: &Path) -> String {
        if let Ok(rel) = dep_path.strip_prefix(node_modules) {
            format!("/node_modules/{}", crate::normalize_path(rel))
        } else {
            format!("/@fs/{}", crate::normalize_path(dep_path))
        }
    }

    /// An ESM shim module: re-exports everything (and the default, when the
    /// source declares one) from the dep's canonical served URL.
    fn esm_shim(
        specifier: &str,
        dep_path: &Path,
        node_modules: &Path,
        has_default: bool,
    ) -> String {
        let url = Self::dep_web_url(dep_path, node_modules);
        let url_js = serde_json::to_string(&url).unwrap_or_else(|_| "\"\"".to_string());
        let mut shim =
            format!("// Pledge pre-bundled: {specifier} (ESM)\nexport * from {url_js};\n");
        if has_default {
            shim.push_str(&format!("export {{ default }} from {url_js};\n"));
        }
        shim
    }

    /// Bundle a CommonJS dependency and everything it `require`s into one
    /// ES module (dev pre-bundling, ROADMAP-2 goals 133/134).
    ///
    /// Every file is registered in `globalThis.__pp_deps` under its path
    /// relative to `node_modules`, so two pre-bundles that both contain
    /// React (`react.js`, `react-dom_client.js`) instantiate it once. A file
    /// that requires both a `*.production.*` and a `*.development.*` build
    /// (React's `index.js` pattern) only gets the development one; requiring
    /// anything not bundled (a Node builtin, a skipped build) throws when it
    /// runs. The module exports the CJS `module.exports` as `default`
    /// (`.default` for `__esModule` modules) and each name a CommonJS lexer
    /// finds (`exports.x =`, `Object.defineProperty(exports, "x"`,
    /// `module.exports = { x }`, followed through `module.exports =
    /// require(...)`) as a named export.
    pub fn bundle_cjs(
        specifier: &str,
        entry: &Path,
        node_modules: &Path,
        resolver: &pledgepack_resolver::Resolver,
    ) -> Result<String> {
        let key_of = |p: &Path| -> String {
            let c = p.canonicalize().unwrap_or_else(|_| p.to_path_buf());
            match c.strip_prefix(node_modules) {
                Ok(rel) => crate::normalize_path(rel),
                Err(_) => crate::normalize_path(&c),
            }
        };
        let mut order: Vec<(String, PathBuf)> = Vec::new();
        let mut seen: HashSet<String> = HashSet::new();
        let mut maps: HashMap<String, Vec<(String, Option<String>)>> = HashMap::new();
        let mut reexports: HashMap<String, Vec<String>> = HashMap::new();
        let mut names_of: HashMap<String, Vec<String>> = HashMap::new();
        let entry_key = key_of(entry);
        let mut queue = vec![entry.to_path_buf()];
        seen.insert(entry_key.clone());
        while let Some(file) = queue.pop() {
            let key = key_of(&file);
            let source = read_cjs_source(&file)?;
            let lex = cjs_lex(&source);
            let specs: Vec<String> = lex.requires.clone();
            let has_dev = specs.iter().any(|s| s.contains(".development."));
            let mut map = Vec::new();
            let mut re = Vec::new();
            for spec in specs {
                if has_dev && (spec.contains(".production.") || spec.contains(".profiling.")) {
                    map.push((spec, None));
                    continue;
                }
                // `require("events")` is the installed `events` package when
                // there is one, as in the production build; `node:` never is.
                let resolved = if spec.starts_with("node:") {
                    None
                } else {
                    resolver.resolve_fresh(&spec, &file).ok()
                };
                match resolved {
                    Some(r) if can_be_required(&r) => {
                        let k = key_of(&r);
                        if lex.reexports.contains(&spec) {
                            re.push(k.clone());
                        }
                        if seen.insert(k.clone()) {
                            queue.push(r);
                        }
                        map.push((spec, Some(k)));
                    }
                    _ => map.push((spec, None)),
                }
            }
            maps.insert(key.clone(), map);
            reexports.insert(key.clone(), re);
            names_of.insert(key.clone(), lex.names);
            order.push((key, file));
        }
        order.sort_by(|a, b| a.0.cmp(&b.0));

        // Named exports: the entry's names plus those of modules it
        // re-exports wholesale, transitively.
        let mut names: std::collections::BTreeSet<String> = Default::default();
        let mut stack = vec![entry_key.clone()];
        let mut visited: HashSet<String> = HashSet::new();
        while let Some(k) = stack.pop() {
            if !visited.insert(k.clone()) {
                continue;
            }
            names.extend(names_of.get(&k).cloned().unwrap_or_default());
            stack.extend(reexports.get(&k).cloned().unwrap_or_default());
        }
        names.remove("default");
        names.remove("__esModule");

        let js = |s: &str| serde_json::to_string(s).unwrap_or_else(|_| "\"\"".into());
        let mut out = format!(
            "// Pledge pre-bundled: {specifier} (CommonJS, {} files)\n{DEP_RUNTIME}",
            order.len()
        );
        for (key, file) in &order {
            let source = read_cjs_source(file)?;
            let map: Vec<String> = maps[key]
                .iter()
                .map(|(s, k)| {
                    format!(
                        "{}:{}",
                        js(s),
                        k.as_deref().map(js).unwrap_or_else(|| "null".into())
                    )
                })
                .collect();
            out.push_str(&format!(
                "R.def({},{{{}}},function(module,exports,require,process,global){{\n{}\n}});\n",
                js(key),
                map.join(","),
                source
            ));
        }
        out.push_str(&format!(
            "var __m=R.req({});\nexport default (__m&&__m.__esModule?__m.default:__m);\n",
            js(&entry_key)
        ));
        for (i, n) in names.iter().enumerate() {
            out.push_str(&format!("var __e{i}=__m[{}];\n", js(n)));
            if crate::is_valid_js_ident(n) {
                out.push_str(&format!("export {{ __e{i} as {n} }};\n"));
            } else {
                out.push_str(&format!("export {{ __e{i} as {} }};\n", js(n)));
            }
        }
        Ok(out)
    }

    /// Generate an ESM wrapper for a CJS module
    pub fn cjs_to_esm_wrapper(specifier: &str, cjs_source: &str) -> String {
        // Create an ESM wrapper that imports the CJS module and re-exports
        let _safe_name = specifier
            .replace('/', "_")
            .replace('@', "")
            .replace('-', "_");

        format!(
            r#"// Pledge pre-bundled: {} (CJS → ESM interop)
const __pledge_cjs_module = {{}};
const __pledge_require = (id) => __pledge_cjs_module.exports || {{}};
const module = {{ exports: __pledge_cjs_module }};
const exports = __pledge_cjs_module;
const require = __pledge_require;

{}
const __pledge_default = module.exports;

export default __pledge_default;
export const __pledge_named = new Proxy(__pledge_default, {{
    get: (target, prop) => target[prop]
}});
"#,
            specifier, cjs_source
        )
    }

    /// Get the pre-bundled dependency info for a specifier
    pub fn get_dep(&self, specifier: &str) -> Option<&PreBundledDep> {
        self.deps.get(specifier)
    }

    /// Get all pre-bundled dependencies
    pub fn deps(&self) -> &HashMap<String, PreBundledDep> {
        &self.deps
    }
}

/// Registry shared by every CommonJS pre-bundle (see
/// [`DepBundler::bundle_cjs`]).
const DEP_RUNTIME: &str = concat!(
    "var R=globalThis.__pp_deps||(globalThis.__pp_deps={m:{},c:{},",
    "process:{env:{NODE_ENV:\"development\"},browser:true}});\n",
    "R.def=R.def||function(k,map,f){if(!R.m[k])R.m[k]={map:map,f:f}};\n",
    "R.req=R.req||function(k){var c=R.c[k];if(c)return c.exports;var d=R.m[k];\n",
    "  if(!d)throw new Error(\"[pledge] dependency module not bundled: \"+k);\n",
    "  var m={exports:{}};R.c[k]=m;\n",
    "  d.f.call(m.exports,m,m.exports,function(s){var t=d.map[s];\n",
    "    if(!t)throw new Error(\"[pledge] cannot require \"+s+\" from \"+k+\" in the browser\");\n",
    "    return R.req(t)},R.process,globalThis);\n",
    "  return m.exports};\n",
);

/// A file `require()` can load from a pre-bundle: CommonJS or JSON. A native
/// addon cannot run in a browser, and an ES module inside a function is a
/// syntax error that took the whole pre-bundle down.
fn can_be_required(file: &Path) -> bool {
    if pledgepack_resolver::is_browser_disabled_module(file) {
        return true;
    }
    match file.extension().and_then(|e| e.to_str()) {
        Some("json") => true,
        Some("js" | "cjs") => read_dep_source(file).is_ok_and(|s| !esm_shape(&s).is_esm),
        _ => false,
    }
}

/// [`read_dep_source`] as the body of a CommonJS module: JSON becomes its
/// value, a `#!` line (a syntax error inside a function) a comment.
fn read_cjs_source(file: &Path) -> Result<String> {
    let source = read_dep_source(file)?;
    if file.extension().is_some_and(|e| e == "json") {
        let value: serde_json::Value = serde_json::from_str(source.trim_start_matches('\u{feff}'))
            .map_err(|e| anyhow::anyhow!("{}: {e}", crate::display_path(file)))?;
        return Ok(format!("module.exports = {value};"));
    }
    if source.starts_with("#!") {
        return Ok(format!("//{source}"));
    }
    Ok(source)
}

/// Where a bare import was found.
struct Found {
    importer: PathBuf,
    /// Reached from an entry (a page will load it), not just present in a
    /// source folder.
    reachable: bool,
}

/// The project's bare imports: every one reachable from the entries, the
/// scripts of `index.html` and pledgejs's generated entries, wherever the
/// files are. A PledgeStack app also counts its source folders: its pages
/// are not all entries yet when the server starts.
fn scan_project(
    config: &PledgeConfig,
    resolver: &pledgepack_resolver::Resolver,
) -> std::collections::BTreeMap<String, Found> {
    let root = &config.root;
    let mut roots: Vec<PathBuf> = config.entry.iter().map(|e| root.join(e)).collect();
    for dir in [None, config.resolve_base_dir()] {
        let dir = dir.map_or_else(|| root.clone(), |d| root.join(d));
        if let Ok(html) = std::fs::read_to_string(dir.join("index.html")) {
            for src in crate::html::module_scripts(&html) {
                roots.push(match src.strip_prefix('/') {
                    Some(rel) => root.join(rel),
                    None => dir.join(src),
                });
            }
        }
    }
    // File routes: every page of the app folder is an entry.
    if let Some(app) = config.resolve_app_dir() {
        collect_sources(&root.join(app), &mut roots);
    }
    let generated = root.join(".pledge/gen");
    collect_sources(&generated, &mut roots);
    let mut folders = Vec::new();
    if config.dev_server.contract.is_some() || generated.is_dir() {
        for d in ["src", "app", "components", "lib"] {
            collect_sources(&root.join(d), &mut folders);
        }
    }

    let mut out = std::collections::BTreeMap::new();
    let mut seen: HashSet<PathBuf> = HashSet::new();
    let mut queue: Vec<(PathBuf, bool)> = folders.into_iter().map(|f| (f, false)).collect();
    // Popped first: a file reached both ways counts as reachable.
    queue.extend(roots.into_iter().map(|f| (f, true)));
    while let Some((file, reachable)) = queue.pop() {
        let file = file.canonicalize().unwrap_or(file);
        if !seen.insert(file.clone()) {
            continue;
        }
        let kind = crate::module::ModuleKind::from_path(&file);
        let Ok(source) = std::fs::read_to_string(&file) else {
            continue;
        };
        for spec in crate::import_scan::dependencies(&source, &file, kind) {
            let spec = spec.split('?').next().unwrap_or(&spec).to_string();
            let bare = crate::import_scan::is_bare(&spec);
            let own = resolver
                .resolve(&spec, &file)
                .ok()
                .filter(|p| project_file_url(p, root).is_some());
            if let Some(next) = own {
                queue.push((next, reachable));
                // An alias is recorded too, with its own URL.
                if !bare {
                    continue;
                }
            }
            if bare {
                out.entry(spec)
                    .and_modify(|f: &mut Found| f.reachable |= reachable)
                    .or_insert(Found {
                        importer: file.clone(),
                        reachable,
                    });
            }
        }
    }

    // Imports that exist only after transforming: the automatic JSX
    // runtime (dev uses `jsx-dev-runtime`) and, with Fast Refresh, the
    // refresh runtime the dev server serves. Without them these fall
    // back to per-file serving and a second copy of React.
    let mut implied: Vec<&str> = Vec::new();
    let has_react = out.keys().any(|i| i == "react" || i.starts_with("react/"));
    let has_react_dom = out.keys().any(|i| i == "react-dom" || i.starts_with("react-dom/"));
    if crate::transform::jsx_import_source(config) == "react" && (has_react || has_react_dom) {
        implied.extend(["react/jsx-dev-runtime", "react/jsx-runtime"]);
    }
    // Pre-bundle ReactDOM alongside React so dev never needs esm.sh for it.
    // `react-dom/client` is what `pledgestack/client` and hydration code import.
    if has_react {
        implied.push("react-dom");
        implied.push("react-dom/client");
    }
    if crate::refresh::enabled(config) {
        implied.push("react-refresh/runtime");
    }
    for spec in implied {
        out.entry(spec.to_string()).or_insert_with(|| Found {
            importer: root.join("index.js"),
            reachable: true,
        });
    }
    out
}

/// Every script below `dir`, without `node_modules` and hidden folders.
fn collect_sources(dir: &Path, out: &mut Vec<PathBuf>) {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    let mut entries: Vec<_> = entries.flatten().map(|e| e.path()).collect();
    entries.sort();
    for path in entries {
        let name = path.file_name().map(|n| n.to_string_lossy().into_owned());
        let name = name.unwrap_or_default();
        if path.is_dir() {
            if name != "node_modules" && !name.starts_with('.') {
                collect_sources(&path, out);
            }
        } else if crate::import_scan::is_script(crate::module::ModuleKind::from_path(&path))
            && ![".d.ts", ".d.mts", ".d.cts"]
                .iter()
                .any(|e| name.ends_with(e))
        {
            out.push(path);
        }
    }
}

/// The address of a file of the project itself (`/components/Button.tsx`), or
/// `None` for one outside `root` or inside a `node_modules`.
pub fn project_file_url(file: &Path, root: &Path) -> Option<String> {
    let real = |p: &Path| {
        let p = p.canonicalize().unwrap_or_else(|_| p.to_path_buf());
        crate::normalize_path(&p)
    };
    let (file, root) = (real(file), real(root));
    let rel = file.strip_prefix(root.trim_end_matches('/'))?;
    let inside =
        rel.starts_with('/') && !rel.split('/').any(|s| matches!(s, "node_modules" | ".."));
    inside.then(|| rel.to_string())
}

/// Source of a file of a pre-bundled dependency. A package.json `browser`
/// map entry set to `false` resolves to a virtual empty module that is not
/// on disk (ROADMAP-2 goal 155).
fn read_dep_source(file: &Path) -> Result<String> {
    if pledgepack_resolver::is_browser_disabled_module(file) {
        return Ok(String::new());
    }
    Ok(std::fs::read_to_string(file)?)
}

/// Module syntax of a dependency's entry file.
#[derive(Debug, Default, PartialEq)]
struct EsmShape {
    /// It has `import`/`export` declarations (or `import.meta`).
    is_esm: bool,
    /// It exports a default: `export default …`, `export { x as default }`,
    /// `export { default } from …` (BUGS-2026-12-17 pledgepack #34).
    has_default: bool,
}

/// Whether a script is CommonJS: it uses `require`, `exports` or `module` and
/// has no module syntax.
pub fn is_commonjs(source: &str) -> bool {
    ["module.exports", "exports.", "exports[", "require("]
        .iter()
        .any(|s| source.contains(s))
        && !esm_shape(source).is_esm
}

/// Parse `source` as a module and report its [`EsmShape`]. A file that does
/// not parse falls back to the old substring checks.
fn esm_shape(source: &str) -> EsmShape {
    use oxc::ast::ast::*;
    let allocator = oxc::allocator::Allocator::default();
    let ret = oxc::parser::Parser::new(&allocator, source, oxc::span::SourceType::mjs()).parse();
    if ret.panicked {
        return EsmShape {
            is_esm: source.contains("export ") || source.contains("import "),
            has_default: source.contains("export default"),
        };
    }
    let mut shape = EsmShape {
        is_esm: ret.module_record.has_module_syntax,
        has_default: false,
    };
    for stmt in &ret.program.body {
        match stmt {
            Statement::ExportDefaultDeclaration(_) => shape.has_default = true,
            Statement::ExportNamedDeclaration(d)
                if d.specifiers
                    .iter()
                    .any(|s| s.exported.name().as_str() == "default") =>
            {
                shape.has_default = true;
            }
            _ => {}
        }
    }
    shape
}

/// What a CommonJS lexer pass finds in one file.
#[derive(Debug, Default)]
struct CjsLex {
    /// Literal `require("x")` specifiers, in source order, deduplicated.
    requires: Vec<String>,
    /// Specifiers assigned wholesale: `module.exports = require("x")`.
    reexports: Vec<String>,
    /// Export names: `exports.x =`, `module.exports.x =`, `exports["x"] =`,
    /// `Object.defineProperty(exports, "x", …)`, `module.exports = { x }`.
    names: Vec<String>,
}

fn cjs_lex(source: &str) -> CjsLex {
    use oxc::ast::ast::*;
    use oxc::ast_visit::Visit;
    let allocator = oxc::allocator::Allocator::default();
    let ret = oxc::parser::Parser::new(&allocator, source, oxc::span::SourceType::cjs()).parse();
    fn lit(e: &Expression<'_>) -> Option<String> {
        match e {
            Expression::StringLiteral(s) => Some(s.value.to_string()),
            Expression::TemplateLiteral(t) if t.expressions.is_empty() => {
                t.quasis.first().map(|q| q.value.raw.to_string())
            }
            _ => None,
        }
    }
    fn require_spec(e: &Expression<'_>) -> Option<String> {
        match e {
            Expression::CallExpression(c) => match &c.callee {
                Expression::Identifier(id) if id.name == "require" && c.arguments.len() == 1 => {
                    c.arguments[0].as_expression().and_then(lit)
                }
                _ => None,
            },
            Expression::ParenthesizedExpression(p) => require_spec(&p.expression),
            _ => None,
        }
    }
    /// `exports` or `module.exports`.
    fn is_exports(e: &Expression<'_>) -> bool {
        match e {
            Expression::Identifier(id) => id.name == "exports",
            Expression::StaticMemberExpression(m) => {
                m.property.name == "exports"
                    && matches!(&m.object, Expression::Identifier(id) if id.name == "module")
            }
            _ => false,
        }
    }
    #[derive(Default)]
    struct V {
        lex: CjsLex,
    }
    impl V {
        fn name(&mut self, n: String) {
            if !self.lex.names.contains(&n) {
                self.lex.names.push(n);
            }
        }
    }
    impl<'a> Visit<'a> for V {
        fn visit_call_expression(&mut self, it: &CallExpression<'a>) {
            if let Expression::Identifier(id) = &it.callee
                && id.name == "require"
                && it.arguments.len() == 1
                && let Some(s) = it.arguments[0].as_expression().and_then(lit)
                && !self.lex.requires.contains(&s)
            {
                self.lex.requires.push(s);
            }
            // Object.defineProperty(exports, "x", …)
            if let Expression::StaticMemberExpression(m) = &it.callee
                && m.property.name == "defineProperty"
                && matches!(&m.object, Expression::Identifier(o) if o.name == "Object")
                && it.arguments.len() >= 2
                && it.arguments[0].as_expression().is_some_and(is_exports)
                && let Some(n) = it.arguments[1].as_expression().and_then(lit)
            {
                self.name(n);
            }
            oxc::ast_visit::walk::walk_call_expression(self, it);
        }
        fn visit_assignment_expression(&mut self, it: &AssignmentExpression<'a>) {
            match &it.left {
                // exports.x = … / module.exports.x = …
                AssignmentTarget::StaticMemberExpression(m) if is_exports(&m.object) => {
                    self.name(m.property.name.to_string());
                }
                AssignmentTarget::ComputedMemberExpression(m) if is_exports(&m.object) => {
                    if let Some(n) = lit(&m.expression) {
                        self.name(n);
                    }
                }
                _ => {}
            }
            // module.exports = require("x") / module.exports = { a, b: … }
            if let AssignmentTarget::StaticMemberExpression(m) = &it.left
                && m.property.name == "exports"
                && matches!(&m.object, Expression::Identifier(id) if id.name == "module")
            {
                if let Some(s) = require_spec(&it.right) {
                    if !self.lex.reexports.contains(&s) {
                        self.lex.reexports.push(s);
                    }
                } else if let Expression::ObjectExpression(o) = &it.right {
                    for p in &o.properties {
                        if let ObjectPropertyKind::ObjectProperty(p) = p
                            && let Some(n) = p.key.static_name()
                        {
                            self.name(n.to_string());
                        }
                    }
                }
            }
            oxc::ast_visit::walk::walk_assignment_expression(self, it);
        }
    }
    let mut v = V::default();
    v.visit_program(&ret.program);
    v.lex
}

impl Default for DepBundler {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cjs_lexer_finds_requires_reexports_and_names() {
        let lex = cjs_lex(
            "'use strict';\nif (process.env.NODE_ENV === 'production') { module.exports = require('./a.production.js'); } else { module.exports = require('./a.development.js'); }\nexports.x = 1; module.exports.y = 2; exports['z-z'] = 3;\nObject.defineProperty(exports, '__esModule', { value: true });\nconst fs = require('fs');\n",
        );
        assert_eq!(
            lex.requires,
            ["./a.production.js", "./a.development.js", "fs"]
        );
        assert_eq!(lex.reexports, ["./a.production.js", "./a.development.js"]);
        assert_eq!(lex.names, ["x", "y", "z-z", "__esModule"]);
        let lex = cjs_lex("module.exports = { a, b: 1, 'c': 2 };");
        assert_eq!(lex.names, ["a", "b", "c"]);
    }

    /// Goals 133/134: two CommonJS pre-bundles that both contain a package
    /// share one instance of it (React and ReactDOM must see the same
    /// React), named exports follow `module.exports = require(...)`, and
    /// the production build behind a NODE_ENV check is not bundled.
    #[test]
    fn cjs_prebundles_share_one_instance_and_export_names() {
        let t = tempfile::tempdir().unwrap();
        let root = t.path();
        let w = |rel: &str, body: &str| {
            let p = root.join(rel);
            std::fs::create_dir_all(p.parent().unwrap()).unwrap();
            std::fs::write(p, body).unwrap();
        };
        w(
            "node_modules/core/package.json",
            r#"{"name":"core","main":"index.js"}"#,
        );
        w(
            "node_modules/core/index.js",
            "if (process.env.NODE_ENV === 'production') { module.exports = require('./cjs/core.production.js'); } else { module.exports = require('./cjs/core.development.js'); }\n",
        );
        w(
            "node_modules/core/cjs/core.production.js",
            "PRODUCTION_BUILD_MARKER;\n",
        );
        w(
            "node_modules/core/cjs/core.development.js",
            "var n = 0; exports.next = function () { return ++n; }; exports.version = 'dev';\n",
        );
        w(
            "node_modules/ui/package.json",
            r#"{"name":"ui","main":"index.js"}"#,
        );
        w(
            "node_modules/ui/index.js",
            "var core = require('core');\nexports.render = function () { return 'ui:' + core.next(); };\n",
        );
        let nm = root.join("node_modules").canonicalize().unwrap();
        let resolver = pledgepack_resolver::Resolver::new(
            root.to_path_buf(),
            [".js".to_string(), ".json".to_string()].to_vec(),
            Vec::new(),
        );
        let core =
            DepBundler::bundle_cjs("core", &nm.join("core/index.js"), &nm, &resolver).unwrap();
        let ui = DepBundler::bundle_cjs("ui", &nm.join("ui/index.js"), &nm, &resolver).unwrap();
        assert!(!core.contains("PRODUCTION_BUILD_MARKER"), "{core}");
        assert!(core.contains("export { __e0 as next }"), "{core}");
        assert!(ui.contains("core/cjs/core.development.js"), "{ui}");
        std::fs::write(root.join("core.mjs"), &core).unwrap();
        std::fs::write(root.join("ui.mjs"), &ui).unwrap();
        std::fs::write(
            root.join("main.mjs"),
            "import { render } from './ui.mjs';\nimport core, { next, version } from './core.mjs';\nconsole.log(JSON.stringify([render(), next(), core.next(), version]));\n",
        )
        .unwrap();
        let Ok(o) = std::process::Command::new("node")
            .arg("main.mjs")
            .current_dir(root)
            .output()
        else {
            eprintln!("node not installed; skipping the run");
            return;
        };
        assert!(o.status.success(), "{}", String::from_utf8_lossy(&o.stderr));
        assert_eq!(
            String::from_utf8_lossy(&o.stdout).trim(),
            r#"["ui:1",2,3,"dev"]"#
        );
    }

    /// BUGS-2026-12-17 pledgepack #34/#35: module kind and default export
    /// come from the syntax, not from substrings in comments or strings.
    #[test]
    fn an_alias_loads_the_project_file_and_a_package_its_bundle() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        for (file, source) in [
            (
                "app/page.tsx",
                "import { b } from '@/components/Button'; import { p } from 'pkg';",
            ),
            ("components/Button.tsx", "export const b = 1;"),
            ("node_modules/pkg/index.js", "export const p = 1;"),
            ("node_modules/pkg/package.json", r#"{"main":"index.js"}"#),
        ] {
            let file = root.join(file);
            std::fs::create_dir_all(file.parent().unwrap()).unwrap();
            std::fs::write(file, source).unwrap();
        }
        let config = PledgeConfig {
            root: root.to_path_buf(),
            resolve_alias: vec![crate::PathAlias {
                from: "@/components".to_string(),
                to: "./components".to_string(),
            }],
            ..Default::default()
        };
        let deps = DepBundler::new().pre_bundle(&config).unwrap();
        let url = |s: &str| deps.iter().find(|d| d.specifier == s).map(|d| &*d.url);
        assert_eq!(url("@/components/Button"), Some("/components/Button.tsx"));
        assert_eq!(url("pkg"), Some("/node_modules/.pledge-deps/pkg.js"));
        assert_eq!(project_file_url(&root.join("../x.ts"), root), None);
    }

    #[test]
    fn esm_shape_reads_syntax_not_text() {
        let cjs = "// import thing from 'x' -- see docs; export default is not used\n\
                   module.exports = { a: 1 };\n";
        assert_eq!(esm_shape(cjs), EsmShape::default());
        let named_default = "function Foo() {}\nexport { Foo as default };\n";
        assert_eq!(
            esm_shape(named_default),
            EsmShape {
                is_esm: true,
                has_default: true
            }
        );
        let reexported = "export { default } from './impl.js';\n";
        assert!(esm_shape(reexported).has_default);
        let no_default = "export const x = 1; // export default later\n";
        assert_eq!(
            esm_shape(no_default),
            EsmShape {
                is_esm: true,
                has_default: false
            }
        );
        let shim = DepBundler::esm_shim(
            "foo",
            Path::new("/nm/foo/index.js"),
            Path::new("/nm"),
            esm_shape(named_default).has_default,
        );
        assert!(shim.contains("export { default } from"), "{shim}");
    }

    #[test]
    fn test_is_bare_specifier() {
        use crate::import_scan::is_bare;
        assert!(is_bare("react"));
        assert!(is_bare("@tanstack/router"));
        assert!(!is_bare("./foo"));
        assert!(!is_bare("../bar"));
        assert!(!is_bare("/abs/path"));
    }

    fn project(files: &[(&str, &str)]) -> (tempfile::TempDir, PledgeConfig) {
        let dir = tempfile::tempdir().unwrap();
        for (file, source) in files {
            let file = dir.path().join(file);
            std::fs::create_dir_all(file.parent().unwrap()).unwrap();
            std::fs::write(file, source).unwrap();
        }
        let config = PledgeConfig {
            root: dir.path().to_path_buf(),
            entry: vec!["src/index.ts".to_string()],
            ..Default::default()
        };
        (dir, config)
    }

    fn scanned(config: &PledgeConfig) -> Vec<String> {
        scan_project(config, &crate::engine::module_resolver(config))
            .into_keys()
            .filter(|s| !s.starts_with("react/jsx"))
            .collect()
    }

    #[test]
    fn test_extract_bare_imports() {
        let (_dir, config) = project(&[(
            "src/index.ts",
            r#"
            import React from "react";
            import { createRoot } from "react-dom/client";
            import { defineConfig } from "pledgepack";
            import "./local.css";
            import "../utils.js";
        "#,
        )]);
        let imports = scanned(&config);
        assert!(imports.contains(&"react".to_string()));
        assert!(imports.contains(&"react-dom/client".to_string()));
        assert!(imports.contains(&"pledgepack".to_string()));
        assert!(!imports.contains(&"./local.css".to_string()));
        assert!(!imports.contains(&"../utils.js".to_string()));
    }

    /// Packages are found by following imports, in whatever folder the
    /// importing file is, and only in code: not in comments, strings or
    /// type-only imports.
    #[test]
    fn packages_are_found_in_any_imported_folder_and_only_in_code() {
        let (_dir, config) = project(&[
            (
                "src/index.ts",
                "// import x from \"commented\";\nconst s = `import y from \"in-string\"`;\nimport type { T } from \"types-only\";\nimport \"../widgets/a\";\nimport(\"lazy-pkg\");\nimport \"node:fs\";\nimport \"https://x.test/y.js\";\n",
            ),
            ("widgets/a.ts", "import \"far-pkg/sub\";\n"),
            ("src/unused.ts", "import \"never-loaded\";\n"),
            (
                "index.html",
                "<script type=\"module\" src=\"/tools/panel.ts\"></script>",
            ),
            ("tools/panel.ts", "import \"html-pkg\";\n"),
        ]);
        assert_eq!(scanned(&config), ["far-pkg/sub", "html-pkg", "lazy-pkg"]);
    }

    #[test]
    fn a_commonjs_package_can_require_json_and_an_installed_builtin() {
        let (dir, config) = project(&[
            ("src/index.ts", "import \"pkg\";"),
            ("node_modules/pkg/package.json", r#"{"main":"i.js","v":7}"#),
            (
                "node_modules/pkg/i.js",
                "#!/usr/bin/env node\nexports.v = require('./package.json').v; exports.e = require('events').name;",
            ),
            ("node_modules/events/package.json", r#"{"main":"e.js"}"#),
            ("node_modules/events/e.js", "exports.name = 'ev';"),
        ]);
        let deps = DepBundler::new().pre_bundle(&config).unwrap();
        let pkg = deps.iter().find(|d| d.specifier == "pkg").unwrap();
        let main = dir.path().join("main.mjs");
        std::fs::copy(&pkg.output_path, dir.path().join("pkg.mjs")).unwrap();
        std::fs::write(
            &main,
            "import { v, e } from './pkg.mjs'; console.log(v, e);",
        )
        .unwrap();
        let Ok(o) = std::process::Command::new("node").arg(&main).output() else {
            return;
        };
        assert_eq!(
            String::from_utf8_lossy(&o.stdout).trim(),
            "7 ev",
            "{}",
            String::from_utf8_lossy(&o.stderr)
        );
    }

    /// `a` needs c@1, `b` needs c@2: each gets its own.
    #[test]
    fn two_versions_of_a_package_stay_apart() {
        let (dir, config) = project(&[
            ("src/index.ts", "import \"c\";"),
            ("node_modules/c/index.js", "exports.v = 1;"),
            ("node_modules/b/index.js", "export * from 'c';"),
            ("node_modules/b/node_modules/c/index.js", "exports.v = 2;"),
            ("node_modules/a_b/index.js", "exports.n = 'a_b';"),
            ("node_modules/a/b.js", "exports.n = 'a/b';"),
        ]);
        let resolver = crate::engine::module_resolver(&config);
        let mut b = DepBundler::new();
        let mut get = |spec: &str, from: &str| {
            let dep = b
                .dependency(spec, &dir.path().join(from), &config, &resolver)
                .unwrap();
            (dep.url, std::fs::read_to_string(dep.output_path).unwrap())
        };
        let top = get("c", "src/index.ts");
        let nested = get("c", "node_modules/b/index.js");
        assert_eq!(top.0, "/node_modules/.pledge-deps/c.js");
        assert_ne!(top.0, nested.0);
        assert!(top.1.contains("v = 1") && nested.1.contains("v = 2"));
        assert_eq!(get("c", "src/index.ts").0, top.0);
        assert_eq!(get("c", "node_modules/b/index.js").0, nested.0);
        assert!(get("a_b", "src/index.ts").1.contains("'a_b'"));
        assert!(get("a/b", "src/index.ts").1.contains("'a/b'"));
    }
}
