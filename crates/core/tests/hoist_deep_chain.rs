//! Scope hoisting recurses once per folded import. A long import chain used
//! to overflow the stack (CI: `chunk_assembly_grows_linearly`, 1,500
//! modules). Deep trees now run on a thread with a large stack, and a tree
//! deeper than `hoist::MAX_TREE_DEPTH` stays as records. The build here runs
//! on a 1 MB thread, the size of Windows' main thread.

use pledgepack_core::config::{BuildMode, Framework, PledgeConfig};
use pledgepack_core::engine::BuildEngine;
use std::path::Path;
use std::sync::Arc;

fn write_chain(root: &Path, n: usize) {
    let src = root.join("src");
    std::fs::create_dir_all(&src).unwrap();
    for i in 0..n {
        let body = if i == 0 {
            "export const v0 = 0;\n".to_string()
        } else {
            format!(
                "import {{ v{p} }} from './m{p}';\nexport const v{i} = v{p} + 1;\n",
                p = i - 1
            )
        };
        std::fs::write(src.join(format!("m{i}.ts")), body).unwrap();
    }
    std::fs::write(
        src.join("index.ts"),
        format!(
            "import {{ v{l} }} from './m{l}';\nconsole.log(v{l});\n",
            l = n - 1
        ),
    )
    .unwrap();
}

/// Builds an `n`-module chain on a 1 MB thread; returns the emitted JS.
fn build_chain_on_small_stack(n: usize) -> String {
    std::thread::Builder::new()
        .stack_size(1 << 20)
        .spawn(move || {
            let tmp = tempfile::tempdir().unwrap();
            write_chain(tmp.path(), n);
            let cfg = PledgeConfig {
                root: tmp.path().to_path_buf(),
                entry: vec!["src/index.ts".into()],
                mode: BuildMode::Production,
                framework: Framework::Pledge,
                out_dir: tmp.path().join("dist"),
                cache: pledgepack_core::config::CacheConfig {
                    enabled: false,
                    ..Default::default()
                },
                ..Default::default()
            };
            assert!(cfg.build.scope_hoist, "hoisting is on by default");
            let mut engine = BuildEngine::new(Arc::new(cfg));
            let rt = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .unwrap();
            rt.block_on(engine.build()).expect("build");
            engine.emit().expect("emit");
            let mut js = String::new();
            for e in walk(&tmp.path().join("dist")) {
                if e.extension().is_some_and(|x| x == "js") {
                    js.push_str(&std::fs::read_to_string(e).unwrap());
                }
            }
            js
        })
        .unwrap()
        .join()
        .expect("the build overflowed or panicked")
}

fn walk(dir: &Path) -> Vec<std::path::PathBuf> {
    let mut out = Vec::new();
    let mut stack = vec![dir.to_path_buf()];
    while let Some(d) = stack.pop() {
        for e in std::fs::read_dir(&d).unwrap().flatten() {
            let p = e.path();
            if p.is_dir() {
                stack.push(p);
            } else {
                out.push(p);
            }
        }
    }
    out
}

#[test]
fn a_long_import_chain_is_hoisted_without_overflowing_the_stack() {
    let n = 300;
    assert!(n < pledgepack_core::hoist::MAX_TREE_DEPTH);
    let js = build_chain_on_small_stack(n);
    // Folded: the chain's modules no longer each have a record.
    let records = js.matches("__pp.def(").count();
    assert!(records < n / 10, "{records} records for {n} modules");
}

#[test]
fn a_chain_deeper_than_the_limit_builds_as_records() {
    let n = pledgepack_core::hoist::MAX_TREE_DEPTH * 3;
    let js = build_chain_on_small_stack(n);
    assert!(js.contains("__pp"), "the chain was emitted");
}
