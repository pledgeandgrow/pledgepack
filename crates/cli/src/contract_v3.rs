//! CLI side of CONTRACT-V3 (`build` with a schema_version 2 policy).
//!
//! - §2: client `entries` are built into one chunk per entry plus shared
//!   and vendor chunks ([`pledgepack_core::client_v3`]), as ES modules under
//!   `<out>/client/`.
//! - §3: diagnostics v2 (PP-ENT-001, PP-BND-002, PP-SEC-003 and the v2
//!   codes) with exit code 3 on errors.
//! - §4: route manifest v3 — `entries`, `routes[].entries/preload/
//!   js_transfer`, `lazy`, `assets`, `licenses_file`; `.gz`/`.br` siblings
//!   for every client file over 1 kB; budgets measured per
//!   `js_budgets.measure`.
//!
//! With a v1 policy none of this runs: `main` keeps the 0.5.0 path.

use crate::contract::{self, discover_routes, fail_with, inputs_hash, sha256_b64};
use anyhow::Result;
use pledgepack_adapter_pledgestack::{
    AssetV3, BuildInfo, ClientAsset, CspHashes, EntryV3, ImportMapV3, InstallReportEntry,
    JsTransfer, ManifestV2Extras, ManifestV3Extras, RouteEntry, ServerEntryV3, ServerV3,
};
use pledgepack_core::PledgeConfig;
use pledgepack_core::client_v3::{self, ChunkPlan, PlanInput};
use pledgepack_core::compression::Compressor;
use pledgepack_core::engine::{BuildEngine, ClientEmit, ExportDemand};
use pledgepack_core::module::ModuleId;
use pledgepack_core::plugin_hooks::PluginHooks;
use pledgepack_core::policy::{
    BudgetMeasure, BuildPolicy, ChunkImports, Diagnostic, DiagnosticsFile, EntryKind, Severity,
    codes,
};
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::Arc;

/// Files at or under this size get no `.gz` / `.br` sibling (CONTRACT-V3 §4).
pub const COMPRESS_MIN_BYTES: usize = 1024;

/// Inputs of a v3 build.
pub struct V3Build<'a> {
    pub config: &'a PledgeConfig,
    pub config_file: Option<&'a Path>,
    pub policy: &'a BuildPolicy,
    pub policy_bytes: &'a [u8],
    pub hooks: Option<&'a dyn PluginHooks>,
}

/// What a v3 build produced (for the CLI summary and tests).
#[derive(Debug, Default)]
pub struct V3Summary {
    pub modules: usize,
    pub chunks: usize,
    pub warnings: Vec<Diagnostic>,
    /// Every file that became a client or server module.
    pub module_paths: Vec<PathBuf>,
    /// Hashes of the files read.
    pub read_files: pledgepack_core::unchanged::ReadFiles,
    /// Packages the server loads from `node_modules`.
    pub externals: Vec<String>,
    /// Size and module count of each server entry (goal 122), when the
    /// policy has `server.entries`.
    pub server_report: Option<ServerReport>,
}

/// Server bundle size per entry (ROADMAP-2 goal 122). Also written to
/// `<out>/server/report.json` (private, like the server maps).
#[derive(Debug, Clone, Default, serde::Serialize, serde::Deserialize, PartialEq, Eq)]
pub struct ServerReport {
    pub schema_version: u32,
    /// Transform target of the server build (`node18`): `build.target`,
    /// else the lowest `engines.node` bound (goal 120); `null` for none.
    pub node_target: Option<String>,

    /// Server entry id → what loading it reads.
    pub entries: BTreeMap<String, ServerEntryReport>,
}

/// What importing one server entry loads: its own file plus every server
/// chunk it imports statically (lazy chunks are not counted).
#[derive(Debug, Clone, Default, serde::Serialize, serde::Deserialize, PartialEq, Eq)]
pub struct ServerEntryReport {
    /// The entry's own file (`server/route-orders.js`).
    pub file: String,
    /// Files loaded at import, the entry's own file last.
    pub files: Vec<String>,
    /// Sum of their sizes in bytes.
    pub bytes: u64,
    /// Modules registered in them (tree-shaken stubs excluded).
    pub modules: usize,
}

/// Server report for `plan`/`emit` (goal 122): per entry, the static chunk
/// closure of its own chunk, measured on disk.
fn server_report(
    out_dir: &Path,
    plan: &ChunkPlan,
    emit: &ClientEmit,
    entries: &[(String, String)],
) -> Result<ServerReport> {
    let mut report = ServerReport {
        schema_version: 1,
        node_target: None,
        entries: BTreeMap::new(),
    };
    for (id, pid) in entries {
        let Some(ep) = plan
            .entry_points
            .iter()
            .position(|x| !x.lazy && &x.id == pid)
        else {
            continue;
        };
        // Post-order over static chunk imports: dependencies first.
        let mut order = Vec::new();
        let mut seen = HashSet::new();
        fn visit(c: usize, plan: &ChunkPlan, seen: &mut HashSet<usize>, order: &mut Vec<usize>) {
            if !seen.insert(c) {
                return;
            }
            for &i in &plan.chunks[c].imports {
                visit(i, plan, seen, order);
            }
            order.push(c);
        }
        visit(plan.own_chunk[ep], plan, &mut seen, &mut order);
        let mut e = ServerEntryReport {
            file: emit.chunks[plan.own_chunk[ep]].file.clone(),
            ..Default::default()
        };
        for c in order {
            let file = &emit.chunks[c].file;
            e.bytes += std::fs::metadata(out_dir.join(file))?.len();
            e.modules += plan.chunks[c].modules.len();
            e.files.push(file.clone());
        }
        report.entries.insert(id.clone(), e);
    }
    Ok(report)
}

/// Size facts of one emitted file.
#[derive(Debug, Clone, Default)]
struct FileInfo {
    integrity: String,
    bytes: u64,
    gzip: u64,
    brotli: u64,
}

/// The size facts of every one of `files` (relative to `out_dir`).
fn file_infos(
    out_dir: &Path,
    files: &[String],
    alg: &str,
    compressor: &Compressor,
) -> Result<BTreeMap<String, FileInfo>> {
    let contents = files
        .iter()
        .map(|f| std::fs::read(out_dir.join(f)))
        .collect::<std::io::Result<Vec<_>>>()?;
    let copies = compressor.copies(&contents.iter().map(Vec::as_slice).collect::<Vec<_>>());
    Ok(files
        .iter()
        .zip(contents.iter().zip(copies))
        .map(|(f, (bytes, copies))| {
            let info = FileInfo {
                integrity: pledgepack_core::security::generate_sri_hash_with(bytes, alg),
                bytes: bytes.len() as u64,
                gzip: copies.gzip().len() as u64,
                brotli: copies.brotli().len() as u64,
            };
            (f.clone(), info)
        })
        .collect())
}

fn canon(p: &Path) -> PathBuf {
    p.canonicalize().unwrap_or_else(|_| p.to_path_buf())
}

fn in_node_modules(p: &Path) -> bool {
    p.components().any(|c| c.as_os_str() == "node_modules")
}

/// Planner inputs: policy entries, module deps, module keys, vendor set.
type PlanParts = (
    Vec<(String, ModuleId)>,
    HashMap<ModuleId, (Vec<ModuleId>, Vec<ModuleId>)>,
    HashMap<ModuleId, String>,
    HashSet<ModuleId>,
);

/// Plan the client chunks from the built module graph.
pub fn plan_client(
    engine: &BuildEngine,
    policy: &BuildPolicy,
    stubbed: &[ModuleId],
) -> std::result::Result<ChunkPlan, Vec<Diagnostic>> {
    let (entries, deps, keys, vendor) = plan_parts(engine, policy)?;
    let stubbed: HashSet<ModuleId> = stubbed.iter().copied().collect();
    Ok(client_v3::plan(&PlanInput {
        entries,
        deps: &deps,
        keys: &keys,
        stubbed: &stubbed,
        vendor: &vendor,
    }))
}

fn plan_parts(
    engine: &BuildEngine,
    policy: &BuildPolicy,
) -> std::result::Result<PlanParts, Vec<Diagnostic>> {
    let root = &engine_root(engine);
    let by_path: HashMap<PathBuf, ModuleId> = engine
        .modules()
        .iter()
        .map(|(id, m)| (canon(&m.path), *id))
        .collect();
    let mut entries = Vec::new();
    let mut missing = Vec::new();
    for e in &policy.entries {
        match by_path.get(&canon(&root.join(&e.file))) {
            Some(id) => entries.push((e.id.clone(), *id)),
            None => {
                let mut d = Diagnostic::new(
                    codes::ENTRY,
                    Severity::Error,
                    format!("entry {:?}: {} was not part of the build", e.id, e.file),
                );
                d.module = Some(e.file.clone());
                missing.push(d);
            }
        }
    }
    if !missing.is_empty() {
        return Err(missing);
    }
    let deps: HashMap<ModuleId, (Vec<ModuleId>, Vec<ModuleId>)> = engine
        .module_graph()
        .modules
        .iter()
        .map(|(id, n)| {
            (
                *id,
                (n.dependencies.clone(), n.dynamic_dependencies.clone()),
            )
        })
        .collect();
    let keys = engine.module_keys();
    let vendor: HashSet<ModuleId> = engine
        .modules()
        .iter()
        .filter(|(_, m)| in_node_modules(&m.path))
        .map(|(id, _)| *id)
        .collect();
    Ok((entries, deps, keys, vendor))
}

/// `pledge explain <module>` (ROADMAP-2 goal 191): build the client graph
/// as `pledge build` would (without writing output), plan the chunks and
/// explain why `module` (a project-relative or absolute path) is in its
/// chunk.
pub fn explain(
    config: &PledgeConfig,
    policy: &BuildPolicy,
    module: &Path,
) -> Result<client_v3::ModuleExplanation> {
    anyhow::ensure!(
        !policy.entries.is_empty(),
        "the build policy has no client entries, so no module is in a chunk"
    );
    let root = &config.root;
    let mut cc = config.clone();
    cc.build.strip_legal_comments = true;
    let mut e = BuildEngine::new(Arc::new(cc))
        .without_router_generation()
        .with_bare_chunk_imports(policy.chunk_imports == ChunkImports::ImportMap);
    e.build_with_hooks(None)?;
    let entry_ids = e.entry_ids();
    let mut optimizer = pledgepack_optimizer::Optimizer::for_config(config);
    {
        let g = e.graph();
        optimizer.optimize_with_config(&entry_ids, e.modules(), &g, &config.build)?;
    }
    let (entries, deps, keys, vendor) = plan_parts(&e, policy).map_err(|d| {
        anyhow::anyhow!(
            "{}",
            d.iter()
                .map(|d| d.message.clone())
                .collect::<Vec<_>>()
                .join("\n")
        )
    })?;
    let stubbed: HashSet<ModuleId> = optimizer.stubbed_modules().iter().copied().collect();
    let input = PlanInput {
        entries,
        deps: &deps,
        keys: &keys,
        stubbed: &stubbed,
        vendor: &vendor,
    };
    let plan = client_v3::plan(&input);
    let wanted = canon(&if module.is_absolute() {
        module.to_path_buf()
    } else {
        root.join(module)
    });
    let id = e
        .modules()
        .iter()
        .find(|(_, m)| canon(&m.path) == wanted)
        .map(|(id, _)| *id)
        .ok_or_else(|| {
            anyhow::anyhow!(
                "{} is not part of the client build (no policy entry imports it)",
                module.display()
            )
        })?;
    client_v3::explain(&input, &plan, id).ok_or_else(|| {
        anyhow::anyhow!(
            "{} is in the graph but in no client chunk",
            module.display()
        )
    })
}

/// Human-readable form of a [`client_v3::ModuleExplanation`].
pub fn render_explanation(x: &client_v3::ModuleExplanation) -> String {
    let mut out = format!("{}\n  chunk: {}", x.module, x.chunk);
    if x.vendor {
        out.push_str(" (vendor)");
    }
    if x.stubbed {
        out.push_str(" (tree-shaken to a stub)");
    }
    out.push_str("\n  loaded by:\n");
    for r in &x.reached_by {
        let lazy = if r.lazy { " (lazy)" } else { "" };
        out.push_str(&format!(
            "    {}{lazy}: {}\n",
            r.entry,
            r.chain.join(" -> ")
        ));
    }
    out
}

fn engine_root(engine: &BuildEngine) -> PathBuf {
    engine.config().root.clone()
}

/// What CSS ordering needs from the module plan: entry id to its module,
/// each module's (static, dynamic) imports, and module to module key.
type CssOrderInput = (
    HashMap<String, ModuleId>,
    HashMap<ModuleId, (Vec<ModuleId>, Vec<ModuleId>)>,
    HashMap<ModuleId, String>,
);

/// Run a CONTRACT-V3 production build.
pub fn build(b: V3Build<'_>) -> Result<V3Summary> {
    let config = b.config;
    let policy = b.policy;
    let root = &config.root;
    let version = policy.diagnostics_version();

    // PP-ENT-001: every entry file must exist.
    let missing = policy.missing_entry_files(root);
    if !missing.is_empty() {
        return Err(fail_with(root, missing, version));
    }
    // §3–§4 graph checks (capabilities, secrets, boundaries, PP-BND-002).
    let policy_phase = pledgepack_core::profile::phase("policy_checks");
    let (_, routes) = discover_routes(root)?;
    let graph = contract::pre_build_checks(config, policy, &routes)?;
    drop(policy_phase);

    let out_dir = root.join(&config.out_dir);
    std::fs::create_dir_all(&out_dir)?;
    let out_dir = canon(&out_dir);
    let alg = policy.sri.as_str();
    let cache_dir = cache_dir_of(config);

    let mut module_paths: Vec<PathBuf> = Vec::new();
    let mut read_files = pledgepack_core::unchanged::ReadFiles::new();
    let mut diagnostics: Vec<Diagnostic> = Vec::new();
    let mut plan = ChunkPlan::default();
    let mut emit = ClientEmit::default();
    let mut engine: Option<BuildEngine> = None;
    // Goal 107: entry modules and static deps in source order, to order
    // a page's stylesheets as the sources evaluate.
    let mut css_order_input: Option<CssOrderInput> = None;
    if policy.entries.is_empty() {
        // Zero-JS app: no client chunks at all.
        let client = out_dir.join("client");
        if client.exists() {
            std::fs::remove_dir_all(&client)?;
        }
        std::fs::create_dir_all(&client)?;
    } else {
        // Goal 126: licence banners go to LICENSES.txt, not into chunks.
        let mut cc = config.clone();
        cc.build.strip_legal_comments = true;
        let mut e = BuildEngine::new(Arc::new(cc))
            .without_router_generation()
            .with_bare_chunk_imports(policy.chunk_imports == ChunkImports::ImportMap);
        e.build_with_hooks(b.hooks)?;
        let entry_ids = e.entry_ids();
        let optimize_phase = pledgepack_core::profile::phase("tree_shake");
        let mut optimizer = pledgepack_optimizer::Optimizer::for_config(config);
        {
            let g = e.graph();
            optimizer.optimize_with_config(&entry_ids, e.modules(), &g, &config.build)?;
        }
        let demand = ExportDemand {
            used: optimizer.used_exports().clone(),
            opaque: optimizer.export_opaque().clone(),
            effects: optimizer.stub_effects().clone(),
        };
        drop(optimize_phase);
        let plan_phase = pledgepack_core::profile::phase("chunk_plan");
        plan = match plan_client(&e, policy, optimizer.stubbed_modules()) {
            Ok(p) => p,
            Err(d) => return Err(fail_with(root, d, version)),
        };
        drop(plan_phase);
        emit = e.emit_client_v3(&plan, Some(demand), b.hooks)?;
        module_paths = e.modules().values().map(|m| m.path.clone()).collect();
        read_files = e.read_files();
        if let Ok((entries, deps, keys, _)) = plan_parts(&e, policy) {
            css_order_input = Some((entries.into_iter().collect(), deps, keys));
        }
        engine = Some(e);
    }
    // Compressing takes longest of all, so it starts while the server
    // bundles are built. A file changed after this is compressed again.
    let compressor = Arc::new(if config.cache.enabled {
        Compressor::with_cache(&cache_dir)
    } else {
        Compressor::default()
    });
    {
        let (compressor, out_dir, files) = (compressor.clone(), out_dir.clone(), sent_files(&emit));
        std::thread::spawn(move || {
            let _ = file_infos(&out_dir, &files, "sha256", &compressor);
        });
    }

    // ── Server bundles (§2 `server`, §4 `server`) ────────────────────
    let server = match policy.server.as_ref().filter(|s| !s.entries.is_empty()) {
        Some(sp) => Some(build_server(config, policy, sp, &graph, b.hooks)?),
        None => None,
    };
    if let Some(sb) = &server {
        module_paths.extend(sb.module_paths.iter().cloned());
        read_files.extend(sb.read_files.clone());
        // Goal 121: no server-only module is registered in a client chunk.
        // Client entry files are never server-only (PP-BND-002 rule).
        let entry_files: HashSet<&str> = policy.entries.iter().map(|e| e.file.as_str()).collect();
        let server_only: BTreeSet<String> = sb
            .server_only_keys
            .iter()
            .filter(|k| !entry_files.contains(k.as_str()))
            .cloned()
            .collect();
        let chunks: Vec<(String, String)> = emit
            .chunks
            .iter()
            .map(|c| {
                let code = std::fs::read_to_string(out_dir.join(&c.file)).unwrap_or_default();
                (c.file.clone(), code)
            })
            .collect();
        diagnostics.extend(server_keys_in_client_chunks(&chunks, &server_only));
    }

    // ── node_modules integrity (PP-INT-001, goal 171) ────────────────
    diagnostics.extend(integrity_diagnostics(config, policy, &module_paths));

    // ── Install scripts and native code (goal 172) ───────────────────
    let _manifest_phase = pledgepack_core::profile::phase("manifest");
    let install_report = install_report(
        root,
        &module_paths,
        server
            .as_ref()
            .map(|s| s.externals.as_slice())
            .unwrap_or(&[]),
    );

    // ── Licences of bundled packages (goal 126) ──────────────────────
    // Client and server modules: both kinds of chunks lose their banners.
    let licenses_file = if engine.is_some() {
        write_licenses(&out_dir, &module_paths)?
    } else {
        None
    };

    // ── Sizes and integrity of every emitted chunk ───────────────────
    let p_sizes = pledgepack_core::profile::phase("compress");
    let info = file_infos(&out_dir, &sent_files(&emit), alg, &compressor)?;
    drop(p_sizes);
    let chunk_of_file: HashMap<&str, usize> = emit
        .chunks
        .iter()
        .enumerate()
        .map(|(i, c)| (c.file.as_str(), i))
        .collect();

    // ── entries ──────────────────────────────────────────────────────
    let ep_index: HashMap<&str, usize> = plan
        .entry_points
        .iter()
        .enumerate()
        .filter(|(_, e)| !e.lazy)
        .map(|(i, e)| (e.id.as_str(), i))
        .collect();
    let css_of = |files: &[String]| -> Vec<String> {
        files
            .iter()
            .filter_map(|f| chunk_of_file.get(f.as_str()))
            .filter_map(|&i| emit.chunks[i].css.clone())
            .collect()
    };
    // Goal 107: a page's stylesheets in the order the sources evaluate
    // their CSS (ESM post-order from the page's entries, in order), so the
    // split files cascade like one bundle. A chunk's stylesheet ranks by
    // its first CSS module the page evaluates.
    let css_chunk: HashMap<&str, usize> = emit
        .chunks
        .iter()
        .enumerate()
        .filter_map(|(i, c)| c.css.as_deref().map(|f| (f, i)))
        .collect();
    let order_css = |ids: &[String], files: Vec<String>| -> Vec<String> {
        let Some((entry_mods, deps, keys)) = &css_order_input else {
            return files;
        };
        let mut rank: HashMap<ModuleId, usize> = HashMap::new();
        let mut visited: HashSet<ModuleId> = HashSet::new();
        for id in ids {
            let Some(&m) = entry_mods.get(id) else {
                continue;
            };
            // Iterative post-order DFS over static imports in source order.
            let mut stack: Vec<(ModuleId, usize)> = Vec::new();
            if visited.insert(m) {
                stack.push((m, 0));
            }
            while let Some((node, i)) = stack.pop() {
                let next = deps.get(&node).and_then(|(s, _)| s.get(i)).copied();
                match next {
                    Some(d) => {
                        stack.push((node, i + 1));
                        if visited.insert(d) {
                            stack.push((d, 0));
                        }
                    }
                    None => {
                        let n = rank.len();
                        rank.insert(node, n);
                    }
                }
            }
        }
        let first_css = |f: &String| -> usize {
            css_chunk
                .get(f.as_str())
                .and_then(|&c| {
                    plan.chunks[c]
                        .modules
                        .iter()
                        .filter(|m| {
                            keys.get(m).is_some_and(|k| {
                                [".css", ".scss", ".sass"].iter().any(|e| k.ends_with(e))
                            })
                        })
                        .filter_map(|m| rank.get(m))
                        .min()
                        .copied()
                })
                .unwrap_or(usize::MAX)
        };
        let mut files = files;
        files.sort_by_key(first_css);
        files
    };
    let mut entries_v3: BTreeMap<String, EntryV3> = BTreeMap::new();
    for e in &policy.entries {
        let Some(&ep) = ep_index.get(e.id.as_str()) else {
            continue;
        };
        let own = &emit.chunks[plan.own_chunk[ep]];
        let fi = &info[&own.file];
        let mut closure = own.imports.clone();
        closure.push(own.file.clone());
        entries_v3.insert(
            e.id.clone(),
            EntryV3 {
                kind: e.kind.as_str().to_string(),
                file: own.file.clone(),
                integrity: fi.integrity.clone(),
                bytes: fi.bytes,
                gzip: fi.gzip,
                brotli: fi.brotli,
                imports: own.imports.clone(),
                css: order_css(std::slice::from_ref(&e.id), css_of(&closure)),
            },
        );
    }

    // ── routes ───────────────────────────────────────────────────────
    let mut route_files: BTreeMap<String, String> = BTreeMap::new();
    for (path, file) in &routes {
        route_files
            .entry(path.clone())
            .or_insert_with(|| file.clone());
    }
    for e in &policy.entries {
        for r in &e.routes {
            route_files
                .entry(r.clone())
                .or_insert_with(|| e.file.clone());
        }
    }
    // Every route the adapter discovered keeps its own (path, file) pairs.
    let mut route_list: Vec<(String, String)> = routes.clone();
    for (p, f) in &route_files {
        if !route_list.iter().any(|(rp, _)| rp == p) {
            route_list.push((p.clone(), f.clone()));
        }
    }
    route_list.sort();
    route_list.dedup();
    let runtime_ids: Vec<&str> = policy
        .entries
        .iter()
        .filter(|e| e.kind == EntryKind::Runtime)
        .map(|e| e.id.as_str())
        .collect();
    let mut route_entries: Vec<RouteEntry> = Vec::new();
    let mut preloaded: BTreeSet<String> = BTreeSet::new();
    let mut route_preloads: Vec<(String, Vec<String>)> = Vec::new();
    for (path, file) in &route_list {
        let own: Vec<&str> = policy
            .entries
            .iter()
            .filter(|e| e.kind != EntryKind::Runtime && e.routes.iter().any(|r| r == path))
            .map(|e| e.id.as_str())
            .collect();
        let ids: Vec<String> = if own.is_empty() {
            Vec::new()
        } else {
            runtime_ids
                .iter()
                .chain(own.iter())
                .map(|s| s.to_string())
                .collect()
        };
        let preload = preload_for(&ids, &ep_index, &plan, &emit);
        preloaded.extend(preload.iter().cloned());
        route_preloads.push((path.clone(), preload.clone()));
        let mut t = JsTransfer::default();
        for f in &preload {
            let fi = &info[f];
            t.raw += fi.bytes;
            t.gzip += fi.gzip;
            t.brotli += fi.brotli;
        }
        let mut client_assets: Vec<ClientAsset> = preload
            .iter()
            .map(|f| ClientAsset {
                file: f.clone(),
                integrity: info[f].integrity.clone(),
                bytes: info[f].bytes,
                kind: "script".into(),
            })
            .collect();
        for css in order_css(&ids, css_of(&preload)) {
            client_assets.push(ClientAsset {
                integrity: info[&css].integrity.clone(),
                bytes: info[&css].bytes,
                file: css,
                kind: "style".into(),
            });
        }
        if let Some(budget) = policy.budget_for(path) {
            let measured = match policy.js_budgets.measure {
                BudgetMeasure::Raw => t.raw,
                BudgetMeasure::Gzip => t.gzip,
                BudgetMeasure::Brotli => t.brotli,
            };
            if measured > budget {
                let m = policy.js_budgets.measure.as_str();
                let mut d = Diagnostic::new(
                    codes::BUDGET,
                    policy.soft_severity(),
                    format!(
                        "route {path} ships {measured} bytes of JS ({m}; raw {}, gzip {}, brotli {}), over its budget of {budget}",
                        t.raw, t.gzip, t.brotli
                    ),
                );
                d.module = Some(file.clone());
                d.route = Some(path.clone());
                diagnostics.push(d);
            }
        }
        route_entries.push(RouteEntry {
            path: path.clone(),
            file: file.clone(),
            client_assets,
            js_bytes: t.raw,
            capabilities: graph
                .route_capabilities
                .get(path)
                .cloned()
                .unwrap_or_default(),
            entries: Some(ids),
            preload: Some(preload),
            js_transfer: Some(t),
        });
    }

    // ── lazy ─────────────────────────────────────────────────────────
    let mut lazy: BTreeMap<String, String> = BTreeMap::new();
    for (i, c) in emit.chunks.iter().enumerate() {
        if plan.is_lazy_only(i) && !preloaded.contains(&c.file) {
            lazy.insert(c.file.clone(), info[&c.file].integrity.clone());
        }
    }

    // ── PP-SEC-003: secrets in emitted client files ──────────────────
    if let Some(e) = &engine {
        for f in e.secret_findings(&out_dir.join("client")) {
            if !f.hard && !policy.secrets.scan_output {
                continue;
            }
            let severity = if f.hard {
                Severity::Error
            } else {
                policy.soft_severity()
            };
            let file = format!("client/{}", f.file);
            let mut d = Diagnostic::new(
                codes::SECRET_OUTPUT,
                severity,
                format!(
                    "{file} contains a secret-looking token ({}: {})",
                    f.kind, f.redacted
                ),
            );
            d.module = Some(file.clone());
            d.file = Some(file);
            d.line = Some(f.line as u32);
            d.column = Some(f.column as u32);
            diagnostics.push(d);
        }
    }

    // ── .gz / .br siblings for every client file over 1 kB ───────────
    compress_client_dir(&out_dir.join("client"), &compressor)?;
    compressor.trim();

    // ── manifest v3 ──────────────────────────────────────────────────
    let (adapter, _) = discover_routes(root)?;
    let extras = ManifestV2Extras {
        routes: route_entries,
        csp: CspHashes::default(),
        build: BuildInfo {
            inputs_hash: inputs_hash(root, &module_paths, b.config_file, Some(b.policy_bytes)),
            reproducible: policy.reproducible,
            policy_hash: Some(sha256_b64(b.policy_bytes)),
        },
        capabilities_report: graph.capabilities_report.clone(),
    };
    let server_report = server.as_ref().map(|s| s.report.clone());
    let externals = server
        .as_ref()
        .map(|s| s.externals.clone())
        .unwrap_or_default();
    let v3 = ManifestV3Extras {
        entries: entries_v3,
        server: server.map(|s| ServerV3 {
            entries: s.entries,
            externals: s.externals,
        }),
        assets: asset_list(&out_dir, &emit, &route_preloads, alg)?,
        lazy,
        licenses_file,
        install_report,
        import_map: (policy.chunk_imports == ChunkImports::ImportMap).then(|| ImportMapV3 {
            integrity: emit
                .import_map
                .values()
                .filter_map(|f| info.get(f).map(|i| (f.clone(), i.integrity.clone())))
                .collect(),
            imports: emit.import_map.clone(),
        }),
    };
    adapter.write_manifest_v3(&out_dir.join("__pledge_ps_manifest.json"), extras, Some(v3))?;

    // ── diagnostics v2 ───────────────────────────────────────────────
    let mut all = graph.diagnostics.clone();
    all.extend(diagnostics.iter().cloned());
    let file = DiagnosticsFile::with_version(all, version);
    if file.has_errors() {
        return Err(fail_with(root, file.diagnostics, version));
    }
    file.write(root)?;

    Ok(V3Summary {
        modules: module_paths.len(),
        chunks: emit.chunks.len(),
        warnings: file.diagnostics,
        module_paths,
        read_files,
        externals,
        server_report,
    })
}

/// Manifest v3 `assets` (goal 111): every image, font or other file the
/// client chunks and their CSS reference, with integrity, size and the
/// routes whose preloaded chunks use it (assets reached only through a
/// lazy chunk list no route).
fn asset_list(
    out_dir: &Path,
    emit: &ClientEmit,
    route_preloads: &[(String, Vec<String>)],
    alg: &str,
) -> Result<Vec<AssetV3>> {
    let mut routes_of: BTreeMap<String, BTreeSet<String>> = BTreeMap::new();
    for c in &emit.chunks {
        for a in &c.assets {
            let routes = routes_of.entry(a.clone()).or_default();
            for (route, preload) in route_preloads {
                if preload.contains(&c.file) {
                    routes.insert(route.clone());
                }
            }
        }
    }
    let mut out = Vec::new();
    for (file, routes) in routes_of {
        let bytes = std::fs::read(out_dir.join(&file))?;
        out.push(AssetV3 {
            integrity: pledgepack_core::security::generate_sri_hash_with(&bytes, alg),
            bytes: bytes.len() as u64,
            routes: routes.into_iter().collect(),
            file,
        });
    }
    Ok(out)
}

/// Goal 121: PP-BND-001 for every server-only module key registered
/// (`__pp.def("<key>"`) in a client chunk. `chunks` is `(file, code)`.
fn server_keys_in_client_chunks(
    chunks: &[(String, String)],
    server_only: &BTreeSet<String>,
) -> Vec<Diagnostic> {
    let mut out = Vec::new();
    for (file, code) in chunks {
        for k in server_only {
            let needle = format!("__pp.def({}", serde_json::to_string(k).unwrap_or_default());
            if code.contains(&needle) {
                let mut d = Diagnostic::new(
                    codes::BOUNDARY,
                    Severity::Error,
                    format!("server-only module {k} is in client chunk {file}"),
                );
                d.module = Some(k.clone());
                d.file = Some(file.clone());
                out.push(d);
            }
        }
    }
    out
}

/// Result of the server build.
struct ServerBuild {
    read_files: pledgepack_core::unchanged::ReadFiles,
    entries: BTreeMap<String, ServerEntryV3>,
    externals: Vec<String>,
    module_paths: Vec<PathBuf>,
    /// Module keys of the server build that are server-only by policy
    /// (`server_only.patterns`, non-route server entries).
    server_only_keys: Vec<String>,
    report: ServerReport,
}

/// Build `server.entries` for Node into `<out>/server/` (goal 113).
fn build_server(
    config: &PledgeConfig,
    policy: &BuildPolicy,
    sp: &pledgepack_core::policy::ServerPolicy,
    graph: &pledgepack_core::policy_graph::GraphReport,
    hooks: Option<&dyn PluginHooks>,
) -> Result<ServerBuild> {
    let root = &config.root;
    let version = policy.diagnostics_version();
    let mut sc = config.clone();
    let mut files: Vec<String> = Vec::new();
    for e in &sp.entries {
        if !files.contains(&e.file) {
            files.push(e.file.clone());
        }
    }
    sc.entry = files;
    sc.target =
        pledgepack_core::config::TargetConfig::Single(pledgepack_core::config::Target::Node);
    // Goal 120: syntax is lowered to the oldest Node `engines.node` allows,
    // unless `build.target` names a target.
    if sc.build.target.is_none() {
        sc.build.target = client_v3::node_target_from_engines(root);
    }
    // Server maps are always written (for error reporting) — under
    // `server/`, which pledgejs never serves (goal 117).
    sc.source_maps = true;
    sc.build.strip_legal_comments = true;
    let spec = pledgepack_core::client_v3::ExternalsSpec {
        auto: sp.externals.auto,
        always: sp.externals.always.clone(),
    };
    let mut e = BuildEngine::new(Arc::new(sc.clone()))
        .without_router_generation()
        .with_externals(spec);
    e.build_with_hooks(hooks)?;
    let entry_ids = e.entry_ids();
    let mut optimizer = pledgepack_optimizer::Optimizer::for_config(config);
    {
        let g = e.graph();
        optimizer.optimize_with_config(&entry_ids, e.modules(), &g, &sc.build)?;
    }
    let demand = ExportDemand {
        used: optimizer.used_exports().clone(),
        opaque: optimizer.export_opaque().clone(),
        effects: optimizer.stub_effects().clone(),
    };
    let by_path: HashMap<PathBuf, ModuleId> = e
        .modules()
        .iter()
        .map(|(id, m)| (canon(&m.path), *id))
        .collect();
    let plan_id = |id: &str| id.strip_prefix("server:").unwrap_or(id).to_string();
    let mut entries = Vec::new();
    let mut missing = Vec::new();
    for se in &sp.entries {
        match by_path.get(&canon(&root.join(&se.file))) {
            Some(m) => entries.push((plan_id(&se.id), *m)),
            None => {
                let mut d = Diagnostic::new(
                    codes::ENTRY,
                    Severity::Error,
                    format!(
                        "server entry {:?}: {} was not part of the build",
                        se.id, se.file
                    ),
                );
                d.module = Some(se.file.clone());
                missing.push(d);
            }
        }
    }
    if !missing.is_empty() {
        return Err(fail_with(root, missing, version));
    }
    let deps: HashMap<ModuleId, (Vec<ModuleId>, Vec<ModuleId>)> = e
        .module_graph()
        .modules
        .iter()
        .map(|(id, n)| {
            (
                *id,
                (n.dependencies.clone(), n.dynamic_dependencies.clone()),
            )
        })
        .collect();
    let keys = e.module_keys();
    let vendor: HashSet<ModuleId> = e
        .modules()
        .iter()
        .filter(|(_, m)| in_node_modules(&m.path))
        .map(|(id, _)| *id)
        .collect();
    let stubbed: HashSet<ModuleId> = optimizer.stubbed_modules().iter().copied().collect();
    let plan = client_v3::plan(&PlanInput {
        entries,
        deps: &deps,
        keys: &keys,
        stubbed: &stubbed,
        vendor: &vendor,
    });
    let emit = e.emit_server_v3(&plan, Some(demand), hooks)?;
    // Goal 122: size and module count per server entry.
    let out_dir = canon(&root.join(&config.out_dir));
    let report_entries: Vec<(String, String)> = sp
        .entries
        .iter()
        .map(|se| (se.id.clone(), plan_id(&se.id)))
        .collect();
    let mut report = server_report(&out_dir, &plan, &emit, &report_entries)?;
    report.node_target = sc.build.target.clone();
    std::fs::write(
        out_dir.join("server").join("report.json"),
        format!("{}\n", serde_json::to_string_pretty(&report)?),
    )?;
    let mut out = BTreeMap::new();
    for se in &sp.entries {
        let pid = plan_id(&se.id);
        let Some(ep) = plan
            .entry_points
            .iter()
            .position(|x| !x.lazy && x.id == pid)
        else {
            continue;
        };
        let file = emit.chunks[plan.own_chunk[ep]].file.clone();
        let capabilities = graph
            .capabilities_report
            .get(&se.file)
            .cloned()
            .unwrap_or_default();
        out.insert(se.id.clone(), ServerEntryV3 { file, capabilities });
    }
    let patterns = {
        let mut b = globset::GlobSetBuilder::new();
        for p in &policy.server_only.patterns {
            if let Ok(g) = globset::Glob::new(p) {
                b.add(g);
            }
        }
        b.build().unwrap_or_else(|_| globset::GlobSet::empty())
    };
    let non_route: BTreeSet<&str> = sp
        .entries
        .iter()
        .filter(|x| !x.id.starts_with("server:route:"))
        .map(|x| x.file.as_str())
        .collect();
    let server_only_keys = keys
        .values()
        .filter(|k| patterns.is_match(k.as_str()) || non_route.contains(k.as_str()))
        .cloned()
        .collect();
    Ok(ServerBuild {
        entries: out,
        externals: e.externals_used(),
        module_paths: e.modules().values().map(|m| m.path.clone()).collect(),
        read_files: e.read_files(),
        server_only_keys,
        report,
    })
}

/// Ordered preload list for a route's entries: shared chunks (in plan
/// order), then the lazy-chunk map, then each entry's own chunk — every
/// file after the files it imports.
fn preload_for(
    ids: &[String],
    ep_index: &HashMap<&str, usize>,
    plan: &ChunkPlan,
    emit: &ClientEmit,
) -> Vec<String> {
    let mut shared: BTreeSet<usize> = BTreeSet::new();
    let mut map = false;
    let mut own: Vec<usize> = Vec::new();
    for id in ids {
        let Some(&ep) = ep_index.get(id.as_str()) else {
            continue;
        };
        let c = plan.own_chunk[ep];
        shared.extend(plan.chunks[c].imports.iter().copied());
        if emit
            .lazy_map
            .as_ref()
            .is_some_and(|m| emit.chunks[c].imports.contains(m))
        {
            map = true;
        }
        if !own.contains(&c) {
            own.push(c);
        }
    }
    let mut out: Vec<String> = shared
        .iter()
        .map(|&i| emit.chunks[i].file.clone())
        .collect();
    if map && let Some(m) = &emit.lazy_map {
        out.push(m.clone());
    }
    out.extend(own.iter().map(|&i| emit.chunks[i].file.clone()));
    out
}

/// PP-INT-001: installed packages whose content is not what the lockfile says.
/// Also asked for a build that is skipped.
pub fn integrity_diagnostics(
    config: &PledgeConfig,
    policy: &BuildPolicy,
    module_paths: &[PathBuf],
) -> Vec<Diagnostic> {
    if policy.integrity.node_modules == pledgepack_core::policy::IntegrityMode::Off {
        return Vec::new();
    }
    let root = &config.root;
    let dirs: BTreeSet<PathBuf> = module_paths
        .iter()
        .filter_map(|p| pledgepack_core::client_v3::package_dir_of(p))
        .filter_map(|d| {
            // installed path relative to the project root, as the lockfile keys it
            let c = canon(&d);
            let r = canon(root);
            c.strip_prefix(&r).ok().map(|rel| root.join(rel))
        })
        .collect();
    pledgepack_core::integrity::check_node_modules(
        root,
        &dirs,
        policy.integrity.node_modules,
        &cache_dir_of(config),
    )
}

fn cache_dir_of(config: &PledgeConfig) -> PathBuf {
    // An absolute `cache.dir` replaces the root.
    config.root.join(&config.cache.dir)
}

/// Every script and stylesheet a page may load.
fn sent_files(emit: &ClientEmit) -> Vec<String> {
    let scripts = emit.chunks.iter().map(|c| c.file.clone());
    let styles = emit.chunks.iter().filter_map(|c| c.css.clone());
    scripts.chain(styles).chain(emit.lazy_map.clone()).collect()
}

/// Write `<name>.gz` and `<name>.br` next to every file in `dir` over
/// [`COMPRESS_MIN_BYTES`] (reproducible: zero gzip mtime).
pub fn compress_client_dir(dir: &Path, compressor: &Compressor) -> Result<usize> {
    let mut files = Vec::new();
    let mut stack = vec![dir.to_path_buf()];
    while let Some(d) = stack.pop() {
        let Ok(rd) = std::fs::read_dir(&d) else {
            continue;
        };
        for e in rd.flatten() {
            let ft = e.file_type()?;
            let p = e.path();
            if ft.is_dir() {
                stack.push(p);
            } else if ft.is_file() && !p.extension().is_some_and(|x| x == "gz" || x == "br") {
                files.push(p);
            }
        }
    }
    files.sort();
    let mut contents = Vec::new();
    for f in files {
        let bytes = std::fs::read(&f)?;
        if bytes.len() > COMPRESS_MIN_BYTES {
            contents.push((f, bytes));
        }
    }
    let copies = compressor.copies(
        &contents
            .iter()
            .map(|(_, b)| b.as_slice())
            .collect::<Vec<_>>(),
    );
    for ((f, _), copies) in contents.iter().zip(&copies) {
        for (ext, copy) in [(".gz", copies.gzip()), (".br", copies.brotli())] {
            let mut name = f.clone().into_os_string();
            name.push(ext);
            std::fs::write(name, copy)?;
        }
    }
    Ok(contents.len())
}

/// ROADMAP-2 goal 172: every package in the build — bundled (from module
/// paths) or left external by the server build — that has install scripts
/// or native code, keyed by package name.
fn install_report(
    root: &Path,
    module_paths: &[PathBuf],
    externals: &[String],
) -> BTreeMap<String, InstallReportEntry> {
    let mut dirs: BTreeMap<PathBuf, bool> = BTreeMap::new();
    for p in module_paths {
        if let Some(d) = package_dir(p) {
            dirs.entry(canon(&d)).or_insert(false);
        }
    }
    for name in externals {
        let d = root.join("node_modules").join(name);
        if d.is_dir() {
            dirs.insert(canon(&d), true);
        }
    }
    let mut out = BTreeMap::new();
    for (dir, external) in dirs {
        let facts = client_v3::package_install_facts(&dir);
        if !facts.any() {
            continue;
        }
        let pkg: serde_json::Value = std::fs::read_to_string(dir.join("package.json"))
            .ok()
            .and_then(|t| serde_json::from_str(&t).ok())
            .unwrap_or_default();
        let Some(name) = pkg["name"].as_str().filter(|n| !n.is_empty()) else {
            continue;
        };
        let e: &mut InstallReportEntry = out.entry(name.to_string()).or_default();
        e.version = pkg["version"].as_str().unwrap_or_default().to_string();
        for s in facts.scripts {
            if !e.install_scripts.contains(&s) {
                e.install_scripts.push(s);
            }
        }
        e.native |= facts.native;
        e.external |= external;
    }
    out
}

/// `node_modules/<pkg>` (or `@scope/pkg`) directory holding `path`.
fn package_dir(path: &Path) -> Option<PathBuf> {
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

/// Write `client/LICENSES.txt` listing every bundled npm package with its
/// version and licence (ROADMAP-2 goal 126). `None` when nothing from
/// `node_modules` was bundled.
fn write_licenses(out_dir: &Path, module_paths: &[PathBuf]) -> Result<Option<String>> {
    let mut pkgs: BTreeMap<String, (String, String)> = BTreeMap::new();
    let mut banners: BTreeMap<String, BTreeSet<String>> = BTreeMap::new();
    let mut files_of: BTreeMap<PathBuf, Vec<PathBuf>> = BTreeMap::new();
    for p in module_paths {
        if let Some(d) = package_dir(p) {
            files_of.entry(d).or_default().push(p.clone());
        }
    }
    for (dir, files) in files_of {
        let Ok(text) = std::fs::read_to_string(dir.join("package.json")) else {
            continue;
        };
        let Ok(v) = serde_json::from_str::<serde_json::Value>(&text) else {
            continue;
        };
        let name = v["name"].as_str().unwrap_or_default().to_string();
        if name.is_empty() {
            continue;
        }
        let version = v["version"].as_str().unwrap_or("").to_string();
        let license = match &v["license"] {
            serde_json::Value::String(s) => s.clone(),
            serde_json::Value::Object(o) => o
                .get("type")
                .and_then(|t| t.as_str())
                .unwrap_or("UNKNOWN")
                .to_string(),
            _ => "UNKNOWN".to_string(),
        };
        let id = format!("{name}@{version}");
        for f in files {
            if let Ok(src) = std::fs::read_to_string(&f) {
                banners
                    .entry(id.clone())
                    .or_default()
                    .extend(legal_comments(&src));
            }
        }
        pkgs.insert(id, (name, license));
    }
    if pkgs.is_empty() {
        return Ok(None);
    }
    let mut text = String::from("Third-party packages bundled into this build\n\n");
    for (id, (_, license)) in &pkgs {
        text.push_str(&format!("{id}: {license}\n"));
    }
    // Legal comments stripped from the chunks (goal 126), per package.
    for (id, list) in &banners {
        for b in list {
            text.push_str(&format!("\n--- {id} ---\n{b}\n"));
        }
    }
    std::fs::write(out_dir.join("client/LICENSES.txt"), text)?;
    Ok(Some("client/LICENSES.txt".to_string()))
}

/// Legal comments of a source file, as a bundler keeps them: block
/// comments starting with `/*!` or containing `@license` / `@preserve`, and
/// line comments starting with `//!` (ROADMAP-2 goal 126).
fn legal_comments(src: &str) -> Vec<String> {
    let mut out = Vec::new();
    let b = src.as_bytes();
    let mut i = 0;
    let mut quote: Option<u8> = None;
    while i + 1 < b.len() {
        let c = b[i];
        if let Some(q) = quote {
            if c == b'\\' {
                i += 2;
                continue;
            }
            if c == q || (c == b'\n' && q != b'`') {
                quote = None;
            }
            i += 1;
            continue;
        }
        match (c, b[i + 1]) {
            (b'/', b'*') => {
                let end = src[i + 2..]
                    .find("*/")
                    .map(|e| i + 2 + e + 2)
                    .unwrap_or(b.len());
                let text = &src[i..end];
                if text.starts_with("/*!")
                    || text.contains("@license")
                    || text.contains("@preserve")
                {
                    out.push(text.to_string());
                }
                i = end;
            }
            (b'/', b'/') => {
                let end = src[i..].find('\n').map(|e| i + e).unwrap_or(b.len());
                if src[i..end].starts_with("//!") {
                    out.push(src[i..end].trim_end().to_string());
                }
                i = end;
            }
            (b'"' | b'\'' | b'`', _) => {
                quote = Some(c);
                i += 1;
            }
            _ => i += 1,
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Goal 121: a server-only module registered in a client chunk is
    /// PP-BND-001 naming the module and the chunk; other keys are not.
    #[test]
    fn server_only_key_in_a_client_chunk_is_bnd_001() {
        let chunks = vec![
            (
                "client/route-orders.abc.js".to_string(),
                "__pp.def(\"app/orders/page.tsx\",function(){});\n__pp.def(\"app/db.server.ts\",function(){});".to_string(),
            ),
            (
                "client/shared.def.js".to_string(),
                "__pp.def(\"lib/fmt.ts\",function(){});".to_string(),
            ),
        ];
        let server_only: BTreeSet<String> = ["app/db.server.ts", "app/api/orders/route.ts"]
            .iter()
            .map(|s| s.to_string())
            .collect();
        let d = server_keys_in_client_chunks(&chunks, &server_only);
        assert_eq!(d.len(), 1, "{d:#?}");
        assert_eq!(d[0].code, codes::BOUNDARY);
        assert_eq!(d[0].module.as_deref(), Some("app/db.server.ts"));
        assert_eq!(d[0].file.as_deref(), Some("client/route-orders.abc.js"));
        assert!(server_keys_in_client_chunks(&chunks[1..], &server_only).is_empty());
    }

    #[test]
    fn legal_comments_are_found_outside_strings() {
        let src = "/*! pkg v1 | MIT */\nvar s = '/*! not a comment */';\n/** @license Apache-2.0 */\n/* plain */\n//! line banner\n// normal\n";
        assert_eq!(
            legal_comments(src),
            [
                "/*! pkg v1 | MIT */",
                "/** @license Apache-2.0 */",
                "//! line banner"
            ]
        );
    }

    #[test]
    fn package_dir_handles_scopes_and_nesting() {
        let p = Path::new("/a/node_modules/react/cjs/react.js");
        assert_eq!(package_dir(p).unwrap(), Path::new("/a/node_modules/react"));
        let p = Path::new("/a/node_modules/@scope/pkg/index.js");
        assert_eq!(
            package_dir(p).unwrap(),
            Path::new("/a/node_modules/@scope/pkg")
        );
        let p = Path::new("/a/node_modules/x/node_modules/y/i.js");
        assert_eq!(
            package_dir(p).unwrap(),
            Path::new("/a/node_modules/x/node_modules/y")
        );
        assert!(package_dir(Path::new("/a/src/x.ts")).is_none());
    }

    #[test]
    fn compress_writes_siblings_only_over_1kb() {
        let t = tempfile::tempdir().unwrap();
        std::fs::write(t.path().join("small.js"), "x".repeat(1024)).unwrap();
        std::fs::write(t.path().join("big.js"), "y".repeat(1025)).unwrap();
        assert_eq!(
            compress_client_dir(t.path(), &Compressor::default()).unwrap(),
            1
        );
        assert!(t.path().join("big.js.gz").exists() && t.path().join("big.js.br").exists());
        assert!(!t.path().join("small.js.gz").exists());
        // idempotent: siblings are never compressed again
        assert_eq!(
            compress_client_dir(t.path(), &Compressor::default()).unwrap(),
            1
        );
        assert!(!t.path().join("big.js.gz.gz").exists());
    }
}
