//! Reproducibility of a *real-shaped* app (ROADMAP goal 38, CONTRACT §7).
//!
//! The contract fixture passed while scaffolded PledgeStack apps did not:
//! the out dir is `.pledge/` (where build history used to be written), the
//! vendor chunk has many modules (its order came from HashSet iteration),
//! aliases come from a HashMap (changing the config hash), and React's
//! `index.js` requires both its production and development builds behind a
//! `NODE_ENV` check. A cold build, a warm-cache rebuild and a build in
//! another directory must all be byte-identical.

use std::path::Path;
use std::process::{Command, Output, Stdio};

fn write(root: &Path, rel: &str, body: &str) {
    let p = root.join(rel);
    std::fs::create_dir_all(p.parent().unwrap()).unwrap();
    std::fs::write(p, body).unwrap();
}

fn pledge(dir: &Path, args: &[&str]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_pledge"))
        .current_dir(dir)
        .args(args)
        .env_remove("PLEDGE_DIST_SIGN_KEY")
        .env("NO_COLOR", "1")
        .stdin(Stdio::null())
        .output()
        .expect("spawn pledge")
}

/// `(transformed, reused)` from the build summary line
/// `Built N modules (M cached) in Xms`.
fn module_counts(out: &str) -> (usize, usize) {
    let line = out
        .lines()
        .find(|l| l.contains("Built ") && l.contains(" cached)"))
        .unwrap_or_else(|| panic!("no build summary in:\n{out}"));
    // After "Built ": the line may start with ANSI colour codes.
    let line = &line[line.find("Built ").unwrap()..];
    let nums: Vec<usize> = line
        .split(|c: char| !c.is_ascii_digit())
        .filter_map(|n| n.parse().ok())
        .collect();
    (nums[0], nums[1])
}

fn text(o: &Output) -> String {
    format!(
        "{}{}",
        String::from_utf8_lossy(&o.stdout),
        String::from_utf8_lossy(&o.stderr)
    )
}

fn real_app(dir: &Path) {
    write(
        dir,
        "pledge.json",
        r#"{
  "entry": ["app/entry.client.tsx"],
  "outDir": ".pledge",
  "resolve": { "alias": {
    "@/app": "./app", "@/lib": "./lib", "@/components": "./components",
    "@/styles": "./styles", "@/utils": "./utils"
  } }
}"#,
    );
    for d in ["components", "styles", "utils"] {
        write(dir, &format!("{d}/.keep"), "");
    }
    let mut imports = String::from("import { createElement } from 'fake-react';\n");
    let mut uses = String::from("createElement('div');\n");
    for i in 0..12 {
        let pkg = format!("pkg-{i:02}");
        write(
            dir,
            &format!("node_modules/{pkg}/package.json"),
            &format!(r#"{{ "name": "{pkg}", "version": "1.0.0", "main": "index.js" }}"#),
        );
        write(
            dir,
            &format!("node_modules/{pkg}/index.js"),
            &format!(
                "\"use strict\";\nvar someLongTopLevelName{i} = {i};\n\
                 exports.value{i} = function () {{ return someLongTopLevelName{i}; }};\n"
            ),
        );
        imports.push_str(&format!("import {{ value{i} }} from '{pkg}';\n"));
        uses.push_str(&format!("console.log(value{i}());\n"));
    }
    write(
        dir,
        "node_modules/fake-react/package.json",
        r#"{ "name": "fake-react", "version": "1.0.0", "main": "index.js" }"#,
    );
    write(
        dir,
        "node_modules/fake-react/index.js",
        "'use strict';\nif (process.env.NODE_ENV === 'production') {\n  \
         module.exports = require('./cjs/fake-react.production.js');\n} else {\n  \
         module.exports = require('./cjs/fake-react.development.js');\n}\n",
    );
    write(
        dir,
        "node_modules/fake-react/cjs/fake-react.production.js",
        "'use strict';\nvar REACT_ELEMENT_TYPE_LONG = Symbol.for('el');\n\
         exports.createElement = function (t) { return { $$typeof: REACT_ELEMENT_TYPE_LONG, t: t }; };\n",
    );
    write(
        dir,
        "node_modules/fake-react/cjs/fake-react.development.js",
        "'use strict';\nconsole.warn('DEVELOPMENT BUILD MARKER');\n\
         exports.createElement = function (t) { return { t: t }; };\n",
    );
    write(
        dir,
        "app/entry.client.tsx",
        &format!("import {{ hello }} from '@/lib/hello';\n{imports}{uses}console.log(hello());\n"),
    );
    write(dir, "lib/hello.ts", "export const hello = () => 'hi';\n");
}

fn read_tree(root: &Path) -> Vec<(String, Vec<u8>)> {
    let mut out = Vec::new();
    let mut stack = vec![root.to_path_buf()];
    while let Some(d) = stack.pop() {
        for e in std::fs::read_dir(&d).unwrap().flatten() {
            let p = e.path();
            if p.is_dir() {
                stack.push(p);
            } else {
                let rel = p
                    .strip_prefix(root)
                    .unwrap()
                    .to_string_lossy()
                    .replace('\\', "/");
                out.push((rel, std::fs::read(&p).unwrap()));
            }
        }
    }
    out.sort();
    out
}

#[test]
fn cold_warm_and_relocated_builds_of_a_real_shaped_app_are_identical() {
    let a = tempfile::tempdir().unwrap();
    let b = tempfile::tempdir().unwrap();
    real_app(a.path());
    real_app(b.path());

    // (tree, modules transformed, modules reused, wall time)
    let build = |d: &Path| {
        let t0 = std::time::Instant::now();
        let out = pledge(d, &["--framework", "pledgestack", "build", "--force"]);
        let took = t0.elapsed();
        assert!(out.status.success(), "{}", text(&out));
        let (built, cached) = module_counts(&text(&out));
        (read_tree(&d.join(".pledge")), built, cached, took)
    };
    let (cold, cold_built, _, cold_time) = build(a.path());
    let (warm, warm_built, warm_cached, warm_time) = build(a.path());
    let (moved, ..) = build(b.path());

    // ROADMAP-2 goal 145: the warm build is incremental — every module
    // comes from the cache, none is transformed again — and (below) its
    // output is byte-identical to the cold build.
    eprintln!(
        "real-shaped app: cold {cold_time:?} ({cold_built} modules transformed), \
         warm {warm_time:?} ({warm_built} transformed, {warm_cached} reused)"
    );
    assert!(
        cold_built >= 15,
        "cold build transformed only {cold_built} modules"
    );
    assert_eq!(warm_built, 0, "warm build re-transformed modules");
    assert!(
        warm_cached >= cold_built,
        "warm build reused {warm_cached} of {cold_built}"
    );

    // Local telemetry never lands in the deployable output.
    assert!(
        !cold.iter().any(|(p, _)| p.ends_with("history.json")),
        "history.json written into the out dir"
    );

    let names = |t: &[(String, Vec<u8>)]| t.iter().map(|(p, _)| p.clone()).collect::<Vec<_>>();
    assert_eq!(names(&cold), names(&warm), "cold vs warm file set");
    assert_eq!(names(&cold), names(&moved), "relocated file set");
    for ((p, x), (_, y)) in cold.iter().zip(&warm) {
        assert!(x == y, "{p} differs between a cold and a warm-cache build");
    }
    for ((p, x), (_, y)) in cold.iter().zip(&moved) {
        assert!(x == y, "{p} differs between builds in two directories");
    }

    let js: String = cold
        .iter()
        .filter(|(p, _)| p.ends_with(".js"))
        .map(|(_, b)| String::from_utf8_lossy(b).into_owned())
        .collect();
    // The NODE_ENV-dead development build is not bundled.
    assert!(
        !js.contains("DEVELOPMENT BUILD MARKER"),
        "dev build bundled"
    );
    assert!(
        !js.contains("fake-react.development.js"),
        "dev module registered"
    );
    assert!(
        js.contains("fake-react.production.js"),
        "prod module missing"
    );
    // Prebuilt CommonJS top-level names are mangled.
    assert!(
        !js.contains("REACT_ELEMENT_TYPE_LONG"),
        "vendor not mangled"
    );
    assert!(!js.contains("someLongTopLevelName"), "vendor not mangled");
}

/// ROADMAP-2 goal 118: the same real-shaped app built through CONTRACT-V3
/// (policy v2 with client entries and `server.entries`) is byte-identical —
/// client chunks, server bundles, server source maps and the manifest —
/// across a cold build, a warm-cache rebuild and a build in another
/// directory.
#[test]
fn v3_client_and_server_output_of_a_real_shaped_app_is_identical() {
    let setup = |d: &Path| {
        real_app(d);
        write(
            d,
            "app/page.tsx",
            "import { createElement } from 'fake-react';\nimport { value3 } from 'pkg-03';\nimport { hello } from '@/lib/hello';\nexport default function Home() { return createElement('main') && hello() + value3(); }\n",
        );
        write(
            d,
            "app/api/hello/route.ts",
            "import { value7 } from 'pkg-07';\nexport function GET() { return new Response(String(value7())); }\n",
        );
        write(
            d,
            ".pledge/build-policy.json",
            r#"{
  "schema_version": 2,
  "mode": "strict",
  "framework": "pledgestack",
  "entries": [
    { "id": "route:/", "kind": "route", "file": "app/entry.client.tsx", "routes": ["/"] }
  ],
  "server": { "entries": [
    { "id": "server:route:/", "file": "app/page.tsx" },
    { "id": "server:api:/api/hello", "file": "app/api/hello/route.ts" }
  ] },
  "sri": "sha384",
  "reproducible": true
}"#,
        );
    };
    let a = tempfile::tempdir().unwrap();
    let b = tempfile::tempdir().unwrap();
    setup(a.path());
    setup(b.path());
    let build = |d: &Path| {
        let out = pledge(
            d,
            &[
                "--framework",
                "pledgestack",
                "--policy",
                ".pledge/build-policy.json",
                "build",
                "--out-dir",
                ".pledge",
                "--force",
            ],
        );
        assert!(out.status.success(), "{}", text(&out));
        let mut t = read_tree(&d.join(".pledge/client"));
        for (p, _) in t.iter_mut() {
            *p = format!("client/{p}");
        }
        for (p, x) in read_tree(&d.join(".pledge/server")) {
            t.push((format!("server/{p}"), x));
        }
        t.push((
            "__pledge_ps_manifest.json".into(),
            std::fs::read(d.join(".pledge/__pledge_ps_manifest.json")).unwrap(),
        ));
        t
    };
    let cold = build(a.path());
    let warm = build(a.path());
    let moved = build(b.path());
    let names = |t: &[(String, Vec<u8>)]| t.iter().map(|(p, _)| p.clone()).collect::<Vec<_>>();
    assert!(
        names(&cold).iter().any(|p| p == "server/api-api-hello.js")
            && names(&cold)
                .iter()
                .any(|p| p.starts_with("server/") && p.ends_with(".js.map")),
        "{:?}",
        names(&cold)
    );
    assert_eq!(names(&cold), names(&warm), "cold vs warm file set");
    assert_eq!(names(&cold), names(&moved), "relocated file set");
    for ((p, x), (_, y)) in cold.iter().zip(&warm) {
        assert!(x == y, "{p} differs between a cold and a warm-cache build");
    }
    for ((p, x), (_, y)) in cold.iter().zip(&moved) {
        assert!(
            x == y,
            "{p} differs between builds in two directories:\n{}\n---\n{}",
            String::from_utf8_lossy(x)
                .chars()
                .take(600)
                .collect::<String>(),
            String::from_utf8_lossy(y)
                .chars()
                .take(600)
                .collect::<String>()
        );
    }
}
