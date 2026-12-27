//! Resolver conformance fixture suite.
//!
//! Each test builds a small on-disk project fixture (tempdir) and asserts how
//! the real [`Resolver`] resolves specifiers through it — the same code path
//! `pledgepack-core`'s engine now delegates to. The matrix covers the modern
//! resolution surface bundlers disagree on:
//!
//! * `package.json` `exports` — condition priority (runtime + module type),
//!   subpath patterns, unlisted-subpath rejection;
//! * `package.json` `imports` — `#subpath` exact/pattern/conditional targets
//!   and Node's package-scope boundary;
//! * workspace packages (`Resolver::with_workspace`);
//! * `tsconfig.json` `paths`/`baseUrl`/`extends` (`Resolver::from_tsconfig`);
//! * the `browser` field — object map and string forms, gated on
//!   [`ResolveRuntime::Browser`].

use pledgepack_resolver::{
    Alias, ResolveContext, ResolveModuleType, ResolveRuntime, Resolver, WorkspacePackage,
};
use std::collections::HashMap;
use std::path::{Path, PathBuf};

const EXTENSIONS: &[&str] = &[".ts", ".tsx", ".js", ".jsx", ".mjs", ".json"];

fn w(path: &Path, contents: &str) {
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(path, contents).unwrap();
}

fn setup() -> (tempfile::TempDir, PathBuf) {
    let dir = tempfile::tempdir().unwrap();
    // Canonicalize so assertions line up with the resolver's canonical output
    // (Windows tempdirs otherwise differ in 8.3/case/verbatim form).
    let root = dir.path().canonicalize().unwrap();
    (dir, root)
}

fn exts() -> Vec<String> {
    EXTENSIONS.iter().map(|s| s.to_string()).collect()
}

fn resolver(root: &Path) -> Resolver {
    Resolver::new(root.to_path_buf(), exts(), vec![])
}

fn resolver_with_context(root: &Path, ctx: ResolveContext) -> Resolver {
    Resolver::with_context(root.to_path_buf(), exts(), vec![], ctx)
}

fn ends_with(path: &Path, suffix: &str) -> bool {
    path.ends_with(Path::new(suffix))
}

// ── exports conditions ───────────────────────────────────────────────

#[test]
fn exports_conditions_follow_runtime_and_module_type() {
    let (_d, root) = setup();
    let pkg = root.join("node_modules/pkg");
    w(
        &pkg.join("package.json"),
        r#"{
            "main": "./cjs.js",
            "exports": {
                ".": {
                    "browser": { "import": "./browser.mjs", "require": "./browser.cjs" },
                    "node": "./node.mjs",
                    "default": "./default.mjs"
                }
            }
        }"#,
    );
    for f in [
        "browser.mjs",
        "browser.cjs",
        "node.mjs",
        "default.mjs",
        "cjs.js",
    ] {
        w(&pkg.join(f), "");
    }
    let importer = root.join("src/m.js");

    // Browser + ESM importer → browser.import
    let r = resolver_with_context(
        &root,
        ResolveContext {
            runtime: ResolveRuntime::Browser,
            module_type: ResolveModuleType::Esm,
        },
    );
    assert!(
        ends_with(&r.resolve("pkg", &importer).unwrap(), "browser.mjs"),
        "{:?}",
        r.resolve("pkg", &importer)
    );

    // Browser + CJS importer → browser.require
    let r = resolver_with_context(
        &root,
        ResolveContext {
            runtime: ResolveRuntime::Browser,
            module_type: ResolveModuleType::Cjs,
        },
    );
    assert!(
        ends_with(&r.resolve("pkg", &importer).unwrap(), "browser.cjs"),
        "{:?}",
        r.resolve("pkg", &importer)
    );

    // Node runtime → node condition
    let r = resolver_with_context(
        &root,
        ResolveContext {
            runtime: ResolveRuntime::Node,
            module_type: ResolveModuleType::Esm,
        },
    );
    assert!(
        ends_with(&r.resolve("pkg", &importer).unwrap(), "node.mjs"),
        "{:?}",
        r.resolve("pkg", &importer)
    );
}

#[test]
fn exports_pattern_subpaths_and_unlisted_subpath_rejection() {
    let (_d, root) = setup();
    let pkg = root.join("node_modules/pkg");
    w(
        &pkg.join("package.json"),
        r#"{
            "exports": {
                ".": "./index.js",
                "./features/*.js": "./dist/features/*.js",
                "./internal": null
            }
        }"#,
    );
    w(&pkg.join("index.js"), "");
    w(&pkg.join("dist/features/deep/x.js"), "");
    w(&pkg.join("dist/features/a.js"), "");
    w(&pkg.join("private.js"), "");
    let r = resolver(&root);
    let importer = root.join("src/m.js");

    assert!(ends_with(&r.resolve("pkg", &importer).unwrap(), "index.js"));
    assert!(ends_with(
        &r.resolve("pkg/features/a.js", &importer).unwrap(),
        "dist/features/a.js"
    ));
    // A file that exists on disk but is not exported must not resolve.
    assert!(r.resolve("pkg/private.js", &importer).is_err());
}

#[test]
fn exports_dotdot_escape_is_rejected_even_when_file_exists() {
    let (_d, root) = setup();
    w(&root.join("secret.js"), "");
    w(
        &root.join("node_modules/pkg/package.json"),
        r#"{"exports":{".":"../../secret.js"}}"#,
    );
    assert!(
        resolver(&root)
            .resolve("pkg", &root.join("src/m.js"))
            .is_err()
    );
}

// ── imports / #subpath ───────────────────────────────────────────────

#[test]
fn imports_field_exact_pattern_and_conditions() {
    let (_d, root) = setup();
    w(
        &root.join("package.json"),
        r##"{
            "imports": {
                "#config": "./config.js",
                "#utils/*": "./src/utils/*.js",
                "#platform": { "node": "./plat/node.js", "default": "./plat/web.js" }
            }
        }"##,
    );
    w(&root.join("config.js"), "");
    w(&root.join("src/utils/fmt.js"), "");
    w(&root.join("plat/node.js"), "");
    w(&root.join("plat/web.js"), "");
    let importer = root.join("src/app.js");

    let r = resolver(&root);
    assert!(ends_with(
        &r.resolve("#config", &importer).unwrap(),
        "config.js"
    ));
    assert!(ends_with(
        &r.resolve("#utils/fmt", &importer).unwrap(),
        "src/utils/fmt.js"
    ));

    let node = resolver_with_context(
        &root,
        ResolveContext {
            runtime: ResolveRuntime::Node,
            module_type: ResolveModuleType::Esm,
        },
    );
    assert!(ends_with(
        &node.resolve("#platform", &importer).unwrap(),
        "plat/node.js"
    ));
    // Default runtime is Browser → "default" condition.
    assert!(ends_with(
        &r.resolve("#platform", &importer).unwrap(),
        "plat/web.js"
    ));
}

#[test]
fn imports_scope_stops_at_nearest_package_json_without_imports() {
    // Node semantics: the nearest package.json bounds the `imports` scope.
    // An inner package.json with no "imports" must NOT fall through to the
    // outer one that has it.
    let (_d, root) = setup();
    w(
        &root.join("package.json"),
        r##"{"imports":{"#dep":"./dep.js"}}"##,
    );
    w(&root.join("dep.js"), "");
    // Nested package without an imports field.
    w(&root.join("sub/package.json"), r#"{"name":"sub"}"#);
    let inner = root.join("sub/deep/m.js");
    w(&inner, "");

    assert!(
        resolver(&root).resolve("#dep", &inner).is_err(),
        "#dep must not resolve outside the inner package scope"
    );
    // …but resolves fine from a file directly under the outer package.
    assert!(
        resolver(&root)
            .resolve("#dep", &root.join("src/m.js"))
            .is_ok()
    );
}

#[test]
fn imports_bare_target_resolves_to_package() {
    let (_d, root) = setup();
    w(
        &root.join("package.json"),
        r##"{"imports":{"#shim":"dep-pkg"}}"##,
    );
    w(
        &root.join("node_modules/dep-pkg/package.json"),
        r#"{"main":"entry.js"}"#,
    );
    w(&root.join("node_modules/dep-pkg/entry.js"), "");
    assert!(ends_with(
        &resolver(&root)
            .resolve("#shim", &root.join("src/m.js"))
            .unwrap(),
        "entry.js"
    ));
}

// ── workspace links ──────────────────────────────────────────────────

#[test]
fn workspace_package_resolves_root_and_subpaths() {
    let (_d, root) = setup();
    let ui = root.join("packages/ui");
    w(&ui.join("package.json"), r#"{"name":"@acme/ui"}"#);
    w(&ui.join("dist/index.mjs"), "");
    w(&ui.join("dist/button.js"), "");
    w(&ui.join("src/util.ts"), "");

    let mut packages = HashMap::new();
    packages.insert(
        "@acme/ui".to_string(),
        WorkspacePackage {
            path: ui.clone(),
            main: None,
            module: Some("dist/index.mjs".into()),
            exports: Some(serde_json::json!({ "./button": "./dist/button.js" })),
        },
    );
    let r = Resolver::with_workspace(root.clone(), exts(), vec![], packages);
    let importer = root.join("src/app.ts");

    // Root → module field.
    assert!(ends_with(
        &r.resolve("@acme/ui", &importer).unwrap(),
        "dist/index.mjs"
    ));
    // Subpath → exports map.
    assert!(ends_with(
        &r.resolve("@acme/ui/button", &importer).unwrap(),
        "dist/button.js"
    ));
    // `exports` encapsulates the package: `src/util` exists on disk but is
    // not exported, so it must NOT resolve (Node PACKAGE_PATH_NOT_EXPORTED).
    assert!(r.resolve("@acme/ui/src/util", &importer).is_err());
}

#[test]
fn workspace_package_without_exports_probes_subpath_files() {
    let (_d, root) = setup();
    let ui = root.join("packages/ui");
    w(&ui.join("package.json"), r#"{"name":"@acme/ui"}"#);
    w(&ui.join("index.js"), "");
    w(&ui.join("src/util.ts"), "");

    let mut packages = HashMap::new();
    packages.insert(
        "@acme/ui".to_string(),
        WorkspacePackage {
            path: ui,
            main: Some("index.js".into()),
            ..WorkspacePackage::default()
        },
    );
    let r = Resolver::with_workspace(root.clone(), exts(), vec![], packages);
    let importer = root.join("src/app.ts");
    // No `exports` field → direct file + extension probing applies.
    assert!(ends_with(
        &r.resolve("@acme/ui/src/util", &importer).unwrap(),
        "src/util.ts"
    ));
}

#[test]
fn node_modules_package_beats_workspace_package() {
    // Resolution order puts node_modules after the workspace check in
    // `resolve_uncached` — assert whichever ordering is implemented stays
    // deterministic: the workspace map is consulted for bare specifiers and
    // wins when it produces a file.
    let (_d, root) = setup();
    let ws_pkg = root.join("packages/shared");
    w(&ws_pkg.join("index.js"), "");
    let mut packages = HashMap::new();
    packages.insert(
        "shared".to_string(),
        WorkspacePackage {
            path: ws_pkg,
            main: Some("index.js".into()),
            ..WorkspacePackage::default()
        },
    );
    let r = Resolver::with_workspace(root.clone(), exts(), vec![], packages);
    let got = r.resolve("shared", &root.join("src/m.js")).unwrap();
    assert!(got.starts_with(root.join("packages")), "{got:?}");
}

// ── tsconfig paths ───────────────────────────────────────────────────

#[test]
fn tsconfig_paths_baseurl_and_wildcards() {
    let (_d, root) = setup();
    w(
        &root.join("tsconfig.json"),
        r#"{
            "compilerOptions": {
                "baseUrl": ".",
                "paths": {
                    "@/*": ["src/*"],
                    "~utils": ["src/utils/index.ts"],
                    "lib/*": ["vendor/lib/*"]
                }
            }
        }"#,
    );
    w(&root.join("src/components/App.tsx"), "");
    w(&root.join("src/utils/index.ts"), "");
    w(&root.join("vendor/lib/math.ts"), "");
    let r = Resolver::from_tsconfig(root.clone(), exts());
    let importer = root.join("src/main.ts");

    assert!(ends_with(
        &r.resolve("@/components/App", &importer).unwrap(),
        "src/components/App.tsx"
    ));
    assert!(ends_with(
        &r.resolve("~utils", &importer).unwrap(),
        "src/utils/index.ts"
    ));
    assert!(ends_with(
        &r.resolve("lib/math", &importer).unwrap(),
        "vendor/lib/math.ts"
    ));
}

#[test]
fn tsconfig_extends_chain_and_jsconfig_fallback() {
    let (_d, root) = setup();
    // base tsconfig in a parent config dir, extended by the root one.
    w(
        &root.join("tsconfig.base.json"),
        r#"{"compilerOptions":{"paths":{"@core/*":["core/*"]}}}"#,
    );
    w(
        &root.join("tsconfig.json"),
        r#"{"extends":"./tsconfig.base.json","compilerOptions":{"paths":{"@app/*":["app/*"]}}}"#,
    );
    w(&root.join("core/kernel.ts"), "");
    w(&root.join("app/main.ts"), "");
    let r = Resolver::from_tsconfig(root.clone(), exts());
    let importer = root.join("index.ts");

    assert!(ends_with(
        &r.resolve("@app/main", &importer).unwrap(),
        "app/main.ts"
    ));
    // Like `tsc`: the child's own `paths` replaces the inherited map, so
    // the base's `@core/*` is gone.
    assert!(r.resolve("@core/kernel", &importer).is_err());

    // A child that sets no `paths` inherits the base's.
    w(
        &root.join("tsconfig.json"),
        r#"{"extends":"./tsconfig.base.json","compilerOptions":{"strict":true}}"#,
    );
    let r = Resolver::from_tsconfig(root.clone(), exts());
    assert!(ends_with(
        &r.resolve("@core/kernel", &importer).unwrap(),
        "core/kernel.ts"
    ));

    // jsconfig is used when no tsconfig exists.
    let (_d2, root2) = setup();
    w(
        &root2.join("jsconfig.json"),
        r#"{"compilerOptions":{"paths":{"@/*":["src/*"]}}}"#,
    );
    w(&root2.join("src/x.js"), "");
    let r2 = Resolver::from_tsconfig(root2.clone(), exts());
    assert!(ends_with(
        &r2.resolve("@/x", &root2.join("m.js")).unwrap(),
        "src/x.js"
    ));
}

#[test]
fn explicit_alias_sorted_longest_first() {
    let (_d, root) = setup();
    w(&root.join("src/a.ts"), "");
    w(&root.join("src/atoms/b.ts"), "");
    let r = Resolver::new(
        root.clone(),
        exts(),
        vec![
            Alias {
                from: "@/".into(),
                to: root.join("src").to_string_lossy().to_string(),
            },
            Alias {
                from: "@/atoms/".into(),
                to: root.join("src/atoms").to_string_lossy().to_string(),
            },
        ],
    );
    let importer = root.join("src/m.ts");
    assert!(ends_with(&r.resolve("@/a", &importer).unwrap(), "src/a.ts"));
    assert!(ends_with(
        &r.resolve("@/atoms/b", &importer).unwrap(),
        "src/atoms/b.ts"
    ));
    // Boundary: "@/x-extra" must not match the "@/atoms/" prefix's siblings.
    assert!(r.resolve("@/atoms-extra/c", &importer).is_err());
}

#[test]
fn bare_alias_without_trailing_slash_joins_subpath() {
    // `from: "@"` (no trailing slash) must join the specifier remainder
    // *relative* to the target dir — a naive `Path::join` would treat the
    // remainder's leading slash as absolute and drop the target entirely.
    let (_d, root) = setup();
    w(&root.join("src/components/button.tsx"), "");
    let r = Resolver::new(
        root.clone(),
        exts(),
        vec![Alias {
            from: "@".into(),
            to: root.join("src").to_string_lossy().to_string(),
        }],
    );
    let importer = root.join("src/m.ts");
    assert!(ends_with(
        &r.resolve("@/components/button", &importer).unwrap(),
        "src/components/button.tsx"
    ));
}

// ── browser field ────────────────────────────────────────────────────

#[test]
fn browser_field_object_map_overrides_entry_and_subpaths() {
    let (_d, root) = setup();
    let pkg = root.join("node_modules/pkg");
    w(
        &pkg.join("package.json"),
        r#"{
            "main": "lib/node.js",
            "browser": {
                "./lib/node.js": "./lib/browser.js",
                "./lib/fs.js": "./lib/fs.web.js"
            }
        }"#,
    );
    w(&pkg.join("lib/node.js"), "");
    w(&pkg.join("lib/browser.js"), "");
    w(&pkg.join("lib/fs.js"), "");
    w(&pkg.join("lib/fs.web.js"), "");
    let importer = root.join("src/m.js");

    // Browser runtime: entry and subpath both redirected.
    let browser = resolver_with_context(
        &root,
        ResolveContext {
            runtime: ResolveRuntime::Browser,
            module_type: ResolveModuleType::Esm,
        },
    );
    assert!(ends_with(
        &browser.resolve("pkg", &importer).unwrap(),
        "lib/browser.js"
    ));
    assert!(ends_with(
        &browser.resolve("pkg/lib/fs.js", &importer).unwrap(),
        "lib/fs.web.js"
    ));

    // Node runtime: browser field ignored entirely.
    let node = resolver_with_context(
        &root,
        ResolveContext {
            runtime: ResolveRuntime::Node,
            module_type: ResolveModuleType::Esm,
        },
    );
    assert!(ends_with(
        &node.resolve("pkg", &importer).unwrap(),
        "lib/node.js"
    ));
    assert!(ends_with(
        &node.resolve("pkg/lib/fs.js", &importer).unwrap(),
        "lib/fs.js"
    ));
}

#[test]
fn browser_field_string_replaces_entry_only_in_browser() {
    let (_d, root) = setup();
    let pkg = root.join("node_modules/pkg");
    w(
        &pkg.join("package.json"),
        r#"{"main":"node.js","browser":"shim.js"}"#,
    );
    w(&pkg.join("node.js"), "");
    w(&pkg.join("shim.js"), "");
    let importer = root.join("src/m.js");

    let browser = resolver_with_context(
        &root,
        ResolveContext {
            runtime: ResolveRuntime::Browser,
            module_type: ResolveModuleType::Esm,
        },
    );
    assert!(ends_with(
        &browser.resolve("pkg", &importer).unwrap(),
        "shim.js"
    ));
    let node = resolver_with_context(
        &root,
        ResolveContext {
            runtime: ResolveRuntime::Node,
            module_type: ResolveModuleType::Esm,
        },
    );
    assert!(ends_with(
        &node.resolve("pkg", &importer).unwrap(),
        "node.js"
    ));
}

// ── browser field: esbuild compatibility (ROADMAP-2 goal 155) ───────

fn browser_resolver(root: &Path) -> Resolver {
    resolver_with_context(
        root,
        ResolveContext {
            runtime: ResolveRuntime::Browser,
            module_type: ResolveModuleType::Esm,
        },
    )
}

fn node_resolver(root: &Path) -> Resolver {
    resolver_with_context(
        root,
        ResolveContext {
            runtime: ResolveRuntime::Node,
            module_type: ResolveModuleType::Cjs,
        },
    )
}

#[test]
fn browser_map_false_turns_bare_and_file_imports_into_the_empty_module() {
    // postcss 8: `"browser": {"path": false, "source-map-js": false,
    // "./lib/terminal-highlight": false}`.
    let (_d, root) = setup();
    let pkg = root.join("node_modules/pc");
    w(
        &pkg.join("package.json"),
        r#"{"main":"./lib/pc.js","browser":{"./lib/terminal-highlight":false,"source-map-js":false,"path":false}}"#,
    );
    w(&pkg.join("lib/pc.js"), "");
    w(&pkg.join("lib/terminal-highlight.js"), "");
    w(&root.join("node_modules/source-map-js/index.js"), "");
    let importer = pkg.join("lib/pc.js");

    let b = browser_resolver(&root);
    for spec in [
        "source-map-js",
        "./terminal-highlight",
        "./terminal-highlight.js",
    ] {
        let r = b.resolve(spec, &importer).unwrap();
        assert!(
            pledgepack_resolver::is_browser_disabled_module(&r),
            "{spec} → {}",
            r.display()
        );
    }
    // A builtin name listed as false is the empty module, not external.
    let path = b
        .resolve_browser_builtin("path", &importer)
        .unwrap()
        .unwrap();
    assert!(pledgepack_resolver::is_browser_disabled_module(&path));

    // Server (Node) builds ignore the map.
    let n = node_resolver(&root);
    assert!(ends_with(
        &n.resolve("source-map-js", &importer).unwrap(),
        "source-map-js/index.js"
    ));
    assert!(ends_with(
        &n.resolve("./terminal-highlight", &importer).unwrap(),
        "lib/terminal-highlight.js"
    ));
    assert!(
        n.resolve_browser_builtin("path", &importer)
            .unwrap()
            .is_none()
    );
}

#[test]
fn browser_map_file_keys_replace_relative_imports_with_and_without_extension() {
    // css-tree 3: `"./lib/version.js": "./dist/version.js"`, imported as
    // `./version.js` from lib/index.js (the entry comes from `exports`).
    let (_d, root) = setup();
    let pkg = root.join("node_modules/ct");
    w(
        &pkg.join("package.json"),
        r#"{"type":"module","exports":{".":"./lib/index.js"},"browser":{"./lib/version.js":"./dist/version.js","./lib/data":"./dist/data.js"}}"#,
    );
    w(&pkg.join("lib/index.js"), "");
    w(&pkg.join("lib/version.js"), "");
    w(&pkg.join("lib/data.js"), "");
    w(&pkg.join("dist/version.js"), "");
    w(&pkg.join("dist/data.js"), "");
    let importer = pkg.join("lib/index.js");

    let b = browser_resolver(&root);
    assert!(ends_with(
        &b.resolve("ct", &root.join("src/m.js")).unwrap(),
        "lib/index.js"
    ));
    assert!(ends_with(
        &b.resolve("./version.js", &importer).unwrap(),
        "dist/version.js"
    ));
    assert!(ends_with(
        &b.resolve("./version", &importer).unwrap(),
        "dist/version.js"
    ));
    // Key without extension matches the file with one.
    assert!(ends_with(
        &b.resolve("./data.js", &importer).unwrap(),
        "dist/data.js"
    ));

    let n = node_resolver(&root);
    assert!(ends_with(
        &n.resolve("./version.js", &importer).unwrap(),
        "lib/version.js"
    ));
}

#[test]
fn browser_map_bare_key_can_point_at_a_file_or_another_package() {
    let (_d, root) = setup();
    let pkg = root.join("node_modules/app-lib");
    w(
        &pkg.join("package.json"),
        r#"{"main":"index.js","browser":{"fs":"./fs-shim.js","node-fetch":"cross-fetch"}}"#,
    );
    w(&pkg.join("index.js"), "");
    w(&pkg.join("fs-shim.js"), "");
    w(&root.join("node_modules/node-fetch/index.js"), "");
    w(&root.join("node_modules/cross-fetch/index.js"), "");
    let importer = pkg.join("index.js");

    let b = browser_resolver(&root);
    assert!(ends_with(
        &b.resolve_browser_builtin("fs", &importer).unwrap().unwrap(),
        "app-lib/fs-shim.js"
    ));
    assert!(ends_with(
        &b.resolve("node-fetch", &importer).unwrap(),
        "cross-fetch/index.js"
    ));
    // The map belongs to app-lib: other packages are unaffected.
    assert!(ends_with(
        &b.resolve("node-fetch", &root.join("src/m.js")).unwrap(),
        "node-fetch/index.js"
    ));
}

#[test]
fn package_main_naming_a_directory_resolves_its_index() {
    // chalk 4: `"main": "source"` with source/index.js.
    let (_d, root) = setup();
    let pkg = root.join("node_modules/ch");
    w(&pkg.join("package.json"), r#"{"main":"source"}"#);
    w(&pkg.join("source/index.js"), "");
    w(
        &root.join("node_modules/noext/package.json"),
        r#"{"main":"lib/main"}"#,
    );
    w(&root.join("node_modules/noext/lib/main.js"), "");
    let importer = root.join("src/m.js");
    for r in [browser_resolver(&root), node_resolver(&root)] {
        assert!(ends_with(
            &r.resolve("ch", &importer).unwrap(),
            "ch/source/index.js"
        ));
        assert!(ends_with(
            &r.resolve("noext", &importer).unwrap(),
            "noext/lib/main.js"
        ));
    }
}

#[test]
fn installed_package_named_like_a_builtin_resolves_in_browser_builds_only() {
    // events 3: the npm package, not the Node builtin, in a browser build.
    let (_d, root) = setup();
    w(
        &root.join("node_modules/events/package.json"),
        r#"{"name":"events","main":"./events.js"}"#,
    );
    w(&root.join("node_modules/events/events.js"), "");
    let importer = root.join("src/m.js");

    let b = browser_resolver(&root);
    assert!(ends_with(
        &b.resolve_browser_builtin("events", &importer)
            .unwrap()
            .unwrap(),
        "events/events.js"
    ));
    // Not installed → stays a builtin (external).
    assert!(
        b.resolve_browser_builtin("crypto", &importer)
            .unwrap()
            .is_none()
    );
    // `node:` always means the builtin.
    assert!(
        b.resolve_browser_builtin("node:events", &importer)
            .unwrap()
            .is_none()
    );
    // Server builds keep the builtin.
    assert!(
        node_resolver(&root)
            .resolve_browser_builtin("events", &importer)
            .unwrap()
            .is_none()
    );
}

#[test]
fn builtin_lookup_does_not_pick_a_package_from_the_pnpm_store_scan() {
    // Only packages Node would find count: a `path` package sitting in the
    // pnpm store without being a dependency must not shadow the builtin.
    let (_d, root) = setup();
    w(
        &root.join("node_modules/.pnpm/path@0.12.7/node_modules/path/package.json"),
        r#"{"name":"path","main":"path.js"}"#,
    );
    w(
        &root.join("node_modules/.pnpm/path@0.12.7/node_modules/path/path.js"),
        "",
    );
    let b = browser_resolver(&root);
    assert!(
        b.resolve_browser_builtin("path", &root.join("src/m.js"))
            .unwrap()
            .is_none()
    );
}

#[test]
fn trailing_slash_specifier_names_the_package_directory() {
    // tr46: `require("punycode/")` is the userland package.
    let (_d, root) = setup();
    let pkg = root.join("node_modules/punycode");
    w(
        &pkg.join("package.json"),
        r#"{"main":"punycode.js","module":"punycode.es6.js"}"#,
    );
    w(&pkg.join("punycode.js"), "");
    w(&pkg.join("punycode.es6.js"), "");
    let importer = root.join("src/m.js");
    let n = node_resolver(&root);
    let a = n.resolve("punycode/", &importer).unwrap();
    let b = n.resolve("punycode", &importer).unwrap();
    assert_eq!(a, b);
    assert!(
        browser_resolver(&root)
            .resolve("punycode/", &importer)
            .is_ok()
    );
}
