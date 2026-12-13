//! ROADMAP-2 goal 153: export-demand analysis has no quadratic path. The
//! analysis runs on a graph and on one ten times larger; the larger may
//! take at most 25× as long (linear ~10×, quadratic ~100×). The fastest of
//! three runs counts.

use pledgepack_core::Graph;
use pledgepack_core::module::{ModuleId, ModuleKind, ResolvedModule};
use pledgepack_optimizer::tree_shake::{analyze_all, analyze_demand};
use std::collections::{HashMap, HashSet};
use std::path::PathBuf;
use std::time::{Duration, Instant};

/// `n` leaf modules with two exports each (one used), a barrel per ten
/// leaves re-exporting them, and modules importing through the barrels and
/// from earlier leaves directly.
fn fixture(n: usize) -> (Graph, HashMap<ModuleId, ResolvedModule>, ModuleId) {
    let graph = Graph::new();
    let mut modules = HashMap::new();
    let mut add = |path: String, source: String| -> ModuleId {
        let id = graph.add_module(&path);
        modules.insert(
            id,
            ResolvedModule {
                id,
                path: PathBuf::from(path),
                kind: ModuleKind::JavaScript,
                source: source.into_bytes(),
                content_hash: 0,
            },
        );
        id
    };
    let mut leaves = Vec::new();
    for i in 0..n {
        let mut src = String::new();
        if i > 0 {
            src.push_str(&format!(
                "import {{ used{p} }} from './leaf{p}';\n",
                p = i / 2
            ));
        }
        src.push_str(&format!(
            "export const used{i} = {i};\nexport const dead{i} = 'dead';\n"
        ));
        if i > 0 {
            src.push_str(&format!("console.log(used{});\n", i / 2));
        }
        leaves.push(add(format!("/p/src/leaf{i}.js"), src));
    }
    for i in 1..n {
        graph.add_dependency(leaves[i], leaves[i / 2]);
    }
    let mut barrels = Vec::new();
    for b in 0..n.div_ceil(10) {
        let mut src = String::new();
        for i in b * 10..((b + 1) * 10).min(n) {
            src.push_str(&format!(
                "export {{ used{i}, dead{i} }} from './leaf{i}';\n"
            ));
        }
        let id = add(format!("/p/src/barrel{b}.js"), src);
        for leaf in &leaves[b * 10..((b + 1) * 10).min(n)] {
            graph.add_dependency(id, *leaf);
        }
        barrels.push(id);
    }
    let mut entry_src = String::new();
    for (b, _) in barrels.iter().enumerate() {
        entry_src.push_str(&format!(
            "import {{ used{i} }} from './barrel{b}';\nconsole.log(used{i});\n",
            i = b * 10
        ));
    }
    let entry = add("/p/src/entry.js".to_string(), entry_src);
    for b in &barrels {
        graph.add_dependency(entry, *b);
    }
    (graph, modules, entry)
}

fn demand_time(n: usize) -> Duration {
    let (graph, modules, entry) = fixture(n);
    let reachable: HashSet<ModuleId> = modules.keys().copied().collect();
    let analyses = analyze_all(&modules);
    (0..3)
        .map(|_| {
            let t = Instant::now();
            let d = analyze_demand(&[entry], &reachable, &modules, &analyses, &graph);
            std::hint::black_box(&d);
            t.elapsed()
        })
        .min()
        .unwrap()
}

#[test]
fn export_demand_grows_linearly() {
    let small = demand_time(500);
    let large = demand_time(5000);
    let ratio = large.as_secs_f64() / small.as_secs_f64().max(1e-6);
    eprintln!("export demand: {small:?} → {large:?} for 10× the modules (×{ratio:.1}, limit ×25)");
    assert!(
        ratio < 25.0,
        "export-demand analysis grew ×{ratio:.1} for 10× the modules: quadratic?"
    );
}
