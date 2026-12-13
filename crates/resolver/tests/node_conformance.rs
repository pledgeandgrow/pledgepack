//! ROADMAP-2 goal 158: `exports` and `imports` conditions, checked against
//! Node's own resolver.
//!
//! The fixture follows the cases of Node's `test-esm-exports` /
//! `test-esm-imports` suites (condition order as written, nested
//! conditions, `null` exclusions, pattern specificity, invalid-target array
//! fallback, unlisted subpaths, `#` imports with conditions and bare
//! targets). Node resolves every specifier with `import.meta.resolve`
//! (conditions `node`, `import`, `default`) and `require.resolve` (`node`,
//! `require`, `default`); the Rust resolver, in the matching
//! [`ResolveContext`], must give the same file or also fail.
//!
//! One documented divergence is asserted separately: for ESM importers the
//! resolver also accepts the bundler `module` condition.

use pledgepack_resolver::{ResolveContext, ResolveModuleType, ResolveRuntime, Resolver};
use std::path::{Path, PathBuf};
use std::process::Command;

fn w(root: &Path, rel: &str, body: &str) {
    let p = root.join(rel);
    std::fs::create_dir_all(p.parent().unwrap()).unwrap();
    std::fs::write(p, body).unwrap();
}

const SPECIFIERS: &[&str] = &[
    "pkg",
    "pkg/order",
    "pkg/order2",
    "pkg/nullcond",
    "pkg/array",
    "pkg/features/a.js",
    "pkg/features/private/b.js",
    "pkg/features/x/y.js",
    "pkg/dir/z.js",
    "pkg/nested",
    "pkg/unlisted",
    "pkg/package.json",
    "sugar",
    "#dep",
    "#internal/u.js",
    "#cond",
    "#missing",
];

fn fixture(root: &Path) {
    w(
        root,
        "package.json",
        r##"{
  "name": "app",
  "imports": {
    "#dep": { "node": "dep", "default": "./src/polyfill.js" },
    "#internal/*.js": "./src/internal/*.js",
    "#cond": { "import": "./src/ci.mjs", "require": "./src/cr.cjs" }
  }
}"##,
    );
    for f in [
        "src/polyfill.js",
        "src/internal/u.js",
        "src/ci.mjs",
        "src/cr.cjs",
    ] {
        w(root, f, "");
    }
    w(
        root,
        "node_modules/pkg/package.json",
        r#"{
  "name": "pkg",
  "exports": {
    ".": {
      "import": { "node": "./esm-node.mjs", "default": "./esm.mjs" },
      "require": "./cjs.cjs",
      "default": "./fallback.js"
    },
    "./order": { "default": "./order-default.js", "node": "./order-node.js" },
    "./order2": { "require": "./r.cjs", "node": "./n.js", "import": "./i.mjs" },
    "./nullcond": { "node": null, "default": "./nc.js" },
    "./array": ["not-a-relative-target", "./arr.js"],
    "./features/*.js": "./src/features/*.js",
    "./features/private/*": null,
    "./features/x/*.js": { "node": "./src/x/*.node.js", "default": "./src/x/*.js" },
    "./dir/*": "./src/dir/*",
    "./nested": { "node": { "import": { "default": "./deep-esm.mjs" }, "require": "./deep.cjs" } }
  }
}"#,
    );
    for f in [
        "esm-node.mjs",
        "esm.mjs",
        "cjs.cjs",
        "fallback.js",
        "order-default.js",
        "order-node.js",
        "r.cjs",
        "n.js",
        "i.mjs",
        "nc.js",
        "arr.js",
        "unlisted.js",
        "src/features/a.js",
        "src/features/private/b.js",
        "src/x/y.node.js",
        "src/x/y.js",
        "src/dir/z.js",
        "deep-esm.mjs",
        "deep.cjs",
    ] {
        w(root, &format!("node_modules/pkg/{f}"), "");
    }
    // Conditions sugar at the top level, in an order that differs from the
    // resolver's own priority list.
    w(
        root,
        "node_modules/sugar/package.json",
        r#"{ "name": "sugar", "exports": { "default": "./d.js", "import": "./i.mjs" } }"#,
    );
    w(root, "node_modules/sugar/d.js", "");
    w(root, "node_modules/sugar/i.mjs", "");
    w(
        root,
        "node_modules/dep/package.json",
        r#"{ "name": "dep", "main": "./main.js" }"#,
    );
    w(root, "node_modules/dep/main.js", "");
}

/// `root` without the Windows verbatim prefix, for child processes.
fn dir_of(root: &Path) -> PathBuf {
    let s = root.to_string_lossy();
    PathBuf::from(s.strip_prefix(r"\\?\").unwrap_or(&s).to_string())
}

/// Node's answer for each specifier: a canonical path, or `None` (error).
fn node_resolve(root: &Path, esm: bool) -> Vec<Option<PathBuf>> {
    let list = serde_json::to_string(SPECIFIERS).unwrap();
    let (file, body) = if esm {
        (
            "src/probe.mjs",
            format!(
                "import {{ fileURLToPath }} from 'node:url';\n\
                 const out = {list}.map((s) => {{ try {{ return fileURLToPath(import.meta.resolve(s)); }} catch (e) {{ return null; }} }});\n\
                 console.log(JSON.stringify(out));\n"
            ),
        )
    } else {
        (
            "src/probe.cjs",
            format!(
                "const out = {list}.map((s) => {{ try {{ return require.resolve(s); }} catch (e) {{ return null; }} }});\n\
                 console.log(JSON.stringify(out));\n"
            ),
        )
    };
    w(root, file, &body);
    // Relative path: Node rejects Windows verbatim (`\\?\`) paths.
    let out = Command::new("node")
        .arg(file)
        .current_dir(dir_of(root))
        .output()
        .expect("node on PATH");
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let v: Vec<Option<String>> = serde_json::from_slice(&out.stdout).unwrap();
    v.into_iter()
        .map(|p| {
            p.map(|p| {
                // import.meta.resolve does not check that the file exists.
                let p = PathBuf::from(p);
                p.canonicalize().unwrap_or(p)
            })
            .filter(|p| p.is_file())
        })
        .collect()
}

fn ours(root: &Path, module_type: ResolveModuleType) -> Vec<Option<PathBuf>> {
    let exts = [".js", ".mjs", ".cjs", ".json"]
        .iter()
        .map(|s| s.to_string())
        .collect();
    let r = Resolver::with_context(
        root.to_path_buf(),
        exts,
        vec![],
        ResolveContext {
            runtime: ResolveRuntime::Node,
            module_type,
        },
    );
    let importer = root.join("src/probe.js");
    SPECIFIERS
        .iter()
        .map(|s| {
            r.resolve(s, &importer)
                .ok()
                .map(|p| p.canonicalize().unwrap_or(p))
        })
        .collect()
}

fn rel(root: &Path, p: &Option<PathBuf>) -> String {
    match p {
        Some(p) => p
            .strip_prefix(root)
            .unwrap_or(p)
            .to_string_lossy()
            .replace('\\', "/"),
        None => "<error>".into(),
    }
}

#[test]
fn exports_and_imports_conditions_match_node() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().canonicalize().unwrap();
    fixture(&root);
    let mut diffs = Vec::new();
    for (esm, ty) in [
        (true, ResolveModuleType::Esm),
        (false, ResolveModuleType::Cjs),
    ] {
        let node = node_resolve(&root, esm);
        let mine = ours(&root, ty);
        // The fixture is meaningful only if Node resolves most of it.
        assert!(node.iter().filter(|p| p.is_some()).count() >= 10);
        for ((spec, n), m) in SPECIFIERS.iter().zip(&node).zip(&mine) {
            if n != m {
                diffs.push(format!(
                    "{} {spec}: node={} pledge={}",
                    if esm { "import" } else { "require" },
                    rel(&root, n),
                    rel(&root, m)
                ));
            }
        }
    }
    assert!(diffs.is_empty(), "differs from Node:\n{}", diffs.join("\n"));
}

/// The bundler `module` condition is the one intended difference: ESM
/// importers accept it, CommonJS importers do not; still in author order.
#[test]
fn module_condition_is_an_esm_bundler_extension_in_author_order() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().canonicalize().unwrap();
    w(
        &root,
        "node_modules/m/package.json",
        r#"{ "exports": { "module": "./m.mjs", "require": "./r.cjs", "default": "./d.js" } }"#,
    );
    for f in ["m.mjs", "r.cjs", "d.js"] {
        w(&root, &format!("node_modules/m/{f}"), "");
    }
    let resolve = |ty| {
        Resolver::with_context(
            root.clone(),
            vec![".js".into()],
            vec![],
            ResolveContext {
                runtime: ResolveRuntime::Node,
                module_type: ty,
            },
        )
        .resolve("m", &root.join("src/a.js"))
        .unwrap()
    };
    assert!(resolve(ResolveModuleType::Esm).ends_with("m.mjs"));
    assert!(resolve(ResolveModuleType::Cjs).ends_with("r.cjs"));
}
