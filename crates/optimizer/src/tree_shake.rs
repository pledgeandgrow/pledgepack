//! Export-aware module tree shaking.
//!
//! The graph's BFS reachability keeps every transitively imported module.
//! This pass goes one level deeper: it tracks *which bindings* each import
//! statement demands, propagates that demand through re-export chains
//! (`export { a } from "./a"` barrel files), and drops a reachable module
//! when every edge into it is provably dead —
//!
//!   * `import "x"` (side-effect-only) where `x` has no side effects, or
//!   * a binding/re-export edge whose demanded names are all unused, again
//!     only when the target has no side effects.
//!
//! A module "has no side effects" when its AST has no eval-time effects
//! ([`crate::side_effects`]) *or* its nearest `package.json` declares
//! `"sideEffects": false` (or an array that doesn't list the file) — the
//! webpack/rollup convention for dead-code-friendly packages.
//!
//! Dropping is at module granularity: the emit layer still writes a
//! `__pp.def` stub so importers' `__pp.req` calls resolve to an empty
//! exports object — this is why dead edges are only removed when the target
//! cannot have run side effects anyway.

use crate::side_effects::{self, ModuleAnalysis};
use pledgepack_core::module::{ModuleId, ModuleKind, ResolvedModule};
use rayon::prelude::*;
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};

/// Module kinds eligible for dropping. Other kinds (CSS, JSON, assets,
/// Vue/Svelte/Astro components) feed non-JS pipelines where a "dead" module
/// still produces output (e.g. a CSS file), so they are always kept.
fn eligible_kind(kind: ModuleKind) -> bool {
    matches!(
        kind,
        ModuleKind::JavaScript | ModuleKind::TypeScript | ModuleKind::Jsx | ModuleKind::Tsx
    )
}

/// `package.json` `"sideEffects"` for the package containing `module_path`.
///
/// * `Some(true)` — the module is declared side-effect-free.
/// * `Some(false)` — declared (or defaulted) to have side effects.
/// * `None` — no `package.json` with a `sideEffects` field found; the caller
///   falls back to AST analysis.
///
/// The nearest `package.json` of each directory and the parsed files are
/// cached in `cache`, so a build stats each directory once rather than every
/// directory above every module. The answer itself is per module: with an
/// array `sideEffects`, modules of one package differ.
fn package_side_effect_free(module_path: &Path, cache: &mut PkgSideEffects) -> Option<bool> {
    let pkg_dir = cache.nearest_package_dir(module_path.parent()?)?;
    let pkg = cache
        .packages
        .entry(pkg_dir.clone())
        .or_insert_with(|| {
            std::fs::read_to_string(pkg_dir.join("package.json"))
                .ok()
                .and_then(|c| serde_json::from_str::<serde_json::Value>(&c).ok())
        })
        .as_ref()?;
    side_effect_flag(pkg, module_path, &pkg_dir)
}

/// Per-build cache for [`package_side_effect_free`].
#[derive(Default)]
struct PkgSideEffects {
    /// Directory → nearest directory at or above it holding a package.json.
    nearest: HashMap<PathBuf, Option<PathBuf>>,
    /// Package directory → its parsed package.json (`None`: unreadable).
    packages: HashMap<PathBuf, Option<serde_json::Value>>,
}

impl PkgSideEffects {
    fn nearest_package_dir(&mut self, start: &Path) -> Option<PathBuf> {
        let mut walked: Vec<PathBuf> = Vec::new();
        let mut dir = Some(start);
        let found = loop {
            let Some(d) = dir else { break None };
            if let Some(hit) = self.nearest.get(d) {
                break hit.clone();
            }
            walked.push(d.to_path_buf());
            if d.join("package.json").is_file() {
                break Some(d.to_path_buf());
            }
            dir = d.parent();
        };
        for d in walked {
            self.nearest.insert(d, found.clone());
        }
        found
    }
}

/// Interpret one package.json's `sideEffects` field for `module_path`.
fn side_effect_flag(pkg: &serde_json::Value, module_path: &Path, pkg_dir: &Path) -> Option<bool> {
    match pkg.get("sideEffects") {
        Some(serde_json::Value::Bool(b)) => Some(!b),
        Some(serde_json::Value::Array(list)) => {
            // Array lists the files that DO have side effects; anything not
            // matched is free. Patterns are package-relative globs.
            let rel = module_path
                .strip_prefix(pkg_dir)
                .unwrap_or(module_path)
                .to_string_lossy()
                .replace('\\', "/");
            let mut builder = globset::GlobSetBuilder::new();
            for pat in list.iter().filter_map(|v| v.as_str()) {
                let pat = pat.trim_start_matches("./");
                if let Ok(g) = globset::Glob::new(pat) {
                    builder.add(g);
                }
            }
            let set = builder.build().ok()?;
            Some(!set.is_match(&rel))
        }
        // Field absent (or not a bool/array) on this package.json → keep
        // looking? No — bundler semantics consult the *nearest*
        // package.json; an absent field means "unknown" (`None`), and the
        // caller falls back to AST analysis. `Some(false)` here used to
        // force every such module to "has side effects".
        _ => None,
    }
}

/// Normalized path for comparison: forward slashes, `.`/`..` resolved
/// lexically, lowercase (Windows/macOS filesystems are case-insensitive).
fn normalize(path: &Path) -> String {
    let mut parts: Vec<String> = Vec::new();
    for comp in path.components() {
        let s = comp.as_os_str().to_string_lossy().to_string();
        match s.as_str() {
            "." => {}
            ".." => {
                parts.pop();
            }
            _ => parts.push(s),
        }
    }
    // Keep a root/prefix component ("/", "C:\") intact: components() already
    // yields Prefix/RootDir as their own items with a non-".." os_str, so the
    // loop above preserves them.
    parts.join("/").to_lowercase()
}

/// Candidate on-disk paths for a relative specifier — the bare path, each
/// extension appended, and `index.*` inside it as a directory.
const EXTS: &[&str] = &[
    "ts", "tsx", "js", "jsx", "mjs", "cjs", "mts", "cts", "json", "css", "vue", "svelte",
];

fn relative_candidates(base_dir: &Path, spec: &str) -> Vec<String> {
    let joined = base_dir.join(spec);
    let mut out = vec![normalize(&joined)];
    for e in EXTS {
        out.push(normalize(&joined.with_extension(e)));
        out.push(normalize(&joined.join(format!("index.{e}"))));
    }
    // `./x.js` may point at `x.ts` (TS ESM convention).
    if let Some(ext) = joined.extension().and_then(|e| e.to_str())
        && matches!(ext, "js" | "jsx" | "mjs" | "cjs")
    {
        for e in ["ts", "tsx", "js", "jsx"] {
            out.push(normalize(&joined.with_extension(e)));
        }
    }
    out
}

/// Package name a bare specifier refers to (`pkg`, `@scope/pkg`).
fn bare_package_name(spec: &str) -> Option<&str> {
    if spec.starts_with('.') || spec.starts_with('/') || spec.starts_with('#') || spec.is_empty() {
        return None;
    }
    if spec.starts_with('@') {
        // "@scope/name[/sub…]" — the package ends at the second '/'.
        let mut slashes = spec.match_indices('/');
        slashes.next()?; // the scope separator must exist for a scoped name
        Some(match slashes.next() {
            Some((idx, _)) => &spec[..idx],
            None => spec,
        })
    } else {
        spec.split('/').next()
    }
}

/// Map one parsed specifier to the dep ModuleId it resolved to.
///
/// Relative specifiers are probed against dep paths directly; bare specifiers
/// match by package name plus subpath when the specifier names one
/// (`pkg/styles` → `node_modules/pkg/styles.*`), otherwise by package name
/// alone. Aliases and ambiguous matches return `None` — treated as
/// unconditionally-keeping edges.
fn match_dep(
    spec: &str,
    importer_dir: &Path,
    dep_ids: &[ModuleId],
    dep_paths: &HashMap<ModuleId, String>,
) -> Option<ModuleId> {
    if spec.starts_with("./") || spec.starts_with("../") || spec == "." || spec == ".." {
        let joined = importer_dir.join(spec);
        if joined.file_name().is_none() {
            // `..`-terminated: `with_extension` is a no-op there; keep the
            // general candidate list.
            let candidates = relative_candidates(importer_dir, spec);
            return dep_ids
                .iter()
                .find(|id| {
                    dep_paths
                        .get(id)
                        .is_some_and(|p| candidates.iter().any(|c| c == p))
                })
                .copied();
        }
        // The same set as `relative_candidates` (the path itself, any
        // extension in EXTS in place of its own, `index.<ext>` inside it),
        // tested against each dep instead of normalizing ~30 strings per
        // import (most of `analyze_demand` on large graphs).
        let base = normalize(&joined);
        let stem = normalize(&joined.with_extension(""));
        let is_candidate = |p: &str| {
            p == base
                || p.strip_prefix(stem.as_str())
                    .and_then(|r| r.strip_prefix('.'))
                    .is_some_and(|e| EXTS.contains(&e))
                || p.strip_prefix(base.as_str())
                    .and_then(|r| r.strip_prefix("/index."))
                    .is_some_and(|e| EXTS.contains(&e))
        };
        dep_ids
            .iter()
            .find(|id| dep_paths.get(id).is_some_and(|p| is_candidate(p)))
            .copied()
    } else if let Some(pkg) = bare_package_name(spec) {
        let pkg_lower = pkg.to_lowercase();
        // Split off any subpath: `pkg` or `pkg/styles` or `@scope/pkg/styles`.
        let (_, subpath) = split_pkg_subpath(spec);
        // Exact-subpath match first: `pkg/styles` → a file under `node_modules/pkg/styles/`
        // or `node_modules/pkg/styles.js` etc.
        if let Some(sub) = &subpath {
            let sub_norm = normalize(&PathBuf::from(sub));
            let mut hits = dep_ids.iter().filter(|id| {
                dep_paths.get(id).is_some_and(|p| {
                    let np = normalize(Path::new(p));
                    // Match `.../node_modules/<pkg>/<subpath>` or
                    // `.../node_modules/<pkg>/<subpath>.js` etc.
                    let needle = format!("/node_modules/{}/{}", pkg_lower, sub_norm);
                    np.contains(&needle)
                        || np.contains(&format!("{}{}", needle, "."))
                })
            });
            match (hits.next(), hits.next()) {
                (Some(id), None) => return Some(*id),
                _ => {} // fall through to package-level match
            }
        }
        // Package-level match: all files under `node_modules/<pkg>/`.
        let needle = format!("/node_modules/{}/", pkg_lower);
        let mut hits = dep_ids
            .iter()
            .filter(|id| dep_paths.get(id).is_some_and(|p| p.contains(&needle)));
        match (hits.next(), hits.next()) {
            (Some(id), None) => Some(*id),
            _ => None,
        }
    } else {
        // Absolute and `#`-imports never reach bare-specifier dep edges.
        None
    }
}

/// Split a bare specifier into `(package, optional subpath)`.
///
/// `pkg` → `(pkg, None)`, `pkg/styles` → `(pkg, Some("styles"))`,
/// `@scope/pkg` → `(@scope/pkg, None)`, `@scope/pkg/styles` → `(@scope/pkg, Some("styles"))`.
fn split_pkg_subpath(spec: &str) -> (String, Option<String>) {
    if spec.starts_with('@') {
        let mut slashes = spec.match_indices('/');
        let scope_sep = slashes.next(); // first '/' after @scope
        let name_end = slashes.next(); // second '/' starts the subpath
        match (scope_sep, name_end) {
            (Some((scope_end, _)), Some((sub_start, _))) => {
                let pkg = &spec[..sub_start];
                let sub = &spec[sub_start + 1..];
                (pkg.to_string(), if sub.is_empty() { None } else { Some(sub.to_string()) })
            }
            (Some((name_end, _)), None) => (spec[..name_end].to_string(), None),
            _ => (spec.to_string(), None),
        }
    } else {
        let mut parts = spec.splitn(2, '/');
        let pkg = parts.next().unwrap_or(spec);
        let sub = parts.next();
        (pkg.to_string(), sub.map(|s| s.to_string()))
    }
}

/// The demand an edge places on its target.
struct Edge {
    target: ModuleId,
    /// Names bound by `import {…}` / `import d` — always demanded.
    import_names: Vec<String>,
    /// `(imported, exported)` re-export pairs — `imported` is demanded only
    /// while `exported` is in `used_exports(source)`.
    reexports: Vec<(String, String)>,
    all: bool,
    /// CommonJS `module.exports = require(target)`: the source's whole
    /// demand flows to the target (goal 124).
    forward: bool,
    /// `import()`: runs the target when called, not when the source runs.
    dynamic: bool,
}

/// Kinds whose evaluation does something: scripts by what their code says,
/// stylesheets because they style the page. Data and files only have a
/// value, and a CSS Module only matters to who reads its names.
fn may_have_effects(m: &ResolvedModule) -> bool {
    // The file name only: a Windows path may start with `\\?\`.
    let name = m.path.file_name().unwrap_or_default().to_string_lossy();
    match m.kind {
        ModuleKind::Css | ModuleKind::Sass => !name.contains(".module.") && !name.contains('?'),
        ModuleKind::Vue | ModuleKind::Svelte | ModuleKind::Astro => true,
        k => eligible_kind(k),
    }
}

/// Full export-demand analysis: which modules must be emitted for real,
/// which export names each of them must still provide, and which modules
/// are *opaque* — reached through an edge whose name-level demand cannot
/// be determined (`import *`, `export *`, dynamic `import()`, aliases or
/// other unmatched specifiers). Opaque modules keep every export.
#[derive(Debug, Default)]
pub struct DemandAnalysis {
    /// Modules that must keep their real implementation; `reachable`
    /// members absent from this set are emitted as empty `__pp.def` stubs.
    pub needed: HashSet<ModuleId>,
    /// Export names provably demanded of each needed module. Absent from
    /// the map ⇒ no names demanded (all exports prunable). Only meaningful
    /// for modules not in [`Self::opaque`].
    pub used_exports: HashMap<ModuleId, HashSet<String>>,
    /// Modules whose export set must be kept whole because some demand
    /// could not be tracked at name granularity (namespace imports,
    /// `export *`, dynamic `import()`, or any unmatched dep edge), plus
    /// entry modules (whose exports are not tracked at all).
    pub opaque: HashSet<ModuleId>,
    /// Modules outside `needed` whose own code does nothing and is read by
    /// nobody, but which import modules that do something: running such a
    /// module comes down to running these, in this order.
    pub effects: HashMap<ModuleId, Vec<ModuleId>>,
}

/// Compute the full export-demand analysis for the reachable graph.
///
/// Everything in `needed` is emitted normally; for non-opaque needed
/// modules the emit layer may additionally drop export declarations whose
/// names are absent from `used_exports` (see `bundle::lower_module`).
pub fn analyze_demand(
    entry_modules: &[ModuleId],
    reachable: &HashSet<ModuleId>,
    modules: &HashMap<ModuleId, ResolvedModule>,
    analyses: &HashMap<ModuleId, ModuleAnalysis>,
    graph: &pledgepack_core::Graph,
) -> DemandAnalysis {
    // Normalized dep paths for specifier matching.
    let dep_paths: HashMap<ModuleId, String> = modules
        .iter()
        .map(|(id, m)| (*id, normalize(&m.path)))
        .collect();

    // Package-level sideEffects flag, cached per package dir.
    let p = pledgepack_core::profile::phase("demand_free");
    let mut pkg_flag_cache = PkgSideEffects::default();
    // Modules whose package says that nothing in them has effects, whatever
    // they import.
    let mut declared: HashSet<ModuleId> = HashSet::new();
    let free: HashMap<ModuleId, bool> = modules
        .iter()
        .map(|(id, m)| {
            let eligible = eligible_kind(m.kind);
            let pkg_free = package_side_effect_free(&m.path, &mut pkg_flag_cache);
            let ast_free = analyses.get(id).is_some_and(|a| !a.has_side_effects);
            if eligible && pkg_free == Some(true) {
                declared.insert(*id);
            }
            (*id, eligible && pkg_free.unwrap_or(ast_free))
        })
        .collect();

    drop(p);

    // Classify each module's edges against its graph dependencies.
    let p = pledgepack_core::profile::phase("demand_edges");
    let with_deps: Vec<(ModuleId, &ResolvedModule, Vec<ModuleId>)> = modules
        .iter()
        .filter(|(id, _)| reachable.contains(id))
        .map(|(&id, module)| (id, module, graph.get_all_dependencies(id)))
        .collect();
    let classify = |(id, module, deps): (ModuleId, &ResolvedModule, Vec<ModuleId>)| {
        let mut edges: Vec<Edge> = Vec::new();
        let mut covered: HashSet<ModuleId> = HashSet::new();
        if let Some(analysis) = analyses.get(&id) {
            let importer_dir = module.path.parent().unwrap_or(Path::new("."));
            let edge = |pe: &side_effects::ParsedEdge, target| Edge {
                target,
                import_names: pe.import_names.clone(),
                reexports: pe.reexports.clone(),
                all: pe.all,
                forward: pe.forward,
                dynamic: pe.dynamic,
            };
            // Unmatched specifiers (aliases, externals) don't constrain the
            // dep they mean, which stays covered by `unmatched`…
            let mut unknown = Vec::new();
            for pe in &analysis.edges {
                match match_dep(&pe.specifier, importer_dir, &deps, &dep_paths) {
                    Some(target) => {
                        covered.insert(target);
                        edges.push(edge(pe, target));
                    }
                    None => unknown.push(pe),
                }
            }
            // …unless another import of the file names the same one: any of
            // them may be what an alias or `import.meta.glob` stands for.
            let own = |d: &&ModuleId| {
                dep_paths
                    .get(d)
                    .is_some_and(|p| !p.contains("/node_modules/"))
            };
            let mut named: Vec<ModuleId> = covered.iter().filter(own).copied().collect();
            named.sort_unstable();
            for &target in &named {
                edges.extend(unknown.iter().map(|pe| edge(pe, target)));
                if analysis.loads_unnamed {
                    edges.push(Edge {
                        target,
                        import_names: Vec::new(),
                        reexports: Vec::new(),
                        all: true,
                        forward: false,
                        dynamic: true,
                    });
                }
            }
        }
        let rest: Vec<ModuleId> = deps.into_iter().filter(|d| !covered.contains(d)).collect();
        ((id, edges), (id, rest))
    };
    type PerModule<T> = HashMap<ModuleId, Vec<T>>;
    let (edges_of, unmatched): (PerModule<Edge>, PerModule<ModuleId>) =
        with_deps.into_par_iter().map(classify).unzip();

    // What each module runs by importing it, in order. The JSX runtime only
    // provides functions, and an `import()` runs nothing by itself.
    let mut runs: HashMap<ModuleId, Vec<ModuleId>> = HashMap::new();
    for (&id, edges) in &edges_of {
        if declared.contains(&id) || !free.get(&id).copied().unwrap_or(false) {
            continue;
        }
        let imported = edges.iter().filter(|e| !e.dynamic).map(|e| e.target);
        let rest = unmatched[&id].iter().copied().filter(|d| {
            let path = dep_paths.get(d).map_or("", String::as_str);
            !path.contains("/jsx-runtime") && !path.contains("/jsx-dev-runtime")
        });
        let mut list: Vec<ModuleId> = Vec::new();
        for d in imported.chain(rest) {
            if !list.contains(&d) {
                list.push(d);
            }
        }
        runs.insert(id, list);
    }
    // Modules that do something when they run, or import one that does.
    let mut importers: HashMap<ModuleId, Vec<ModuleId>> = HashMap::new();
    for (&id, list) in &runs {
        for &d in list {
            importers.entry(d).or_default().push(id);
        }
    }
    let mut queue: Vec<ModuleId> = modules
        .iter()
        .filter(|(id, m)| !free.get(id).copied().unwrap_or(false) && may_have_effects(m))
        .map(|(id, _)| *id)
        .collect();
    let mut active: HashSet<ModuleId> = queue.iter().copied().collect();
    while let Some(id) = queue.pop() {
        for &importer in importers.get(&id).into_iter().flatten() {
            if active.insert(importer) {
                queue.push(importer);
            }
        }
    }
    for list in runs.values_mut() {
        list.retain(|d| active.contains(d));
    }

    drop(p);

    // Demand fixpoint: `needed` modules and `used_exports` grow monotonically.
    let _p = pledgepack_core::profile::phase("demand_fixpoint");
    let mut needed: HashSet<ModuleId> = entry_modules.iter().copied().collect();
    let mut used: HashMap<ModuleId, HashSet<String>> = HashMap::new();
    let mut all_used: HashSet<ModuleId> = HashSet::new();
    let mut effects: HashSet<ModuleId> = HashSet::new();

    loop {
        let mut changed = false;

        // Propagate used export names across edges whose source is needed.
        for (&src, edges) in &edges_of {
            if !needed.contains(&src) {
                continue;
            }
            let src_all = all_used.contains(&src);
            for e in edges {
                let mut names: Vec<String> = e.import_names.clone();
                let u = used.get(&src);
                for (imported, exported) in &e.reexports {
                    if src_all || u.is_some_and(|u| u.contains(exported)) {
                        names.push(imported.clone());
                    }
                }
                if e.all && all_used.insert(e.target) {
                    changed = true;
                }
                if e.forward {
                    if src_all && all_used.insert(e.target) {
                        changed = true;
                    }
                    names.extend(u.into_iter().flatten().cloned());
                }
                let entry = used.entry(e.target).or_default();
                for n in names {
                    if entry.insert(n) {
                        changed = true;
                    }
                }
            }
        }

        // Keep deps whose edges demand something; unmatched edges keep too.
        for (&src, edges) in &edges_of {
            if !needed.contains(&src) {
                continue;
            }
            let src_all = all_used.contains(&src);
            for e in edges {
                let keeps = if e.all || e.forward {
                    true
                } else {
                    let demanded = !e.import_names.is_empty()
                        || e.reexports.iter().any(|(_, exported)| {
                            src_all || used.get(&src).is_some_and(|u| u.contains(exported))
                        });
                    demanded || !free.get(&e.target).copied().unwrap_or(false)
                };
                if keeps && needed.insert(e.target) {
                    changed = true;
                }
                // Nobody reads it, but importing it runs what it imports.
                if !keeps && active.contains(&e.target) {
                    let mut stack = vec![e.target];
                    while let Some(id) = stack.pop() {
                        if needed.contains(&id) {
                            continue;
                        }
                        if !free.get(&id).copied().unwrap_or(false) {
                            changed |= needed.insert(id);
                        } else if effects.insert(id) {
                            changed = true;
                            stack.extend(runs.get(&id).into_iter().flatten());
                        }
                    }
                }
            }
            // An alias or a linked package names these, so what is read of
            // them is not known: all of it, also what they pass on from
            // other files (`export { A } from './A'`).
            for &d in unmatched.get(&src).into_iter().flatten() {
                changed |= needed.insert(d);
                changed |= all_used.insert(d);
            }
        }

        if !changed {
            break;
        }
    }

    // Modules whose export demand could not be tracked: namespace/star
    // edges (`all_used`), dep edges no specifier matched (`unmatched`,
    // which includes dynamic `import()` targets), and entries (a script's
    // exports aren't tracked but keep them anyway — conservative).
    let mut opaque: HashSet<ModuleId> = all_used;
    opaque.extend(entry_modules.iter().copied());
    for (&src, rest) in &unmatched {
        if needed.contains(&src) {
            opaque.extend(rest.iter().copied());
        }
    }
    // A forwarder's demand is its target's demand: when the forwarder's
    // own demand is unknown, so is the target's (goal 124).
    loop {
        let mut grew = false;
        for (&src, edges) in &edges_of {
            if !opaque.contains(&src) || !needed.contains(&src) {
                continue;
            }
            for e in edges.iter().filter(|e| e.forward) {
                grew |= opaque.insert(e.target);
            }
        }
        if !grew {
            break;
        }
    }

    // Only needed modules' export sets are meaningful to callers.
    used.retain(|id, _| needed.contains(id));
    opaque.retain(|id| needed.contains(id));
    let effects = effects
        .into_iter()
        .filter(|id| !needed.contains(id))
        .map(|id| (id, runs.remove(&id).unwrap_or_default()))
        .collect();

    DemandAnalysis {
        needed,
        used_exports: used,
        opaque,
        effects,
    }
}

/// Run the module analysis for every JS-ish module (parallel), returning
/// `ModuleAnalysis` keyed by module id.
pub fn analyze_all(
    modules: &HashMap<ModuleId, ResolvedModule>,
) -> HashMap<ModuleId, ModuleAnalysis> {
    use rayon::prelude::*;
    modules
        .par_iter()
        .filter_map(|(id, m)| {
            if !eligible_kind(m.kind) {
                return None;
            }
            let source = String::from_utf8_lossy(&m.source);
            let source_type =
                oxc::span::SourceType::from_path(&m.path).unwrap_or(oxc::span::SourceType::mjs());
            Some((*id, side_effects::analyze_module(&source, source_type)))
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use pledgepack_core::Graph;
    use pledgepack_core::module::{ModuleKind, ResolvedModule};

    fn module(id: ModuleId, path: &str, source: &str) -> ResolvedModule {
        ResolvedModule {
            id,
            path: PathBuf::from(path),
            kind: ModuleKind::JavaScript,
            source: source.as_bytes().to_vec(),
            content_hash: 0,
        }
    }

    /// Build graph + module table from `(path, source, deps)` rows; deps are
    /// given as indices into `rows`.
    fn fixture(rows: &[(&str, &str, &[usize])]) -> (Graph, HashMap<ModuleId, ResolvedModule>) {
        let graph = Graph::new();
        let mut modules = HashMap::new();
        for (path, source, _) in rows {
            let id = graph.add_module(path);
            modules.insert(id, module(id, path, source));
        }
        for (i, (_, _, deps)) in rows.iter().enumerate() {
            for &d in *deps {
                graph.add_dependency(i as ModuleId, d as ModuleId);
            }
        }
        (graph, modules)
    }

    fn analyses(modules: &HashMap<ModuleId, ResolvedModule>) -> HashMap<ModuleId, ModuleAnalysis> {
        analyze_all(modules)
    }

    fn reachable_all(modules: &HashMap<ModuleId, ResolvedModule>) -> HashSet<ModuleId> {
        modules.keys().copied().collect()
    }

    /// BUGS-2026-12-17 #50: a package.json without `sideEffects` means
    /// "unknown" (`None`) so the AST analysis decides; declared values still
    /// win.
    #[test]
    fn absent_side_effects_field_is_unknown() {
        let dir = std::path::Path::new("/pkg");
        let m = std::path::Path::new("/pkg/index.js");
        assert_eq!(
            side_effect_flag(&serde_json::json!({"name": "p"}), m, dir),
            None
        );
        assert_eq!(
            side_effect_flag(&serde_json::json!({"sideEffects": false}), m, dir),
            Some(true)
        );
        assert_eq!(
            side_effect_flag(&serde_json::json!({"sideEffects": true}), m, dir),
            Some(false)
        );
        let tmp = std::env::temp_dir().join(format!("pp-se-absent-{}", std::process::id()));
        std::fs::create_dir_all(&tmp).unwrap();
        std::fs::write(tmp.join("package.json"), r#"{"name":"p"}"#).unwrap();
        let mut cache = PkgSideEffects::default();
        let got = package_side_effect_free(&tmp.join("index.js"), &mut cache);
        let _ = std::fs::remove_dir_all(&tmp);
        assert_eq!(got, None);
    }

    /// An array `sideEffects` is answered per module: the cache used to keep
    /// the first module's answer for the whole package.
    /// `match_dep` answers exactly as matching against the full
    /// `relative_candidates` list.
    #[test]
    fn match_dep_equals_the_candidate_list() {
        let dirs = ["/app/src", "/app/src/gen", "C:/App/Src"];
        let specs = [
            "./a",
            "./a.js",
            "./a.ts",
            "./A.TSX",
            "./b/index",
            "./b",
            "../a",
            "../lib/x.mjs",
            "./x.y",
            "./.hidden",
            "./a.",
            ".",
            "..",
            "../..",
            "./deep/er/c.css",
            "./v.vue",
        ];
        let files = [
            "/app/src/a.ts",
            "/app/src/a.tsx",
            "/app/src/a.js",
            "/app/src/b/index.ts",
            "/app/src/b.ts",
            "/app/a.ts",
            "/app/lib/x.ts",
            "/app/src/x.ts",
            "/app/src/x.y",
            "/app/src/.hidden.ts",
            "/app/src/index.ts",
            "/app/index.js",
            "/index.ts",
            "/app/src/deep/er/c.css",
            "/app/src/v.vue",
            "/app/src/gen/a.ts",
            "/app/src/gen/index.ts",
            "c:/app/src/a.ts",
            "c:/app/a.ts",
            "/app/src/a.d.ts",
            "/app/src/b/index.json",
            "/app/src/aa.ts",
        ];
        let dep_paths: HashMap<ModuleId, String> = files
            .iter()
            .enumerate()
            .map(|(i, f)| (i as ModuleId, normalize(Path::new(f))))
            .collect();
        let ids: Vec<ModuleId> = (0..files.len() as ModuleId).collect();
        for dir in dirs {
            for spec in specs {
                let candidates = relative_candidates(Path::new(dir), spec);
                for id in &ids {
                    let one = [*id];
                    let want = candidates.contains(&dep_paths[id]).then_some(*id);
                    let got = match_dep(spec, Path::new(dir), &one, &dep_paths);
                    assert_eq!(got, want, "{dir} + {spec} vs {}", files[*id as usize]);
                }
            }
        }
    }

    /// `match_dep` matches bare specifiers with subpaths precisely:
    /// `pkg/styles` → the `styles` file under `pkg`, not the whole package.
    #[test]
    fn match_dep_subpath_matches_only_that_subpath() {
        let files = [
            "/app/node_modules/pkg/index.js",
            "/app/node_modules/pkg/styles.js",
            "/app/node_modules/pkg/css.js",
            "/app/node_modules/other/index.js",
        ];
        let dep_paths: HashMap<ModuleId, String> = files
            .iter()
            .enumerate()
            .map(|(i, f)| (i as ModuleId, normalize(Path::new(f))))
            .collect();
        let ids: Vec<ModuleId> = (0..files.len() as ModuleId).collect();
        let importer = Path::new("/app/src");

        // Bare package name → matches the whole package (first/only hit).
        assert_eq!(
            match_dep("pkg", importer, &ids, &dep_paths),
            Some(0),
            "pkg matches pkg/index.js"
        );

        // Subpath specifier → matches only that subpath file.
        assert_eq!(
            match_dep("pkg/styles", importer, &ids, &dep_paths),
            Some(1),
            "pkg/styles matches pkg/styles.js"
        );
        assert_eq!(
            match_dep("pkg/css", importer, &ids, &dep_paths),
            Some(2),
            "pkg/css matches pkg/css.js"
        );

        // Unknown subpath → no match (package-level keeps whole pkg, but
        // subpath has no hit, so None → opaque/keep-all).
        assert_eq!(
            match_dep("pkg/unknown", importer, &ids, &dep_paths),
            None,
            "pkg/unknown matches nothing"
        );

        // Scoped package with subpath.
        let scoped_files = [
            "/app/node_modules/@scope/pkg/index.js",
            "/app/node_modules/@scope/pkg/styles.js",
        ];
        let scoped_paths: HashMap<ModuleId, String> = scoped_files
            .iter()
            .enumerate()
            .map(|(i, f)| (i as ModuleId, normalize(Path::new(f))))
            .collect();
        let scoped_ids: Vec<ModuleId> = (0..scoped_files.len() as ModuleId).collect();
        assert_eq!(
            match_dep("@scope/pkg/styles", importer, &scoped_ids, &scoped_paths),
            Some(1),
            "@scope/pkg/styles matches @scope/pkg/styles.js"
        );
    }

    #[test]
    fn array_side_effects_are_answered_per_module_of_one_package() {
        let tmp = std::env::temp_dir().join(format!("pp-se-array-{}", std::process::id()));
        std::fs::create_dir_all(tmp.join("lib")).unwrap();
        std::fs::write(
            tmp.join("package.json"),
            r#"{"name":"p","sideEffects":["lib/polyfill.js"]}"#,
        )
        .unwrap();
        let mut cache = PkgSideEffects::default();
        let polyfill = package_side_effect_free(&tmp.join("lib/polyfill.js"), &mut cache);
        let pure = package_side_effect_free(&tmp.join("lib/pure.js"), &mut cache);
        let root = package_side_effect_free(&tmp.join("index.js"), &mut cache);
        let _ = std::fs::remove_dir_all(&tmp);
        assert_eq!(polyfill, Some(false), "listed: has side effects");
        assert_eq!(pure, Some(true), "not listed: side-effect-free");
        assert_eq!(root, Some(true));
    }

    #[test]
    fn the_nearest_package_json_wins_and_directories_are_cached() {
        let tmp = std::env::temp_dir().join(format!("pp-se-nearest-{}", std::process::id()));
        std::fs::create_dir_all(tmp.join("node_modules/dep/src")).unwrap();
        std::fs::write(tmp.join("package.json"), r#"{"name":"app"}"#).unwrap();
        std::fs::write(
            tmp.join("node_modules/dep/package.json"),
            r#"{"name":"dep","sideEffects":false}"#,
        )
        .unwrap();
        let mut cache = PkgSideEffects::default();
        let dep = package_side_effect_free(&tmp.join("node_modules/dep/src/a.js"), &mut cache);
        let app = package_side_effect_free(&tmp.join("src/main.js"), &mut cache);
        assert_eq!(dep, Some(true));
        assert_eq!(app, None, "the app's package.json has no sideEffects field");
        assert!(
            cache
                .nearest
                .contains_key(&tmp.join("node_modules/dep/src"))
        );
        let _ = std::fs::remove_dir_all(&tmp);
    }

    #[test]
    fn barrel_reexports_prune_unused_members() {
        // entry → barrel → {a.js, b.js}; only `a` is imported, so b.js drops.
        let (graph, modules) = fixture(&[
            (
                "/p/entry.js",
                "import { a } from './barrel';\nconsole.log(a);",
                &[1],
            ),
            (
                "/p/barrel.js",
                "export { a } from './a';\nexport { b } from './b';",
                &[2, 3],
            ),
            ("/p/a.js", "export const a = 1;", &[]),
            ("/p/b.js", "export const b = 2;", &[]),
        ]);
        let needed = analyze_demand(
            &[0],
            &reachable_all(&modules),
            &modules,
            &analyses(&modules),
            &graph,
        )
        .needed;
        assert!(needed.contains(&0));
        assert!(needed.contains(&1));
        assert!(needed.contains(&2));
        assert!(!needed.contains(&3), "unused re-export must be dropped");
    }

    #[test]
    fn side_effect_only_import_of_pure_module_is_dropped() {
        let (graph, modules) = fixture(&[
            ("/p/entry.js", "import './dead';\nexport const e = 1;", &[1]),
            ("/p/dead.js", "export const x = 1;", &[]),
        ]);
        let needed = analyze_demand(
            &[0],
            &reachable_all(&modules),
            &modules,
            &analyses(&modules),
            &graph,
        )
        .needed;
        assert!(!needed.contains(&1));
    }

    #[test]
    fn side_effect_only_import_of_impure_module_is_kept() {
        let (graph, modules) = fixture(&[
            (
                "/p/entry.js",
                "import './polyfill';\nexport const e = 1;",
                &[1],
            ),
            ("/p/polyfill.js", "globalThis.__x = 1;", &[]),
        ]);
        let needed = analyze_demand(
            &[0],
            &reachable_all(&modules),
            &modules,
            &analyses(&modules),
            &graph,
        )
        .needed;
        assert!(needed.contains(&1), "side-effectful dep must survive");
    }

    #[test]
    fn import_calls_and_globs_ask_for_whole_modules() {
        for load in [
            "import('./m').then((m) => m.other);",
            "import(`./m`);",
            "import('@/m');",
            "import.meta.glob('./*.js');",
            "import('./' + x);",
        ] {
            let entry = format!("import {{ n }} from './m';\nuse(n);\n{load}");
            let (graph, modules) = fixture(&[
                ("/p/entry.js", &entry, &[1]),
                ("/p/m.js", "export const n = 1, other = 2;", &[]),
            ]);
            let demand = analyze_demand(
                &[0],
                &reachable_all(&modules),
                &modules,
                &analyses(&modules),
                &graph,
            );
            assert!(demand.opaque.contains(&1), "{load}");
        }
    }

    #[test]
    fn a_pure_module_with_effectful_imports_becomes_a_list_of_them() {
        let (graph, modules) = fixture(&[
            ("/p/entry.js", "import './all';\nimport './none';", &[1, 4]),
            ("/p/all.js", "import './a';\nexport * from './b';", &[2, 3]),
            ("/p/a.js", "globalThis.a = 1;", &[]),
            ("/p/b.js", "export const b = 1;", &[]),
            ("/p/none.js", "import './b';", &[3]),
        ]);
        let demand = analyze_demand(
            &[0],
            &reachable_all(&modules),
            &modules,
            &analyses(&modules),
            &graph,
        );
        assert_eq!(demand.effects.get(&1), Some(&vec![2]));
        assert!(demand.needed.contains(&2) && !demand.needed.contains(&1));
        assert!(!demand.needed.contains(&4) && !demand.effects.contains_key(&4));
    }

    #[test]
    fn named_import_keeps_module_even_when_pure() {
        // `import { x }` binds a name — conservative keep regardless of use.
        let (graph, modules) = fixture(&[
            (
                "/p/entry.js",
                "import { x } from './m';\nexport const e = 1;",
                &[1],
            ),
            ("/p/m.js", "export const x = 1;", &[]),
        ]);
        let needed = analyze_demand(
            &[0],
            &reachable_all(&modules),
            &modules,
            &analyses(&modules),
            &graph,
        )
        .needed;
        assert!(needed.contains(&1));
    }

    #[test]
    fn star_reexport_keeps_everything() {
        let (graph, modules) = fixture(&[
            ("/p/entry.js", "import { a } from './barrel';", &[1]),
            (
                "/p/barrel.js",
                "export * from './a';\nexport * from './b';",
                &[2, 3],
            ),
            ("/p/a.js", "export const a = 1;", &[]),
            ("/p/b.js", "export const b = 2;", &[]),
        ]);
        let needed = analyze_demand(
            &[0],
            &reachable_all(&modules),
            &modules,
            &analyses(&modules),
            &graph,
        )
        .needed;
        assert!(needed.contains(&3), "export * is opaque — keep");
    }

    #[test]
    fn multilevel_barrel_demand_flows_through() {
        // entry imports {a} from index; index re-exports {a} from mid; mid
        // re-exports {a} from a.js and {b} from b.js — b must drop.
        let (graph, modules) = fixture(&[
            ("/p/entry.js", "import { a } from './index';", &[1]),
            ("/p/index.js", "export { a } from './mid';", &[2]),
            (
                "/p/mid.js",
                "export { a } from './a';\nexport { b } from './b';",
                &[3, 4],
            ),
            ("/p/a.js", "export const a = 1;", &[]),
            ("/p/b.js", "export const b = 2;", &[]),
        ]);
        let needed = analyze_demand(
            &[0],
            &reachable_all(&modules),
            &modules,
            &analyses(&modules),
            &graph,
        )
        .needed;
        assert!(needed.contains(&3));
        assert!(!needed.contains(&4));
    }
}
