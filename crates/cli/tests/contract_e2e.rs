//! End-to-end proof of the PledgeStack ↔ PledgePack contract v2
//! (docs/CONTRACT.md) through the real `pledge` binary.
//!
//! Each test names the ROADMAP goal / CONTRACT section it proves.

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

fn text(o: &Output) -> String {
    format!(
        "{}{}",
        String::from_utf8_lossy(&o.stdout),
        String::from_utf8_lossy(&o.stderr)
    )
}

/// A minimal PledgeStack-shaped app: two routes, a client entry, a layout.
fn app(dir: &Path) {
    write(
        dir,
        "pledge.json",
        r#"{ "entry": ["app/entry.client.tsx"], "outDir": "dist" }"#,
    );
    write(
        dir,
        "app/entry.client.tsx",
        "import { hello } from '../lib/hello';\nconsole.log(hello());\n",
    );
    write(dir, "lib/hello.ts", "export const hello = () => 'hi';\n");
    write(
        dir,
        "app/page.tsx",
        "export default function Home() { return 'home'; }\n",
    );
    write(
        dir,
        "app/orders/page.tsx",
        "export default function Orders() { return 'orders'; }\n",
    );
}

fn policy(dir: &Path, extra: &str) {
    write(
        dir,
        ".pledge/build-policy.json",
        &format!(
            r#"{{
  "schema_version": 1,
  "mode": "strict",
  "framework": "pledgestack",
  "client_entries": ["app/**/*.client.tsx"],
  "server_only": {{ "markers": ["server-only"], "patterns": ["**/*.server.ts"] }},
  "secrets": {{ "markers": ["@pledgestack/secret"], "public_env_prefix": "PUBLIC_" }},
  "capabilities": {{ "modules": {{ "app/orders/**": ["db"] }}, "packages": {{}}, "default_app": [], "default_package": [] }},
  "sri": "sha384",
  "reproducible": true{extra}
}}"#
        ),
    );
}

fn diagnostics(dir: &Path) -> serde_json::Value {
    let t = std::fs::read_to_string(dir.join(".pledge/build-diagnostics.json"))
        .expect("diagnostics file written");
    serde_json::from_str(&t).unwrap()
}

fn codes(d: &serde_json::Value) -> Vec<String> {
    d["diagnostics"]
        .as_array()
        .unwrap()
        .iter()
        .map(|x| x["code"].as_str().unwrap().to_string())
        .collect()
}

/// ROADMAP goal 13 / CONTRACT §2: without `--framework pledgestack` or a
/// policy, a build writes no sitemap and no PledgeStack manifest — even
/// when the project has an `app/` directory.
#[test]
fn plain_build_writes_no_pledgestack_artifacts() {
    let t = tempfile::tempdir().unwrap();
    app(t.path());
    let out = pledge(t.path(), &["build"]);
    assert!(out.status.success(), "{}", text(&out));
    let dist = t.path().join("dist");
    assert!(dist.is_dir());
    assert!(
        !dist.join("sitemap.xml").exists(),
        "plain build wrote a sitemap"
    );
    assert!(!dist.join("__pledge_ps_manifest.json").exists());
    assert!(!t.path().join(".pledge/build-diagnostics.json").exists());
}

/// CONTRACT §5 / ROADMAP goals 35, 37: `--framework pledgestack` writes
/// manifest v2; every client asset's integrity matches the emitted bytes.
#[test]
fn framework_flag_writes_manifest_v2_with_matching_sri() {
    let t = tempfile::tempdir().unwrap();
    app(t.path());
    let out = pledge(t.path(), &["--framework", "pledgestack", "build"]);
    assert!(out.status.success(), "{}", text(&out));
    let dist = t.path().join("dist");
    let m: serde_json::Value = serde_json::from_str(
        &std::fs::read_to_string(dist.join("__pledge_ps_manifest.json")).unwrap(),
    )
    .unwrap();
    assert_eq!(m["schema_version"], 2);
    assert_eq!(m["pledgepack_version"], env!("CARGO_PKG_VERSION"));
    assert!(m["frontend"].is_array(), "v1 fields kept");
    let routes = m["routes"].as_array().unwrap();
    let paths: Vec<&str> = routes.iter().map(|r| r["path"].as_str().unwrap()).collect();
    assert_eq!(paths, ["/", "/orders"]);
    for r in routes {
        let file = r["file"].as_str().unwrap();
        assert!(!file.starts_with('/') && !file.contains(".."), "{file}");
        let mut js = 0;
        for a in r["client_assets"].as_array().unwrap() {
            let f = a["file"].as_str().unwrap();
            let bytes = std::fs::read(dist.join(f)).unwrap();
            assert_eq!(a["bytes"], bytes.len() as u64);
            let integ = a["integrity"].as_str().unwrap();
            assert!(integ.starts_with("sha384-"), "{integ}");
            if a["kind"] == "script" {
                js += bytes.len() as u64;
            }
        }
        assert!(js > 0, "route ships its entry script");
        assert_eq!(r["js_bytes"], js);
    }
    assert!(
        m["build"]["inputs_hash"]
            .as_str()
            .unwrap()
            .starts_with("sha256-")
    );
    // SRI attributes are in the HTML too (goal 37) with crossorigin.
    let html = std::fs::read_to_string(dist.join("index.html")).unwrap();
    assert!(html.contains("integrity=\"sha384-"), "{html}");
    assert!(html.contains("crossorigin=\"anonymous\""), "{html}");
}

include!("support/barrels.rs");

/// Apps of PledgeStack import through `@/`.
#[test]
fn a_barrel_behind_an_alias_keeps_its_exports() {
    let t = tempfile::tempdir().unwrap();
    let dir = t.path();
    app(dir);
    policy(dir, "");
    write(
        dir,
        "pledge.json",
        r#"{"entry":["app/entry.client.tsx"],"outDir":"dist","resolve":{"alias":{"@":"./barrels"}}}"#,
    );
    let code = barrels(dir);
    write(
        dir,
        "app/entry.client.tsx",
        &format!("{code}console.log(said);\n"),
    );
    let out = pledge(
        dir,
        &[
            "--framework",
            "pledgestack",
            "--policy",
            ".pledge/build-policy.json",
            "build",
        ],
    );
    assert!(out.status.success(), "{}", text(&out));
    if Command::new("node").arg("--version").output().is_err() {
        eprintln!("node not installed; skipping the run");
        return;
    }
    let js: Vec<String> = std::fs::read_dir(dir.join("dist"))
        .unwrap()
        .flatten()
        .map(|f| f.file_name().to_string_lossy().to_string())
        .filter(|n| n.starts_with("entry") && n.ends_with(".js"))
        .collect();
    assert_eq!(js.len(), 1, "{js:?}");
    write(
        dir,
        "run.mjs",
        &format!("await import('./dist/{}');\n", js[0]),
    );
    let o = Command::new("node")
        .arg("run.mjs")
        .current_dir(dir)
        .output()
        .unwrap();
    assert!(text(&o).contains(BARRELS), "{}", text(&o));
}

/// Every chunk has the runtime helpers that the build's chunks call, also
/// when only an `import()` of a CommonJS file needs one.
#[test]
fn the_runtime_has_every_helper_that_is_called() {
    let t = tempfile::tempdir().unwrap();
    app(t.path());
    write(t.path(), "lib/old.js", "module.exports = { old: 1 };\n");
    write(
        t.path(),
        "app/entry.client.tsx",
        "import('../lib/old.js').then((m: any) => console.log(m.default.old));\n",
    );
    let out = pledge(t.path(), &["--framework", "pledgestack", "build"]);
    assert!(out.status.success(), "{}", text(&out));
    let mut called = 0;
    for f in std::fs::read_dir(t.path().join("dist")).unwrap().flatten() {
        if f.path().extension().is_none_or(|e| e != "js") {
            continue;
        }
        let js = std::fs::read_to_string(f.path()).unwrap();
        for call in js.split("__pp.").skip(1) {
            let name = call.split(|c: char| !c.is_alphanumeric()).next().unwrap();
            if call[name.len()..].starts_with('(') {
                assert!(js.contains(&format!("P.{name}=function")), "{name}: {js}");
                called += usize::from(name == "ns");
            }
        }
    }
    assert!(called > 0, "nothing called `__pp.ns`");
}

/// CONTRACT §4 / ROADMAP goal 31: an ungranted capability exits 3 and the
/// diagnostics file names the module, capability and import chain.
#[test]
fn capability_violation_exits_3_with_diagnostics() {
    let t = tempfile::tempdir().unwrap();
    app(t.path());
    policy(t.path(), "");
    write(
        t.path(),
        "app/report/page.tsx",
        "import { r } from '../../lib/report';\nexport default r;\n",
    );
    write(
        t.path(),
        "lib/report.ts",
        "import fs from 'node:fs';\nexport const r = fs.readFileSync;\n",
    );
    let out = pledge(
        t.path(),
        &["--policy", ".pledge/build-policy.json", "build"],
    );
    assert_eq!(out.status.code(), Some(3), "{}", text(&out));
    let d = diagnostics(t.path());
    assert_eq!(d["schema_version"], 1);
    assert_eq!(codes(&d), ["PP-CAP-001"]);
    let first = &d["diagnostics"][0];
    assert_eq!(first["module"], "app/report/page.tsx");
    assert_eq!(first["capability"], "fs");
    assert_eq!(first["route"], "/report");
    assert_eq!(
        first["import_chain"],
        serde_json::json!(["app/report/page.tsx", "lib/report.ts", "node:fs"])
    );
}

/// CONTRACT §3–§4 / PP-POL-001: unknown top-level key, unknown schema
/// version and prototype keys all exit 3 with PP-POL-001.
#[test]
fn invalid_policy_exits_3_with_pol_001() {
    for bad in [
        r#"{"schema_version": 1, "unknown_key": true}"#,
        r#"{"schema_version": 9}"#,
        r#"{"schema_version": 1, "capabilities": {"modules": {"__proto__": ["fs"]}}}"#,
    ] {
        let t = tempfile::tempdir().unwrap();
        app(t.path());
        write(t.path(), "policy.json", bad);
        let out = pledge(t.path(), &["--policy", "policy.json", "build"]);
        assert_eq!(out.status.code(), Some(3), "{bad}: {}", text(&out));
        assert_eq!(codes(&diagnostics(t.path())), ["PP-POL-001"], "{bad}");
    }
}

/// ROADMAP goal 33: client entry reaching a server-only module → PP-BND-001.
#[test]
fn boundary_violation_exits_3() {
    let t = tempfile::tempdir().unwrap();
    app(t.path());
    policy(t.path(), "");
    write(
        t.path(),
        "app/entry.client.tsx",
        "import { q } from '../lib/db.server';\nconsole.log(q);\n",
    );
    write(t.path(), "lib/db.server.ts", "export const q = 1;\n");
    let out = pledge(
        t.path(),
        &["--policy", ".pledge/build-policy.json", "build"],
    );
    assert_eq!(out.status.code(), Some(3), "{}", text(&out));
    assert_eq!(codes(&diagnostics(t.path())), ["PP-BND-001"]);
}

/// ROADMAP goal 32: non-PUBLIC_ env var in client code → PP-SEC-002.
#[test]
fn client_env_leak_exits_3() {
    let t = tempfile::tempdir().unwrap();
    app(t.path());
    policy(t.path(), "");
    write(
        t.path(),
        "app/entry.client.tsx",
        "console.log(process.env.PUBLIC_URL, process.env.STRIPE_SECRET);\n",
    );
    let out = pledge(
        t.path(),
        &["--policy", ".pledge/build-policy.json", "build"],
    );
    assert_eq!(out.status.code(), Some(3), "{}", text(&out));
    assert_eq!(codes(&diagnostics(t.path())), ["PP-SEC-002"]);
}

/// ROADMAP goals 63–64 / PP-BUD-001: strict mode makes an over-budget
/// route an error (exit 3); standard mode keeps it a warning (exit 0, file
/// still written).
#[test]
fn js_budget_is_error_in_strict_and_warning_in_standard() {
    let t = tempfile::tempdir().unwrap();
    app(t.path());
    policy(t.path(), r#", "js_budgets": { "default": 10 }"#);
    let out = pledge(
        t.path(),
        &["--policy", ".pledge/build-policy.json", "build"],
    );
    assert_eq!(out.status.code(), Some(3), "{}", text(&out));
    let d = diagnostics(t.path());
    assert!(codes(&d).iter().all(|c| c == "PP-BUD-001"), "{d}");
    assert_eq!(d["diagnostics"][0]["severity"], "error");

    let p = t.path().join(".pledge/build-policy.json");
    let s = std::fs::read_to_string(&p)
        .unwrap()
        .replace("\"strict\"", "\"standard\"");
    std::fs::write(&p, s).unwrap();
    let out = pledge(
        t.path(),
        &["--policy", ".pledge/build-policy.json", "build"],
    );
    assert!(out.status.success(), "{}", text(&out));
    let d = diagnostics(t.path());
    assert_eq!(d["diagnostics"][0]["code"], "PP-BUD-001");
    assert_eq!(d["diagnostics"][0]["severity"], "warning");
    let m: serde_json::Value = serde_json::from_str(
        &std::fs::read_to_string(t.path().join("dist/__pledge_ps_manifest.json")).unwrap(),
    )
    .unwrap();
    assert!(
        m["build"]["policy_hash"]
            .as_str()
            .unwrap()
            .starts_with("sha256-")
    );
}

/// ROADMAP goal 34 / PP-CSP-001: an inline script in the HTML template under
/// `inline_scripts: forbid` is reported (error in strict); inline styles
/// are hashed into `csp.style_hashes`.
#[test]
fn inline_script_is_csp_001_and_styles_are_hashed() {
    let t = tempfile::tempdir().unwrap();
    app(t.path());
    policy(t.path(), "");
    write(
        t.path(),
        "index.html",
        "<!DOCTYPE html><html><head><style>body{margin:0}</style></head><body><script>window.x=1</script><script type=\"module\" src=\"/app/entry.client.tsx\"></script></body></html>",
    );
    let out = pledge(
        t.path(),
        &["--policy", ".pledge/build-policy.json", "build"],
    );
    assert_eq!(out.status.code(), Some(3), "{}", text(&out));
    assert_eq!(codes(&diagnostics(t.path())), ["PP-CSP-001"]);

    // Without the inline script the build passes and the style is hashed.
    write(
        t.path(),
        "index.html",
        "<!DOCTYPE html><html><head><style>body{margin:0}</style></head><body><script type=\"module\" src=\"/app/entry.client.tsx\"></script></body></html>",
    );
    let out = pledge(
        t.path(),
        &["--policy", ".pledge/build-policy.json", "build"],
    );
    assert!(out.status.success(), "{}", text(&out));
    let m: serde_json::Value = serde_json::from_str(
        &std::fs::read_to_string(t.path().join("dist/__pledge_ps_manifest.json")).unwrap(),
    )
    .unwrap();
    assert_eq!(m["csp"]["script_hashes"], serde_json::json!([]));
    assert_eq!(
        m["csp"]["style_hashes"],
        // sha256 of the exact style text `body{margin:0}` (openssl dgst -sha256 | base64).
        serde_json::json!(["sha256-IAdwN3biDCQ3brrgp1m8kBEsPQYyqfREKOEfeoREopc="])
    );
}

/// ROADMAP goals 38–39 / CONTRACT §7: the same sources built in two
/// different directories give byte-identical trees, and
/// `verify-dist --against` proves it (exit 0) or lists the differences
/// (exit 1).
#[test]
fn reproducible_build_and_verify_dist_against() {
    let a = tempfile::tempdir().unwrap();
    let b = tempfile::tempdir().unwrap();
    for d in [a.path(), b.path()] {
        app(d);
        policy(d, "");
        let out = pledge(d, &["--policy", ".pledge/build-policy.json", "build"]);
        assert!(out.status.success(), "{}", text(&out));
    }
    let da = a.path().join("dist");
    let db = b.path().join("dist");
    let out = pledge(
        a.path(),
        &[
            "verify-dist",
            da.to_str().unwrap(),
            "--against",
            db.to_str().unwrap(),
        ],
    );
    assert_eq!(out.status.code(), Some(0), "{}", text(&out));

    std::fs::write(db.join("index.html"), "tampered").unwrap();
    let out = pledge(
        a.path(),
        &[
            "verify-dist",
            da.to_str().unwrap(),
            "--against",
            db.to_str().unwrap(),
        ],
    );
    assert_eq!(out.status.code(), Some(1), "{}", text(&out));
    assert!(text(&out).contains("index.html"), "{}", text(&out));
}

/// ROADMAP goal 42 / CONTRACT §6: production builds ship no source maps
/// unless the config names `sourceMaps`, and no absolute paths.
#[test]
fn production_output_has_no_source_maps_or_absolute_paths() {
    let t = tempfile::tempdir().unwrap();
    app(t.path());
    let out = pledge(t.path(), &["--framework", "pledgestack", "build"]);
    assert!(out.status.success(), "{}", text(&out));
    let root = t.path().canonicalize().unwrap();
    let needles = [
        t.path().to_string_lossy().to_string(),
        root.to_string_lossy().to_string(),
        t.path().to_string_lossy().replace('\\', "/"),
        t.path().to_string_lossy().replace('\\', "\\\\"),
    ];
    let mut stack = vec![t.path().join("dist")];
    while let Some(d) = stack.pop() {
        for e in std::fs::read_dir(&d).unwrap().flatten() {
            let p = e.path();
            if p.is_dir() {
                stack.push(p);
                continue;
            }
            assert!(
                p.extension().is_none_or(|x| x != "map"),
                "source map emitted: {}",
                p.display()
            );
            let body = String::from_utf8_lossy(&std::fs::read(&p).unwrap()).to_string();
            assert!(!body.contains("sourceMappingURL"), "{}", p.display());
            for n in &needles {
                assert!(
                    !body.contains(n.as_str()),
                    "absolute path in {}",
                    p.display()
                );
            }
        }
    }
    // Explicit opt-in still works.
    write(
        t.path(),
        "pledge.json",
        r#"{ "entry": ["app/entry.client.tsx"], "outDir": "dist", "sourceMaps": true }"#,
    );
    let out = pledge(t.path(), &["build"]);
    assert!(out.status.success(), "{}", text(&out));
    let has_map = std::fs::read_dir(t.path().join("dist"))
        .unwrap()
        .flatten()
        .any(|e| e.path().extension().is_some_and(|x| x == "map"));
    assert!(has_map, "sourceMaps: true must still emit maps");
}

/// ROADMAP goal 12: a missing default entry with no config file does not
/// blame a config file that does not exist.
#[test]
fn missing_entry_without_config_names_the_default() {
    let t = tempfile::tempdir().unwrap();
    write(
        t.path(),
        "index.html",
        "<!DOCTYPE html><html><head></head><body><script type=\"module\" src=\"/src/missing.ts\"></script></body></html>",
    );
    let out = pledge(t.path(), &["build"]);
    assert!(!out.status.success());
    let msg = text(&out);
    assert!(!msg.contains("pledge.config.ts"), "{msg}");
    assert!(msg.contains("No config file was found"), "{msg}");
}

/// ROADMAP goal 43 / SECURITY-100 #70: production client output carries no
/// private environment variable names or values (only the public prefix is
/// inlined), and the generated runtime and app code never print stack
/// traces. Server builds keep `process.env` reads.
#[test]
fn production_client_output_has_no_private_env_names_or_stack_traces() {
    let t = tempfile::tempdir().unwrap();
    write(
        t.path(),
        "pledge.json",
        r#"{ "entry": ["app/entry.client.tsx"], "outDir": "dist" }"#,
    );
    write(
        t.path(),
        ".env",
        "DB_PASSWORD_INTERNAL=hunter2-secret\nPLEDGE_PUBLIC_FLAG=on\n",
    );
    write(
        t.path(),
        "app/entry.client.tsx",
        "const a = process.env.DB_PASSWORD_INTERNAL;\n\
         const b = import.meta.env.DB_PASSWORD_INTERNAL;\n\
         const c = import.meta.env.PLEDGE_PUBLIC_FLAG;\n\
         const d = typeof process !== 'undefined' ? process.env.OTHER_PRIVATE_NAME : 0;\n\
         try { JSON.parse('{'); } catch (e) { console.log('failed'); }\n\
         console.log(a, b, c, d);\n",
    );
    let out = pledge(t.path(), &["build"]);
    assert!(out.status.success(), "{}", text(&out));
    let mut all = String::new();
    for e in std::fs::read_dir(t.path().join("dist")).unwrap().flatten() {
        if e.path().is_file() {
            all.push_str(&String::from_utf8_lossy(&std::fs::read(e.path()).unwrap()));
        }
    }
    for leak in [
        "DB_PASSWORD_INTERNAL",
        "hunter2-secret",
        "OTHER_PRIVATE_NAME",
        ".stack",
    ] {
        assert!(!all.contains(leak), "{leak} shipped to the client:\n{all}");
    }
    // Inlined as a string literal (the minifier may print it as a template).
    assert!(
        all.contains("\"on\"") || all.contains("`on`") || all.contains("'on'"),
        "the public variable is still inlined:\n{all}"
    );
}
