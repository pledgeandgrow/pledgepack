//! ROADMAP-2 goals 120 and 128: syntax lowering for older browsers and
//! Node versions, checked on the real CLI's output.
//!
//! Each build's emitted chunks are parsed and must use no syntax the target
//! lacks (`pledgepack_core::syntax_level`, oxc's compatibility table), then
//! run under Node to show lowering kept the behaviour. Running the output
//! inside the oldest engines themselves is the CI job's part; these tests
//! use whatever `node` is on PATH and skip the run step without one.
//!
//! The floor is ES2015: oxc lowers ES2016+ syntax only, so a target that
//! lacks ES2015 itself (classes, arrows, template literals) is not reached.

use std::path::Path;
use std::process::{Command, Stdio};

fn write(root: &Path, rel: &str, body: &str) {
    let p = root.join(rel);
    std::fs::create_dir_all(p.parent().unwrap()).unwrap();
    std::fs::write(p, body).unwrap();
}

fn build(dir: &Path) {
    let out = Command::new(env!("CARGO_BIN_EXE_pledge"))
        .current_dir(dir)
        .args(["build", "--framework", "none", "-o", "out"])
        .stdin(Stdio::null())
        .output()
        .expect("spawn pledge");
    assert!(
        out.status.success(),
        "build failed:\n{}{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
}

/// The emitted JS chunks, non-entry chunks first (the order a page loads
/// them in).
fn chunks(dir: &Path) -> Vec<std::path::PathBuf> {
    let mut v: Vec<_> = std::fs::read_dir(dir.join("out"))
        .unwrap()
        .map(|e| e.unwrap().path())
        .filter(|p| {
            let n = p.file_name().unwrap().to_string_lossy().to_string();
            n.ends_with(".js") && !n.starts_with("__pp_manifest")
        })
        .collect();
    v.sort_by_key(|p| {
        p.file_name()
            .unwrap()
            .to_string_lossy()
            .starts_with("entry")
    });
    v
}

/// Syntax in the build's chunks that `target` lacks, as `file: features`.
fn unsupported(dir: &Path, target: &str) -> Vec<String> {
    let targets = pledgepack_core::syntax_level::parse_targets(target).unwrap();
    chunks(dir)
        .iter()
        .filter_map(|p| {
            let code = std::fs::read_to_string(p).unwrap();
            let found = pledgepack_core::syntax_level::unsupported_syntax(&code, &targets)
                .unwrap_or_else(|e| panic!("{}: {e}", p.display()));
            (!found.is_empty()).then(|| format!("{}: {found:?}", p.display()))
        })
        .collect()
}

/// Run the chunks in one Node VM context and return what they logged, or
/// `None` without Node.
fn run(dir: &Path) -> Option<String> {
    let ok = Command::new("node")
        .arg("--version")
        .output()
        .is_ok_and(|o| o.status.success());
    if !ok {
        return None;
    }
    let script = "const fs=require('fs'),vm=require('vm');const out=[];\
        const ctx=vm.createContext({console:{log:(...a)=>out.push(a.map(String).join(' '))}});\
        for(const f of process.argv.slice(1))vm.runInContext(fs.readFileSync(f,'utf8'),ctx,{filename:f});\
        process.on('exit',()=>process.stdout.write(out.join('\\n')));";
    let o = Command::new("node")
        .arg("-e")
        .arg(script)
        .args(chunks(dir))
        .output()
        .unwrap();
    assert!(
        o.status.success(),
        "output threw:\n{}",
        String::from_utf8_lossy(&o.stderr)
    );
    Some(String::from_utf8_lossy(&o.stdout).into_owned())
}

/// Source using syntax from ES2016 to ES2022, in the app and in a package.
fn modern_app(dir: &Path, config: &str) {
    write(dir, "pledge.json", config);
    write(
        dir,
        "src/index.js",
        "import { pick } from 'modpkg';\n\
         class A { x = 1; #y = 2; static s = 3; static { A.ready = true; } get y() { return this.#y; } }\n\
         const o = { a: { b: null } };\n\
         let z = null; z ??= 5;\n\
         async function g() { for await (const q of [1]) { return q ** 2; } }\n\
         const { a, ...rest } = { a: 1, b: 2 };\n\
         g().then((r) => console.log(new A().y, A.ready, o.a?.b ?? 'dflt', z, pick({}), r, a, rest.b, { ...o }.a.b));\n",
    );
    write(
        dir,
        "node_modules/modpkg/package.json",
        r#"{ "name": "modpkg", "main": "index.js" }"#,
    );
    write(
        dir,
        "node_modules/modpkg/index.js",
        "export const pick = (o) => o?.k ?? 'pkg';\n",
    );
}

const EXPECTED: &str = "2 true dflt 5 pkg 1 1 2 null";

#[test]
fn es2015_target_output_has_no_newer_syntax_and_runs() {
    let t = tempfile::tempdir().unwrap();
    modern_app(
        t.path(),
        r#"{ "entry": ["src/index.js"], "build": { "target": "es2015" } }"#,
    );
    build(t.path());
    let bad = unsupported(t.path(), "es2015");
    assert!(
        bad.is_empty(),
        "syntax newer than es2015 in the output:\n{}",
        bad.join("\n")
    );
    if let Some(out) = run(t.path()) {
        assert_eq!(out, EXPECTED);
    }
}

#[test]
fn project_browserslist_lowers_without_a_build_target() {
    let t = tempfile::tempdir().unwrap();
    modern_app(t.path(), r#"{ "entry": ["src/index.js"] }"#);
    write(t.path(), ".browserslistrc", "chrome 64\n");
    build(t.path());
    let bad = unsupported(t.path(), "chrome64");
    assert!(
        bad.is_empty(),
        "syntax Chrome 64 lacks in the output:\n{}",
        bad.join("\n")
    );
    if let Some(out) = run(t.path()) {
        assert_eq!(out, EXPECTED);
    }
}

/// A changed target must re-transform: the transform caches used to key on
/// the platform only, so the previous target's output came back.
#[test]
fn changing_the_target_rebuilds_instead_of_reusing_cached_output() {
    let t = tempfile::tempdir().unwrap();
    let cfg = |target: &str| {
        format!(r#"{{ "entry": ["src/index.js"], "build": {{ "target": "{target}" }} }}"#)
    };
    modern_app(t.path(), &cfg("esnext"));
    build(t.path());
    assert!(
        !unsupported(t.path(), "es2015").is_empty(),
        "esnext output was lowered"
    );
    write(t.path(), "pledge.json", &cfg("es2015"));
    std::fs::remove_dir_all(t.path().join("out")).unwrap();
    build(t.path());
    let bad = unsupported(t.path(), "es2015");
    assert!(
        bad.is_empty(),
        "stale esnext output after switching to es2015:\n{}",
        bad.join("\n")
    );
}

fn node_app(dir: &Path, engines: &str) {
    write(
        dir,
        "pledge.json",
        r#"{ "entry": ["src/index.js"], "target": "node" }"#,
    );
    write(
        dir,
        "package.json",
        &format!(r#"{{ "name": "n", "engines": {{ "node": "{engines}" }} }}"#),
    );
    write(
        dir,
        "src/index.js",
        "class K { static #n = 1; static { K.ready = true; } static n() { return K.#n; } }\n\
         let z = null; z ??= 7;\n\
         console.log(K.ready, K.n(), z);\n",
    );
}

#[test]
fn node_build_lowers_to_the_oldest_engines_node_version() {
    let t = tempfile::tempdir().unwrap();
    node_app(t.path(), ">=14");
    build(t.path());
    let bad = unsupported(t.path(), "node14");
    assert!(
        bad.is_empty(),
        "syntax Node 14 lacks in the output:\n{}",
        bad.join("\n")
    );
    if let Some(out) = run(t.path()) {
        assert_eq!(out, "true 1 7");
    }

    // A newer floor keeps the syntax it has (and is a different cache entry).
    node_app(t.path(), ">=22");
    std::fs::remove_dir_all(t.path().join("out")).unwrap();
    build(t.path());
    assert!(
        !unsupported(t.path(), "node14").is_empty(),
        "engines.node >=22 output was still lowered for Node 14"
    );
}
