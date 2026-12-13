//! Chunk planning for CONTRACT-V3 client builds (ROADMAP-2 goals 101–103,
//! 105).
//!
//! Every policy entry (`runtime`, `route`, `island`) and every dynamic
//! `import()` target reachable from them is an *entry point*. Each module
//! is assigned to the set of entry points whose static import closure
//! reaches it; modules with the same set share one chunk. So:
//!
//! - an entry point loads exactly the modules it reaches, never another
//!   route's or island's code (goal 102);
//! - every entry point has its own chunk (possibly holding only imports and
//!   the bootstrap), which statically imports every shared chunk whose set
//!   contains it — the chunk's whole import closure is one level deep;
//! - shared chunks import nothing: whoever loads them already loaded every
//!   chunk their modules need (a module's dependencies are reached by every
//!   entry point that reaches the module, so their sets are supersets).
//!
//! Shared sets are split into a `vendor` part (`node_modules`) and an app
//! part so dependency upgrades and app edits invalidate different files.

use crate::module::ModuleId;
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};

/// One entry point of the plan.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EntryPoint {
    /// Policy entry id (`route:/orders`), or `lazy:<module key>`.
    pub id: String,
    pub module: ModuleId,
    /// Reached only through `import()`.
    pub lazy: bool,
}

/// One planned chunk.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PlannedChunk {
    /// File stem (sanitized, unique).
    pub name: String,
    /// Modules rendered as `__pp.def` registrations, in import order.
    pub modules: Vec<ModuleId>,
    /// Tree-shaken modules registered as empty stubs.
    pub stubbed: Vec<ModuleId>,
    /// Entry points (indices into [`ChunkPlan::entry_points`]) that load it.
    pub members: Vec<usize>,
    /// Chunks (indices into [`ChunkPlan::chunks`]) this chunk imports.
    pub imports: Vec<usize>,
    /// `Some(entry point)` for an entry point's own chunk.
    pub owner: Option<usize>,
    /// Holds only `node_modules` code.
    pub vendor: bool,
}

/// The whole plan. `chunks` is in emit order: every chunk comes after the
/// chunks it imports, and lazy entry points' own chunks come before policy
/// entries' own chunks (which import the lazy-chunk map).
#[derive(Debug, Clone, Default)]
pub struct ChunkPlan {
    pub entry_points: Vec<EntryPoint>,
    pub chunks: Vec<PlannedChunk>,
    /// Entry point index → index of its own chunk.
    pub own_chunk: Vec<usize>,
    /// Entry point index → its static closure has a dynamic `import()` of
    /// app code, so its chunk must load the lazy-chunk map.
    pub needs_lazy_map: Vec<bool>,
}

impl ChunkPlan {
    /// `true` when any entry point is lazy (a lazy-chunk map is needed).
    pub fn has_lazy(&self) -> bool {
        self.entry_points.iter().any(|e| e.lazy)
    }

    /// Chunks loaded only through `import()` (CONTRACT-V3 §4 `lazy`).
    pub fn is_lazy_only(&self, chunk: usize) -> bool {
        self.chunks[chunk]
            .members
            .iter()
            .all(|&e| self.entry_points[e].lazy)
    }
}

/// What the planner needs to know about the module graph.
pub struct PlanInput<'a> {
    /// Policy entries in policy order: `(id, module)`.
    pub entries: Vec<(String, ModuleId)>,
    /// Module → (static deps, dynamic deps), in source order.
    pub deps: &'a HashMap<ModuleId, (Vec<ModuleId>, Vec<ModuleId>)>,
    /// Module → runtime key (project-relative path). Modules missing here
    /// are not part of the build (externals) and are skipped.
    pub keys: &'a HashMap<ModuleId, String>,
    /// Tree-shaken modules (emitted as stubs).
    pub stubbed: &'a HashSet<ModuleId>,
    /// Modules from `node_modules`.
    pub vendor: &'a HashSet<ModuleId>,
}

/// File-stem-safe form of an entry id: `route:/orders/[id]` →
/// `route-orders-id`.
pub fn sanitize_name(id: &str) -> String {
    let mut out = String::new();
    for c in id.chars() {
        if c.is_ascii_alphanumeric() || c == '_' {
            out.push(c);
        } else if !out.ends_with('-') {
            out.push('-');
        }
    }
    let t = out.trim_matches('-');
    if t.is_empty() {
        "chunk".to_string()
    } else {
        t.chars().take(64).collect()
    }
}

/// Plan the client chunks.
pub fn plan(input: &PlanInput<'_>) -> ChunkPlan {
    let known = |m: &ModuleId| input.keys.contains_key(m);
    let empty = (Vec::new(), Vec::new());
    let deps_of = |m: ModuleId| input.deps.get(&m).unwrap_or(&empty);

    // ── Entry points and their static closures ──────────────────────────
    let mut eps: Vec<EntryPoint> = input
        .entries
        .iter()
        .filter(|(_, m)| known(m))
        .map(|(id, m)| EntryPoint {
            id: id.clone(),
            module: *m,
            lazy: false,
        })
        .collect();
    let mut closures: Vec<BTreeSet<ModuleId>> = Vec::new();
    let mut needs_lazy_map: Vec<bool> = Vec::new();
    // Global import order: DFS post-order over entry points in order.
    let mut order: HashMap<ModuleId, usize> = HashMap::new();
    let mut i = 0;
    while i < eps.len() {
        let mut closure = BTreeSet::new();
        let mut dynamic: Vec<ModuleId> = Vec::new();
        // iterative DFS keeping source order for the post-order index
        let mut stack: Vec<(ModuleId, usize)> = vec![(eps[i].module, 0)];
        closure.insert(eps[i].module);
        while let Some((m, next)) = stack.pop() {
            let (stat, dynm) = deps_of(m);
            if next == 0 && !input.stubbed.contains(&m) {
                dynamic.extend(dynm.iter().copied().filter(known));
            }
            if let Some(&d) = stat.get(next) {
                stack.push((m, next + 1));
                if known(&d) && closure.insert(d) {
                    stack.push((d, 0));
                }
            } else {
                let n = order.len();
                order.entry(m).or_insert(n);
            }
        }
        closures.push(closure);
        needs_lazy_map.push(!dynamic.is_empty());
        dynamic.sort_by(|a, b| input.keys[a].cmp(&input.keys[b]));
        dynamic.dedup();
        for d in dynamic {
            if !eps.iter().any(|e| e.module == d) {
                eps.push(EntryPoint {
                    id: format!("lazy:{}", input.keys[&d]),
                    module: d,
                    lazy: true,
                });
            }
        }
        i += 1;
    }

    // ── Membership ──────────────────────────────────────────────────────
    let mut members: BTreeMap<ModuleId, Vec<usize>> = BTreeMap::new();
    for (e, c) in closures.iter().enumerate() {
        for m in c {
            members.entry(*m).or_default().push(e);
        }
    }
    // (members, vendor) → modules; singleton sets are not split.
    let mut groups: BTreeMap<(Vec<usize>, bool), Vec<ModuleId>> = BTreeMap::new();
    for (m, set) in &members {
        let vendor = set.len() > 1 && input.vendor.contains(m);
        groups.entry((set.clone(), vendor)).or_default().push(*m);
    }
    for list in groups.values_mut() {
        list.sort_by(|a, b| {
            order
                .get(a)
                .cmp(&order.get(b))
                .then_with(|| input.keys[a].cmp(&input.keys[b]))
        });
    }

    // ── Chunks in emit order ────────────────────────────────────────────
    /// (entry-point set, vendor?) of a shared group.
    type GroupKey = (Vec<usize>, bool);
    let mut shared: Vec<(&GroupKey, &Vec<ModuleId>)> = groups
        .iter()
        .filter(|((set, _), _)| set.len() > 1)
        .collect();
    shared.sort_by(|((a, av), _), ((b, bv), _)| {
        b.len()
            .cmp(&a.len())
            .then_with(|| bv.cmp(av))
            .then_with(|| a.cmp(b))
    });
    let mut chunks: Vec<PlannedChunk> = Vec::new();
    let vendor_groups = shared.iter().filter(|((_, v), _)| *v).count();
    let app_groups = shared.len() - vendor_groups;
    for ((set, vendor), mods) in &shared {
        let base = if *vendor { "vendor" } else { "shared" };
        let many = if *vendor { vendor_groups } else { app_groups } > 1;
        let name = if many {
            let ids: Vec<&str> = set.iter().map(|&e| eps[e].id.as_str()).collect();
            let h = blake3::hash(ids.join("\n").as_bytes()).to_hex();
            format!("{base}-{}", &h[..6])
        } else {
            base.to_string()
        };
        let (modules, stubbed) = split_stubs(mods, input.stubbed);
        chunks.push(PlannedChunk {
            name,
            modules,
            stubbed,
            members: set.clone(),
            imports: Vec::new(),
            owner: None,
            vendor: *vendor,
        });
    }
    let shared_count = chunks.len();
    let mut own_chunk = vec![usize::MAX; eps.len()];
    let lazy_first: Vec<usize> = (0..eps.len())
        .filter(|&e| eps[e].lazy)
        .chain((0..eps.len()).filter(|&e| !eps[e].lazy))
        .collect();
    let mut used_names: BTreeSet<String> = chunks.iter().map(|c| c.name.clone()).collect();
    for e in lazy_first {
        let mods = groups.get(&(vec![e], false)).cloned().unwrap_or_default();
        let base = if eps[e].lazy {
            let key = &input.keys[&eps[e].module];
            let stem = key
                .rsplit('/')
                .next()
                .unwrap_or(key)
                .split('.')
                .next()
                .unwrap_or("chunk");
            format!("lazy-{}", sanitize_name(stem))
        } else {
            sanitize_name(&eps[e].id)
        };
        let mut name = base.clone();
        let mut n = 2;
        while !used_names.insert(name.clone()) {
            name = format!("{base}-{n}");
            n += 1;
        }
        let imports: Vec<usize> = (0..shared_count)
            .filter(|&c| chunks[c].members.contains(&e))
            .collect();
        let (modules, stubbed) = split_stubs(&mods, input.stubbed);
        own_chunk[e] = chunks.len();
        chunks.push(PlannedChunk {
            name,
            modules,
            stubbed,
            members: vec![e],
            imports,
            owner: Some(e),
            vendor: false,
        });
    }
    ChunkPlan {
        entry_points: eps,
        chunks,
        own_chunk,
        needs_lazy_map,
    }
}

fn split_stubs(mods: &[ModuleId], stubbed: &HashSet<ModuleId>) -> (Vec<ModuleId>, Vec<ModuleId>) {
    mods.iter().partition(|m| !stubbed.contains(m))
}

/// The oldest Node version a `package.json` `engines.node` range allows,
/// as a transform target (`node18`, `node18.17`), for server builds
/// (ROADMAP-2 goal 120). `None` when there is no `engines.node`, or it
/// has no lower bound (`*`, `x`, `<20`).
pub fn node_target_from_engines(root: &std::path::Path) -> Option<String> {
    let text = std::fs::read_to_string(root.join("package.json")).ok()?;
    let pkg: serde_json::Value = serde_json::from_str(&text).ok()?;
    node_target_from_range(pkg.get("engines")?.get("node")?.as_str()?)
}

/// See [`node_target_from_engines`]: the smallest lower bound over the
/// range's `||` alternatives.
pub fn node_target_from_range(range: &str) -> Option<String> {
    let mut best: Option<(u32, Option<u32>)> = None;
    for alt in range.split("||") {
        let alt = alt.trim();
        // "18 - 22" (hyphen range): the lower end.
        let alt = alt.split(" - ").next().unwrap_or(alt);
        let mut lower: Option<(u32, Option<u32>)> = None;
        let mut bounded = true;
        for tok in alt.split_whitespace() {
            if tok.starts_with('<') {
                continue;
            }
            let v = tok.trim_start_matches(['>', '=', '^', '~', 'v', 'V']);
            let mut parts = v.split('.');
            let Some(Ok(major)) = parts.next().map(|m| m.parse::<u32>()) else {
                bounded = false;
                break;
            };
            let minor = parts.next().and_then(|m| m.parse::<u32>().ok());
            lower = Some((major, minor.filter(|&m| m > 0)));
            break;
        }
        let Some(l) = lower.filter(|_| bounded) else {
            // An alternative with no lower bound allows any Node.
            return None;
        };
        best = Some(match best {
            Some(b) if (b.0, b.1.unwrap_or(0)) <= (l.0, l.1.unwrap_or(0)) => b,
            _ => l,
        });
    }
    best.map(|(major, minor)| match minor {
        Some(m) => format!("node{major}.{m}"),
        None => format!("node{major}"),
    })
}

/// Which packages a server build leaves in `node_modules` (CONTRACT-V3 §2
/// `server.externals`, ROADMAP-2 goal 114).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ExternalsSpec {
    /// Keep packages with native addons or install scripts external.
    pub auto: bool,
    /// Packages that are always external.
    pub always: Vec<String>,
}

/// `@scope/name/sub` → `@scope/name`, `name/sub` → `name`; `None` for a
/// relative, absolute, builtin or aliased (`@/x`, `~/x`, `#x`) specifier.
pub fn bare_package_name(spec: &str) -> Option<String> {
    if spec.is_empty()
        || spec.starts_with('.')
        || spec.starts_with('/')
        || spec.starts_with('#')
        || spec.starts_with('~')
        || spec.starts_with("@/")
        || spec.starts_with("node:")
        || spec.contains(':')
        || std::path::Path::new(spec).is_absolute()
    {
        return None;
    }
    let mut parts = spec.split('/');
    let first = parts.next()?;
    if first.starts_with('@') {
        let second = parts.next().filter(|s| !s.is_empty())?;
        Some(format!("{first}/{second}"))
    } else {
        Some(first.to_string())
    }
}

/// Directory of the npm package that holds `path` (`…/node_modules/<pkg>`
/// or `…/node_modules/@scope/pkg`).
pub fn package_dir_of(path: &std::path::Path) -> Option<std::path::PathBuf> {
    let comps: Vec<_> = path.components().collect();
    let idx = comps
        .iter()
        .rposition(|c| c.as_os_str() == "node_modules")?;
    let first = comps.get(idx + 1)?.as_os_str().to_string_lossy();
    let take = if first.starts_with('@') {
        idx + 3
    } else {
        idx + 2
    };
    if comps.len() < take {
        return None;
    }
    Some(comps[..take].iter().collect())
}

/// Install-time facts of an npm package (ROADMAP-2 goals 114 and 172).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct InstallFacts {
    /// Lifecycle scripts npm runs on install (`preinstall`, `install`,
    /// `postinstall`), in that order.
    pub scripts: Vec<String>,
    /// Builds or ships a native addon: `binding.gyp`, `"gypfile": true`, or
    /// a `.node` file in the package root, `build/`, `prebuilds/` or `lib/`.
    pub native: bool,
}

impl InstallFacts {
    /// Runs code or loads native code at install or load time.
    pub fn any(&self) -> bool {
        self.native || !self.scripts.is_empty()
    }
}

/// [`InstallFacts`] of the package installed in `dir`.
pub fn package_install_facts(dir: &std::path::Path) -> InstallFacts {
    let mut facts = InstallFacts {
        native: dir.join("binding.gyp").is_file(),
        ..Default::default()
    };
    if let Ok(text) = std::fs::read_to_string(dir.join("package.json"))
        && let Ok(v) = serde_json::from_str::<serde_json::Value>(&text)
    {
        if v["gypfile"].as_bool() == Some(true) {
            facts.native = true;
        }
        for k in ["preinstall", "install", "postinstall"] {
            if v["scripts"][k].is_string() {
                facts.scripts.push(k.to_string());
            }
        }
    }
    if facts.native {
        return facts;
    }
    fn has_node_file(d: &std::path::Path, depth: usize) -> bool {
        let Ok(rd) = std::fs::read_dir(d) else {
            return false;
        };
        for e in rd.flatten() {
            let p = e.path();
            let Ok(ft) = e.file_type() else { continue };
            if ft.is_file() && p.extension().is_some_and(|x| x == "node") {
                return true;
            }
            if ft.is_dir()
                && depth > 0
                && e.file_name() != "node_modules"
                && has_node_file(&p, depth - 1)
            {
                return true;
            }
        }
        false
    }
    facts.native = has_node_file(dir, 0)
        || has_node_file(&dir.join("build"), 2)
        || has_node_file(&dir.join("prebuilds"), 2)
        || has_node_file(&dir.join("lib"), 1);
    facts
}

/// A package that must stay external on the server: it builds a native
/// addon or runs an install script ([`InstallFacts::any`]).
pub fn package_needs_install(dir: &std::path::Path) -> bool {
    package_install_facts(dir).any()
}

impl ExternalsSpec {
    /// Should the package `name` (installed in `dir`, when known) stay
    /// external?
    pub fn is_external(&self, name: &str, dir: Option<&std::path::Path>) -> bool {
        if self.always.iter().any(|a| a == name) {
            return true;
        }
        self.auto && dir.is_some_and(package_needs_install)
    }
}

/// Why a module is in its chunk (ROADMAP-2 goal 191, `pledge explain`).
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
pub struct ModuleExplanation {
    /// The module's runtime key (project-relative path).
    pub module: String,
    /// File stem of the chunk holding it.
    pub chunk: String,
    /// The chunk holds only `node_modules` code.
    pub vendor: bool,
    /// The module was tree-shaken to an empty stub.
    pub stubbed: bool,
    /// Every entry point that loads it, with the shortest static import
    /// chain from the entry module to this module.
    pub reached_by: Vec<EntryChain>,
}

/// One entry point's import chain to a module.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
pub struct EntryChain {
    pub entry: String,
    /// Reached only through a dynamic `import()`.
    pub lazy: bool,
    /// Module keys from the entry module to the explained module.
    pub chain: Vec<String>,
}

/// Explain why `target` is in its chunk, or `None` when no chunk holds it.
pub fn explain(
    input: &PlanInput<'_>,
    plan: &ChunkPlan,
    target: ModuleId,
) -> Option<ModuleExplanation> {
    let (chunk, stubbed) = plan.chunks.iter().find_map(|c| {
        if c.modules.contains(&target) {
            Some((c, false))
        } else if c.stubbed.contains(&target) {
            Some((c, true))
        } else {
            None
        }
    })?;
    let key = |m: &ModuleId| input.keys.get(m).cloned().unwrap_or_default();
    let mut reached_by = Vec::new();
    for &e in &chunk.members {
        let ep = &plan.entry_points[e];
        // Breadth-first over static imports: the first path found is a
        // shortest one, and source order breaks ties deterministically.
        let mut parent: HashMap<ModuleId, ModuleId> = HashMap::new();
        let mut seen: HashSet<ModuleId> = HashSet::from([ep.module]);
        let mut queue = std::collections::VecDeque::from([ep.module]);
        while let Some(m) = queue.pop_front() {
            if m == target {
                break;
            }
            if let Some((stat, _)) = input.deps.get(&m) {
                for d in stat {
                    if input.keys.contains_key(d) && seen.insert(*d) {
                        parent.insert(*d, m);
                        queue.push_back(*d);
                    }
                }
            }
        }
        if !seen.contains(&target) {
            continue;
        }
        let mut chain = vec![target];
        while let Some(p) = parent.get(chain.last().unwrap()) {
            chain.push(*p);
        }
        chain.reverse();
        reached_by.push(EntryChain {
            entry: ep.id.clone(),
            lazy: ep.lazy,
            chain: chain.iter().map(key).collect(),
        });
    }
    Some(ModuleExplanation {
        module: key(&target),
        chunk: chunk.name.clone(),
        vendor: chunk.vendor,
        stubbed,
        reached_by,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    struct G {
        deps: HashMap<ModuleId, (Vec<ModuleId>, Vec<ModuleId>)>,
        keys: HashMap<ModuleId, String>,
        vendor: HashSet<ModuleId>,
    }

    fn graph(edges: &[(ModuleId, &[ModuleId], &[ModuleId])], vendor: &[ModuleId]) -> G {
        let mut deps = HashMap::new();
        let mut keys = HashMap::new();
        for (m, s, d) in edges {
            deps.insert(*m, (s.to_vec(), d.to_vec()));
            keys.insert(*m, format!("m{m}.ts"));
            for x in s.iter().chain(d.iter()) {
                keys.entry(*x).or_insert_with(|| format!("m{x}.ts"));
            }
        }
        G {
            deps,
            keys,
            vendor: vendor.iter().copied().collect(),
        }
    }

    fn run(g: &G, entries: &[(&str, ModuleId)], stubbed: &[ModuleId]) -> ChunkPlan {
        let stubbed: HashSet<ModuleId> = stubbed.iter().copied().collect();
        plan(&PlanInput {
            entries: entries.iter().map(|(i, m)| (i.to_string(), *m)).collect(),
            deps: &g.deps,
            keys: &g.keys,
            stubbed: &stubbed,
            vendor: &g.vendor,
        })
    }

    /// Modules an entry point loads: own chunk + imports.
    fn loaded(p: &ChunkPlan, e: usize) -> BTreeSet<ModuleId> {
        let own = &p.chunks[p.own_chunk[e]];
        own.imports
            .iter()
            .chain(std::iter::once(&p.own_chunk[e]))
            .flat_map(|&c| p.chunks[c].modules.iter().copied())
            .collect()
    }

    #[test]
    fn node_targets_come_from_the_lowest_engines_bound() {
        for (range, want) in [
            (">=18", Some("node18")),
            (">=18.17.0", Some("node18.17")),
            ("^20.0.0", Some("node20")),
            ("~16.14", Some("node16.14")),
            ("18.x", Some("node18")),
            (">=14 <21", Some("node14")),
            ("^20 || ^18.19", Some("node18.19")),
            ("16 - 22", Some("node16")),
            ("*", None),
            ("<20", None),
            ("x", None),
            (">=20 || *", None),
        ] {
            assert_eq!(node_target_from_range(range).as_deref(), want, "{range}");
        }
    }

    #[test]
    fn bare_package_names() {
        assert_eq!(bare_package_name("react").as_deref(), Some("react"));
        assert_eq!(
            bare_package_name("react-dom/client").as_deref(),
            Some("react-dom")
        );
        assert_eq!(
            bare_package_name("@scope/pkg/x").as_deref(),
            Some("@scope/pkg")
        );
        for s in [
            "./x",
            "../x",
            "/x",
            "node:fs",
            "@/x",
            "~/x",
            "#internal",
            "@scope",
            "C:/x",
        ] {
            assert_eq!(bare_package_name(s), None, "{s}");
        }
    }

    /// Goal 114: native addons and install scripts are external; plain
    /// ESM-only and CJS-only packages are not; `always` wins.
    #[test]
    fn externals_policy_detects_native_and_install_script_packages() {
        let t = tempfile::tempdir().unwrap();
        let nm = t.path().join("node_modules");
        let mk = |name: &str, pkg: &str, files: &[&str]| {
            let d = nm.join(name);
            std::fs::create_dir_all(&d).unwrap();
            std::fs::write(d.join("package.json"), pkg).unwrap();
            for f in files {
                let p = d.join(f);
                std::fs::create_dir_all(p.parent().unwrap()).unwrap();
                std::fs::write(p, "").unwrap();
            }
            d
        };
        let gyp = mk("gyp", r#"{"name":"gyp"}"#, &["binding.gyp"]);
        let prebuilt = mk(
            "prebuilt",
            r#"{"name":"prebuilt"}"#,
            &["build/Release/x.node"],
        );
        let script = mk(
            "script",
            r#"{"name":"script","scripts":{"install":"node-gyp rebuild"}}"#,
            &[],
        );
        let esm = mk(
            "esm-only",
            r#"{"name":"esm-only","type":"module","exports":"./i.js"}"#,
            &["i.js"],
        );
        let cjs = mk(
            "cjs-only",
            r#"{"name":"cjs-only","main":"i.js"}"#,
            &["i.js"],
        );
        let spec = ExternalsSpec {
            auto: true,
            always: vec!["cjs-only".into()],
        };
        assert!(spec.is_external("gyp", Some(&gyp)));
        assert!(spec.is_external("prebuilt", Some(&prebuilt)));
        assert!(spec.is_external("script", Some(&script)));
        assert!(!spec.is_external("esm-only", Some(&esm)));
        assert!(spec.is_external("cjs-only", Some(&cjs)), "always list");
        let off = ExternalsSpec {
            auto: false,
            always: vec![],
        };
        assert!(!off.is_external("gyp", Some(&gyp)));
        assert_eq!(package_dir_of(&gyp.join("lib/index.js")).unwrap(), gyp);
    }

    #[test]
    fn sanitize_name_makes_file_stems() {
        assert_eq!(sanitize_name("route:/orders"), "route-orders");
        assert_eq!(sanitize_name("route:/"), "route");
        assert_eq!(sanitize_name("island:OrdersTable"), "island-OrdersTable");
        assert_eq!(sanitize_name("route:/a/[id]"), "route-a-id");
        assert_eq!(sanitize_name("::"), "chunk");
    }

    /// Goal 102: twenty routes sharing a runtime and React; each route
    /// loads only its own module plus the shared code.
    #[test]
    fn twenty_routes_never_load_each_others_code() {
        // 1 = runtime, 2 = react (vendor), 3 = ui lib shared by even routes,
        // 100+i = route entry i, 200+i = route i's private module.
        let mut edges: Vec<(ModuleId, Vec<ModuleId>, Vec<ModuleId>)> = vec![
            (1, vec![2], vec![]),
            (2, vec![], vec![]),
            (3, vec![2], vec![]),
        ];
        for i in 0..20 {
            let mut s = vec![2, 200 + i];
            if i % 2 == 0 {
                s.push(3);
            }
            edges.push((100 + i, s, vec![]));
            edges.push((200 + i, vec![], vec![]));
        }
        let e2: Vec<(ModuleId, &[ModuleId], &[ModuleId])> = edges
            .iter()
            .map(|(m, s, d)| (*m, s.as_slice(), d.as_slice()))
            .collect();
        let g = graph(&e2, &[2]);
        let ids: Vec<String> = (0..20).map(|i| format!("route:/r{i}")).collect();
        let mut entries: Vec<(&str, ModuleId)> = vec![("runtime", 1)];
        for (i, id) in ids.iter().enumerate() {
            entries.push((id.as_str(), 100 + i as u32));
        }
        let p = run(&g, &entries, &[]);
        for i in 0..20u32 {
            let e = 1 + i as usize;
            let mods = loaded(&p, e);
            for j in 0..20u32 {
                if j != i {
                    assert!(
                        !mods.contains(&(100 + j)) && !mods.contains(&(200 + j)),
                        "route {i} loads route {j}'s code"
                    );
                }
            }
            assert!(mods.contains(&(200 + i)) && mods.contains(&2));
            assert_eq!(mods.contains(&3), i % 2 == 0);
        }
        // react is shared by everything: one vendor chunk
        let vendor: Vec<_> = p.chunks.iter().filter(|c| c.vendor).collect();
        assert_eq!(vendor.len(), 1);
        assert_eq!(vendor[0].name, "vendor");
        assert_eq!(vendor[0].modules, vec![2]);
        // every chunk comes after the chunks it imports
        for (i, c) in p.chunks.iter().enumerate() {
            assert!(c.imports.iter().all(|&d| d < i));
        }
        assert_eq!(p.chunks[p.own_chunk[3]].name, "route-r2");
    }

    /// Goal 103: an island page loads the runtime, the route chunk and one
    /// island chunk — never a second island's code.
    #[test]
    fn islands_are_their_own_entries() {
        let g = graph(
            &[
                (1, &[2], &[]),
                (10, &[2, 11], &[]),
                (20, &[2, 21], &[]),
                (11, &[], &[]),
                (21, &[], &[]),
                (2, &[], &[]),
            ],
            &[2],
        );
        let p = run(
            &g,
            &[("runtime", 1), ("island:A", 10), ("island:B", 20)],
            &[],
        );
        let a = loaded(&p, 1);
        assert!(a.contains(&11) && !a.contains(&21) && !a.contains(&20));
        assert_eq!(p.chunks[p.own_chunk[1]].name, "island-A");
    }

    /// Dynamic imports become lazy entry points; a lazy target that is also
    /// statically imported elsewhere lives in a shared chunk the lazy chunk
    /// imports.
    #[test]
    fn dynamic_imports_become_lazy_chunks() {
        let g = graph(
            &[
                (1, &[], &[5]),
                (2, &[5], &[]),
                (5, &[6], &[]),
                (6, &[], &[]),
                (7, &[], &[]),
            ],
            &[],
        );
        let p = run(&g, &[("route:/a", 1), ("route:/b", 2)], &[]);
        assert!(p.has_lazy());
        assert_eq!(p.needs_lazy_map[..2], [true, false]);
        let lazy = p.entry_points.iter().position(|e| e.lazy).unwrap();
        assert_eq!(p.entry_points[lazy].id, "lazy:m5.ts");
        // route a does not load module 5 statically
        assert!(!loaded(&p, 0).contains(&5));
        assert!(loaded(&p, 1).contains(&5));
        // the lazy entry's own chunk imports the shared chunk holding 5 and 6
        let own = &p.chunks[p.own_chunk[lazy]];
        assert!(own.modules.is_empty());
        assert_eq!(own.imports.len(), 1);
        assert_eq!(p.chunks[own.imports[0]].modules, vec![6, 5]);
        assert!(
            p.own_chunk[lazy] < p.own_chunk[0],
            "lazy chunks are emitted first"
        );
        assert!(!p.is_lazy_only(own.imports[0]));
        assert!(p.is_lazy_only(p.own_chunk[lazy]));
    }

    #[test]
    fn stubbed_modules_are_registered_as_stubs_and_plan_is_deterministic() {
        let g = graph(&[(1, &[2, 3], &[]), (2, &[], &[]), (3, &[], &[])], &[]);
        let a = run(&g, &[("runtime", 1)], &[3]);
        let b = run(&g, &[("runtime", 1)], &[3]);
        assert_eq!(a.chunks, b.chunks);
        let own = &a.chunks[a.own_chunk[0]];
        assert_eq!(own.modules, vec![2, 1], "import order (post-order)");
        assert_eq!(own.stubbed, vec![3]);
    }

    /// Goal 191: a shared vendor module names every entry point that loads
    /// it with its shortest import chain; an entry's own module has a
    /// one-element chain.
    #[test]
    fn explain_names_the_chunk_and_each_import_chain() {
        // 1 → 3 → 5(vendor); 2 → 4 → 5; 2 → 6
        let g = graph(
            &[
                (1, &[3], &[]),
                (2, &[4, 6], &[]),
                (3, &[5], &[]),
                (4, &[5], &[]),
                (5, &[], &[]),
                (6, &[], &[]),
            ],
            &[5],
        );
        let entries = [("route:/a", 1), ("island:B", 2)];
        let p = run(&g, &entries, &[]);
        let stubbed = HashSet::new();
        let input = PlanInput {
            entries: entries.iter().map(|(i, m)| (i.to_string(), *m)).collect(),
            deps: &g.deps,
            keys: &g.keys,
            stubbed: &stubbed,
            vendor: &g.vendor,
        };
        let x = explain(&input, &p, 5).unwrap();
        assert_eq!(x.chunk, "vendor");
        assert!(x.vendor);
        assert_eq!(x.reached_by.len(), 2);
        assert_eq!(x.reached_by[0].entry, "route:/a");
        assert_eq!(x.reached_by[0].chain, ["m1.ts", "m3.ts", "m5.ts"]);
        assert_eq!(x.reached_by[1].entry, "island:B");
        assert_eq!(x.reached_by[1].chain, ["m2.ts", "m4.ts", "m5.ts"]);

        let own = explain(&input, &p, 6).unwrap();
        assert_eq!(own.chunk, "island-B");
        assert!(!own.vendor);
        assert_eq!(own.reached_by.len(), 1);
        assert_eq!(own.reached_by[0].chain, ["m2.ts", "m6.ts"]);
        assert!(explain(&input, &p, 99).is_none());
    }
}
