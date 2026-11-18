//! PRODUCTION-READINESS-100 goal 38: measure the cost of the AST-based
//! side-effect/edge analysis (`analyze_all`) and the export-demand fixpoint
//! (`analyze_demand`) on a synthetic but non-trivial module graph — a chain
//! of re-exporting barrel files plus leaf modules — so regressions in the
//! optimizer's core pass are visible in CI's bench artifacts.

use criterion::{Criterion, criterion_group, criterion_main};
use pledgepack_core::Graph;
use pledgepack_core::module::{ModuleId, ModuleKind, ResolvedModule};
use pledgepack_optimizer::tree_shake::{analyze_all, analyze_demand};
use std::collections::HashMap;
use std::path::PathBuf;

/// A synthetic graph: `entry` imports one name from `barrel0`, each barrel
/// re-exports from the next plus two leaf modules. ~3*N modules total.
fn fixture(n: usize) -> (Graph, HashMap<ModuleId, ResolvedModule>) {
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

    let entry = add(
        "/p/src/entry.js".to_string(),
        "import { v0 } from './barrel0';\nconsole.log(v0);".to_string(),
    );
    let mut prev_leaf_a = entry;
    let mut prev_leaf_b = entry;
    let mut prev_barrel = entry;
    for i in 0..n {
        let a = add(
            format!("/p/src/leaf{i}a.js"),
            format!("export const v{i}a = {i};"),
        );
        let b = add(
            format!("/p/src/leaf{i}b.js"),
            format!("export const v{i}b = {i};"),
        );
        let barrel = add(
            format!("/p/src/barrel{i}.js"),
            if i == 0 {
                format!(
                    "export {{ v0 }} from './leaf0';\nexport {{ v{i}a }} from './leaf{i}a';\nexport {{ v{i}b }} from './leaf{i}b';"
                )
            } else {
                format!(
                    "export {{ v{j} }} from './barrel{j}';\nexport {{ v{i}a }} from './leaf{i}a';\nexport {{ v{i}b }} from './leaf{i}b';",
                    j = i - 1
                )
            },
        );
        if i == 0 {
            let root_leaf = add(
                "/p/src/leaf0.js".to_string(),
                "export const v0 = 0;".to_string(),
            );
            graph.add_dependency(barrel, root_leaf);
        } else {
            graph.add_dependency(barrel, prev_barrel);
        }
        graph.add_dependency(barrel, a);
        graph.add_dependency(barrel, b);
        prev_leaf_a = a;
        prev_leaf_b = b;
        prev_barrel = barrel;
    }
    let _ = (prev_leaf_a, prev_leaf_b);
    graph.add_dependency(entry, prev_barrel);
    (graph, modules)
}

fn bench_demand(c: &mut Criterion) {
    let (graph, modules) = fixture(200);
    let entries = vec![0 as ModuleId];
    let reachable: std::collections::HashSet<ModuleId> = modules.keys().copied().collect();

    c.bench_function("analyze_all_600_modules", |b| {
        b.iter(|| analyze_all(std::hint::black_box(&modules)))
    });

    let analyses = analyze_all(&modules);
    c.bench_function("analyze_demand_600_modules", |b| {
        b.iter(|| {
            analyze_demand(
                std::hint::black_box(&entries),
                std::hint::black_box(&reachable),
                std::hint::black_box(&modules),
                std::hint::black_box(&analyses),
                std::hint::black_box(&graph),
            )
        })
    });
}

criterion_group!(benches, bench_demand);
criterion_main!(benches);
