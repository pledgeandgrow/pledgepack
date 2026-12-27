//! End-to-end proof of CONTRACT-V3 (policy v2 → manifest v3, diagnostics
//! v2, client entries) through the real `pledge` binary.
//!
//! Each test names the ROADMAP-2 goal / CONTRACT-V3 section it proves.

#[macro_use]
#[path = "support/skip.rs"]
mod skip;

use serde_json::Value;
use std::collections::{BTreeMap, BTreeSet};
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
        .env("RUST_LOG", "warn")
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

const BUILD: &[&str] = &[
    "--framework",
    "pledgestack",
    "--policy",
    ".pledge/build-policy.json",
    "build",
    "--out-dir",
    ".pledge",
];

fn build(dir: &Path) -> Output {
    pledge(dir, BUILD)
}

/// The CONTRACT-V3 example app: runtime + route + island for `/orders`, a
/// zero-JS `/` page, an API route, a package and a lazy chunk.
fn app(dir: &Path) {
    write(
        dir,
        "node_modules/tiny/package.json",
        r#"{"name":"tiny","version":"1.2.3","license":"MIT","main":"index.js"}"#,
    );
    write(
        dir,
        "node_modules/tiny/index.js",
        &format!(
            "exports.tiny = function () {{ return 'tiny:{}'; }};\n",
            "t".repeat(1500)
        ),
    );
    write(
        dir,
        "app/orders/page.tsx",
        "export default function Orders() { return 'orders-page'; }\n",
    );
    write(
        dir,
        "app/page.tsx",
        "export default function Home() { return 'home'; }\n",
    );
    write(
        dir,
        "app/api/orders/route.ts",
        "export function GET() { return new Response('[]'); }\n",
    );
    write(
        dir,
        ".pledge/gen/client/runtime.tsx",
        "import { tiny } from 'tiny';\n(globalThis as any).__log = (globalThis as any).__log || [];\n(globalThis as any).__log.push('runtime:' + tiny().length);\n",
    );
    write(
        dir,
        ".pledge/gen/client/routes/orders.tsx",
        "import Orders from '../../../../app/orders/page';\nimport { tiny } from 'tiny';\nimport { fmt } from '../../../../lib/fmt';\n(globalThis as any).__log.push(Orders() + ':' + fmt(1) + ':' + tiny().length);\nimport('../../../../lib/chart').then((m) => (globalThis as any).__log.push(m.chart()));\n",
    );
    write(
        dir,
        ".pledge/gen/client/islands/OrdersTable.tsx",
        "import { fmt } from '../../../../lib/fmt';\n(globalThis as any).__log.push('table:' + fmt(2));\n",
    );
    write(
        dir,
        "lib/fmt.ts",
        "export const fmt = (n: number) => 'n=' + n;\n",
    );
    write(dir, "lib/chart.ts", "export const chart = () => 'chart';\n");
    policy(dir, "");
}

fn policy(dir: &Path, extra: &str) {
    write(
        dir,
        ".pledge/build-policy.json",
        &format!(
            r#"{{
  "schema_version": 2,
  "mode": "strict",
  "framework": "pledgestack",
  "entries": [
    {{ "id": "runtime", "kind": "runtime", "file": ".pledge/gen/client/runtime.tsx" }},
    {{ "id": "route:/orders", "kind": "route", "file": ".pledge/gen/client/routes/orders.tsx", "routes": ["/orders"] }},
    {{ "id": "island:OrdersTable", "kind": "island", "file": ".pledge/gen/client/islands/OrdersTable.tsx", "routes": ["/orders"] }}
  ],
  "server": {{
    "entries": [
      {{ "id": "server:route:/orders", "file": "app/orders/page.tsx" }},
      {{ "id": "server:api:/api/orders", "file": "app/api/orders/route.ts" }}
    ]
  }},
  "secrets": {{ "markers": ["@pledgestack/secret"], "public_env_prefix": "PUBLIC_", "scan_output": true }},
  "sri": "sha384",
  "reproducible": true{extra}
}}"#
        ),
    );
}

fn manifest(dir: &Path) -> Value {
    let t = std::fs::read_to_string(dir.join(".pledge/__pledge_ps_manifest.json"))
        .expect("manifest written");
    serde_json::from_str(&t).unwrap()
}

fn diagnostics(dir: &Path) -> Value {
    let t = std::fs::read_to_string(dir.join(".pledge/build-diagnostics.json"))
        .expect("diagnostics written");
    serde_json::from_str(&t).unwrap()
}

fn codes(d: &Value) -> Vec<String> {
    d["diagnostics"]
        .as_array()
        .unwrap()
        .iter()
        .map(|x| x["code"].as_str().unwrap().to_string())
        .collect()
}

fn route<'a>(m: &'a Value, path: &str) -> &'a Value {
    m["routes"]
        .as_array()
        .unwrap()
        .iter()
        .find(|r| r["path"] == path)
        .unwrap_or_else(|| panic!("route {path} in manifest"))
}

fn strs(v: &Value) -> Vec<String> {
    v.as_array()
        .unwrap()
        .iter()
        .map(|x| x.as_str().unwrap().to_string())
        .collect()
}

/// `import "./x.js"` lines at the top of an emitted chunk.
fn static_imports(code: &str) -> Vec<String> {
    code.lines()
        .take_while(|l| l.starts_with("import "))
        .filter_map(|l| l.split('"').nth(1))
        .map(|s| format!("client/{}", s.trim_start_matches("./")))
        .collect()
}

fn sri(bytes: &[u8]) -> String {
    use base64::Engine;
    use sha2::Digest;
    format!(
        "sha384-{}",
        base64::engine::general_purpose::STANDARD.encode(sha2::Sha384::digest(bytes))
    )
}

/// CONTRACT-V3 §2/§4, goals 101, 104, 105: a v2 policy builds one chunk
/// per entry under `client/`, writes manifest v3 whose sizes and integrity
/// match the files, `.gz`/`.br` siblings over 1 kB, and a preload list per
/// route that covers every static import, dependencies first.
#[test]
fn v3_build_writes_manifest_v3_with_entries_preload_and_sizes() {
    let t = tempfile::tempdir().unwrap();
    let dir = t.path();
    app(dir);
    let out = build(dir);
    assert!(out.status.success(), "{}", text(&out));
    let m = manifest(dir);
    let pledge_dir = dir.join(".pledge");
    assert_eq!(m["schema_version"], 3);
    assert_eq!(m["pledgepack_version"], env!("CARGO_PKG_VERSION"));
    assert_eq!(env!("CARGO_PKG_VERSION"), "0.6.2");
    assert!(
        m["frontend"].is_array() && m["api"].is_array(),
        "v1 fields kept"
    );
    assert!(
        m["build"]["inputs_hash"]
            .as_str()
            .unwrap()
            .starts_with("sha256-")
    );

    // entries
    let entries = m["entries"].as_object().unwrap();
    let ids: BTreeSet<&str> = entries.keys().map(|s| s.as_str()).collect();
    assert_eq!(
        ids,
        BTreeSet::from(["runtime", "route:/orders", "island:OrdersTable"])
    );
    for (id, e) in entries {
        let file = e["file"].as_str().unwrap();
        assert!(
            file.starts_with("client/") && file.ends_with(".js"),
            "{file}"
        );
        let bytes = std::fs::read(pledge_dir.join(file)).unwrap();
        assert_eq!(e["bytes"], bytes.len() as u64, "{id}");
        assert_eq!(e["integrity"], sri(&bytes), "{id}");
        assert!(e["gzip"].as_u64().unwrap() > 0 && e["brotli"].as_u64().unwrap() > 0);
        let code = String::from_utf8(bytes.clone()).unwrap();
        assert_eq!(strs(&e["imports"]), static_imports(&code), "{id}: imports");
        if bytes.len() > 1024 {
            let gz = std::fs::read(pledge_dir.join(format!("{file}.gz"))).unwrap();
            let br = std::fs::read(pledge_dir.join(format!("{file}.br"))).unwrap();
            assert_eq!(
                e["gzip"],
                gz.len() as u64,
                "{id}: gzip size is the .gz file"
            );
            assert_eq!(
                e["brotli"],
                br.len() as u64,
                "{id}: brotli size is the .br file"
            );
        }
    }
    assert_eq!(entries["route:/orders"]["kind"], "route");
    assert_eq!(entries["island:OrdersTable"]["kind"], "island");

    // routes
    let orders = route(&m, "/orders");
    assert_eq!(
        strs(&orders["entries"]),
        ["runtime", "route:/orders", "island:OrdersTable"]
    );
    let preload = strs(&orders["preload"]);
    for id in ["runtime", "route:/orders", "island:OrdersTable"] {
        assert!(preload.contains(&entries[id]["file"].as_str().unwrap().to_string()));
    }
    // dependencies before dependents, every static import covered
    for (i, f) in preload.iter().enumerate() {
        let code = std::fs::read_to_string(pledge_dir.join(f)).unwrap();
        for imp in static_imports(&code) {
            let j = preload
                .iter()
                .position(|p| p == &imp)
                .unwrap_or_else(|| panic!("{f} imports {imp}, which is not preloaded"));
            assert!(j < i, "{imp} must come before {f}");
        }
    }
    let mut raw = 0;
    let mut gzip = 0;
    let mut brotli = 0;
    for f in &preload {
        let b = std::fs::read(pledge_dir.join(f)).unwrap();
        raw += b.len() as u64;
        gzip += pledgepack_core::compression::gzip_bytes(&b).len() as u64;
        brotli += pledgepack_core::compression::brotli_bytes(&b).len() as u64;
    }
    assert_eq!(orders["js_transfer"]["raw"], raw);
    assert_eq!(orders["js_transfer"]["gzip"], gzip);
    assert_eq!(orders["js_transfer"]["brotli"], brotli);
    assert_eq!(orders["js_bytes"], raw, "js_bytes equals js_transfer.raw");
    let scripts: Vec<String> = orders["client_assets"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|a| a["kind"] == "script")
        .map(|a| a["file"].as_str().unwrap().to_string())
        .collect();
    assert_eq!(scripts, preload, "v2 client_assets keep their meaning");

    // PJ-104: a route with no route/island entry ships no JS; API routes too.
    for p in ["/", "/api/orders"] {
        let r = route(&m, p);
        assert!(strs(&r["entries"]).is_empty(), "{p}");
        assert!(strs(&r["preload"]).is_empty(), "{p}");
        assert_eq!(r["js_bytes"], 0);
        assert_eq!(r["js_transfer"]["brotli"], 0);
        assert!(r["client_assets"].as_array().unwrap().is_empty());
    }

    // lazy chunk with integrity
    let lazy = m["lazy"].as_object().unwrap();
    assert_eq!(lazy.len(), 1, "{lazy:?}");
    let (lf, li) = lazy.iter().next().unwrap();
    assert!(lf.starts_with("client/lazy-chart."), "{lf}");
    assert!(!preload.contains(lf), "lazy chunks are not preloaded");
    assert_eq!(li, &sri(&std::fs::read(pledge_dir.join(lf)).unwrap()));

    // licences
    assert_eq!(m["licenses_file"], "client/LICENSES.txt");
    let lic = std::fs::read_to_string(pledge_dir.join("client/LICENSES.txt")).unwrap();
    assert!(lic.contains("tiny@1.2.3: MIT"), "{lic}");

    // .gz/.br only over 1 kB; nothing but client files under client/
    for e in std::fs::read_dir(pledge_dir.join("client")).unwrap() {
        let p = e.unwrap().path();
        let name = p.file_name().unwrap().to_string_lossy().to_string();
        if name.ends_with(".gz") || name.ends_with(".br") {
            continue;
        }
        let len = std::fs::metadata(&p).unwrap().len();
        let gz = p.with_file_name(format!("{name}.gz"));
        assert_eq!(gz.exists(), len > 1024, "{name} ({len} bytes)");
        assert!(!name.contains("server"), "{name}");
    }
    // pledgejs's own files in the out dir survive the build
    assert!(dir.join(".pledge/build-policy.json").is_file());
    assert!(dir.join(".pledge/gen/client/runtime.tsx").is_file());
    assert!(!dir.join(".pledge/gen/__pledge_router.tsx").exists());
    assert!(
        !dir.join(".pledge/index.html").exists(),
        "§5: no HTML with a policy"
    );

    let d = diagnostics(dir);
    assert_eq!(d["schema_version"], 2);
}

/// Goal 101: the emitted chunks run. Loading the `/orders` entries in
/// order (as the HTML would) executes the runtime, the route, the island
/// and, on demand, the lazy chunk. Skipped when `node` is not installed.
#[test]
fn v3_chunks_execute_in_node() {
    if Command::new("node").arg("--version").output().is_err() {
        skip_e2e!("node not installed; skipping");
        return;
    }
    run_v3_orders(false);
}

/// Goal 61: the same app with `build.scopeHoist` runs the same, with
/// fewer module records.
#[test]
fn v3_chunks_execute_in_node_with_scope_hoisting() {
    if Command::new("node").arg("--version").output().is_err() {
        skip_e2e!("node not installed; skipping");
        return;
    }
    let plain = run_v3_orders(false);
    let hoisted = run_v3_orders(true);
    assert!(hoisted < plain, "{hoisted} records hoisted vs {plain}");
}

/// Build the example app, run `/orders`' entries in Node and check what
/// they log; returns the number of module records in the client chunks.
fn run_v3_orders(hoist: bool) -> usize {
    let t = tempfile::tempdir().unwrap();
    let dir = t.path();
    app(dir);
    write(
        dir,
        "pledge.json",
        &format!(r#"{{"build":{{"scopeHoist":{hoist}}}}}"#),
    );
    let out = build(dir);
    assert!(out.status.success(), "{}", text(&out));
    let m = manifest(dir);
    let files: Vec<String> = strs(&route(&m, "/orders")["entries"])
        .iter()
        .map(|id| m["entries"][id]["file"].as_str().unwrap().to_string())
        .collect();
    let script = format!(
        "const base = {:?};\nfor (const f of {:?}) await import(new URL(f, base).href);\nawait new Promise((r) => setTimeout(r, 50));\nconsole.log(JSON.stringify(globalThis.__log));\n",
        format!(
            "file:///{}/",
            dir.join(".pledge")
                .to_string_lossy()
                .replace('\\', "/")
                .trim_start_matches('/')
        ),
        files
    );
    write(dir, "run.mjs", &script);
    let o = Command::new("node")
        .arg("run.mjs")
        .current_dir(dir)
        .output()
        .unwrap();
    assert!(o.status.success(), "{}", text(&o));
    let log: Vec<String> = serde_json::from_str(String::from_utf8_lossy(&o.stdout).trim()).unwrap();
    assert_eq!(log[0], "runtime:1505");
    assert_eq!(log[1], "orders-page:n=1:1505");
    assert!(log.contains(&"table:n=2".to_string()), "{log:?}");
    assert!(
        log.contains(&"chart".to_string()),
        "lazy chunk loaded through __pp.dyn: {log:?}"
    );
    assert_eq!(log.len(), 4);
    std::fs::read_dir(dir.join(".pledge/client"))
        .unwrap()
        .flatten()
        .filter(|e| e.path().extension().is_some_and(|x| x == "js"))
        .map(|e| {
            std::fs::read_to_string(e.path())
                .unwrap()
                .matches("__pp.def(")
                .count()
        })
        .sum()
}

/// A page written in JSX: the transform adds `import … from "react/jsx-runtime"`,
/// which is not in the source. The runtime must still be bundled, and the
/// chunks must run with no `process` global, as in a browser.
#[test]
fn v3_jsx_pages_bundle_the_jsx_runtime_and_run_without_process() {
    if Command::new("node").arg("--version").output().is_err() {
        skip_e2e!("node not installed; skipping");
        return;
    }
    let t = tempfile::tempdir().unwrap();
    let dir = t.path();
    app(dir);
    write(
        dir,
        "node_modules/react/package.json",
        r#"{"name":"react","version":"19.0.0","license":"MIT","main":"index.js"}"#,
    );
    write(
        dir,
        "node_modules/react/index.js",
        "exports.version = '19';\n",
    );
    write(
        dir,
        "node_modules/react/jsx-runtime.js",
        "exports.jsx = function (type, props) { return { type: type, props: props }; };\nexports.jsxs = exports.jsx;\nexports.Fragment = 'fragment';\n",
    );
    write(
        dir,
        "app/orders/page.tsx",
        "export default function Orders() { return <b id=\"o\">orders-jsx</b>; }\n",
    );
    write(
        dir,
        ".pledge/gen/client/routes/orders.tsx",
        "import Orders from '../../../../app/orders/page';\nconst el = Orders() as any;\n(globalThis as any).__log.push(el.type + ':' + el.props.children);\n",
    );
    let out = build(dir);
    assert!(out.status.success(), "{}", text(&out));

    // Every module the client chunks require is defined in some client chunk.
    let client = dir.join(".pledge/client");
    let mut code = String::new();
    for e in std::fs::read_dir(&client).unwrap() {
        let p = e.unwrap().path();
        if p.extension().is_some_and(|x| x == "js") {
            code.push_str(&std::fs::read_to_string(&p).unwrap());
        }
    }
    let keys = |prefix: &str| -> std::collections::BTreeSet<String> {
        code.match_indices(prefix)
            .filter_map(|(i, _)| {
                let rest = &code[i + prefix.len()..];
                rest.find('"').map(|end| rest[..end].to_string())
            })
            .collect()
    };
    let defined = keys("__pp.def(\"");
    let missing: Vec<String> = keys("__pp.req(\"")
        .into_iter()
        .filter(|k| !defined.contains(k))
        .collect();
    assert!(
        missing.is_empty(),
        "required but never defined: {missing:?}"
    );

    let m = manifest(dir);
    let files: Vec<String> = strs(&route(&m, "/orders")["entries"])
        .iter()
        .map(|id| m["entries"][id]["file"].as_str().unwrap().to_string())
        .collect();
    let script = format!(
        "const out = globalThis.process.stdout;\ndelete globalThis.process;\nconst base = {:?};\nfor (const f of {:?}) await import(new URL(f, base).href);\nout.write(JSON.stringify(globalThis.__log));\n",
        format!(
            "file:///{}/",
            dir.join(".pledge")
                .to_string_lossy()
                .replace('\\', "/")
                .trim_start_matches('/')
        ),
        files
    );
    write(dir, "run.mjs", &script);
    let o = Command::new("node")
        .arg("run.mjs")
        .current_dir(dir)
        .output()
        .unwrap();
    assert!(o.status.success(), "{}", text(&o));
    let log: Vec<String> = serde_json::from_str(String::from_utf8_lossy(&o.stdout).trim()).unwrap();
    assert!(log.contains(&"b:orders-jsx".to_string()), "{log:?}");
}

/// Goal 102: twenty routes, each with its own module, sharing a library.
/// No route's preload contains another route's code.
#[test]
fn v3_twenty_routes_never_load_each_others_code() {
    let t = tempfile::tempdir().unwrap();
    let dir = t.path();
    let mut entries = Vec::new();
    for i in 0..20 {
        write(
            dir,
            &format!("app/r{i}/page.tsx"),
            &format!("export default function P() {{ return 'r{i}'; }}\n"),
        );
        write(
            dir,
            &format!("lib/only{i}.ts"),
            &format!("export const only = 'ONLY_ROUTE_{i}_CODE';\n"),
        );
        write(
            dir,
            &format!(".pledge/gen/client/routes/r{i}.tsx"),
            &format!(
                "import {{ only }} from '../../../../lib/only{i}';\nimport {{ shared }} from '../../../../lib/shared';\nconsole.log(only, shared);\n"
            ),
        );
        entries.push(format!(
            r#"{{ "id": "route:/r{i}", "kind": "route", "file": ".pledge/gen/client/routes/r{i}.tsx", "routes": ["/r{i}"] }}"#
        ));
    }
    write(
        dir,
        "lib/shared.ts",
        "export const shared = 'SHARED_CODE';\n",
    );
    write(
        dir,
        ".pledge/gen/client/runtime.tsx",
        "console.log('rt');\n",
    );
    write(
        dir,
        ".pledge/build-policy.json",
        &format!(
            r#"{{ "schema_version": 2, "entries": [{{ "id": "runtime", "kind": "runtime", "file": ".pledge/gen/client/runtime.tsx" }}, {}] }}"#,
            entries.join(",")
        ),
    );
    let out = build(dir);
    assert!(out.status.success(), "{}", text(&out));
    let m = manifest(dir);
    for i in 0..20 {
        let r = route(&m, &format!("/r{i}"));
        let code: String = strs(&r["preload"])
            .iter()
            .map(|f| std::fs::read_to_string(dir.join(".pledge").join(f)).unwrap())
            .collect();
        assert!(code.contains(&format!("ONLY_ROUTE_{i}_CODE")));
        assert!(code.contains("SHARED_CODE"));
        for j in (0..20).filter(|j| *j != i) {
            assert!(
                !code.contains(&format!("ONLY_ROUTE_{j}_CODE")),
                "route /r{i} loads route /r{j}'s code"
            );
        }
        assert_eq!(
            strs(&r["entries"]),
            ["runtime".to_string(), format!("route:/r{i}")]
        );
    }
}

/// Goal 103: a page with one island loads the runtime and that island's
/// chunk (plus shared code) — not the other island.
#[test]
fn v3_island_page_loads_runtime_and_its_island_only() {
    let t = tempfile::tempdir().unwrap();
    let dir = t.path();
    write(dir, "app/a/page.tsx", "export default () => 'a';\n");
    write(
        dir,
        ".pledge/gen/client/runtime.tsx",
        "console.log('RUNTIME_CODE');\n",
    );
    write(
        dir,
        ".pledge/gen/client/islands/A.tsx",
        "console.log('ISLAND_A_CODE');\n",
    );
    write(
        dir,
        ".pledge/gen/client/islands/B.tsx",
        "console.log('ISLAND_B_CODE');\n",
    );
    write(
        dir,
        ".pledge/build-policy.json",
        r#"{ "schema_version": 2, "entries": [
            { "id": "runtime", "kind": "runtime", "file": ".pledge/gen/client/runtime.tsx" },
            { "id": "island:A", "kind": "island", "file": ".pledge/gen/client/islands/A.tsx", "routes": ["/a"] },
            { "id": "island:B", "kind": "island", "file": ".pledge/gen/client/islands/B.tsx", "routes": ["/b"] } ] }"#,
    );
    let out = build(dir);
    assert!(out.status.success(), "{}", text(&out));
    let m = manifest(dir);
    let r = route(&m, "/a");
    assert_eq!(strs(&r["entries"]), ["runtime", "island:A"]);
    let preload = strs(&r["preload"]);
    assert_eq!(
        preload,
        [
            m["entries"]["runtime"]["file"].as_str().unwrap(),
            m["entries"]["island:A"]["file"].as_str().unwrap()
        ]
    );
    let code: String = preload
        .iter()
        .map(|f| std::fs::read_to_string(dir.join(".pledge").join(f)).unwrap())
        .collect();
    assert!(code.contains("ISLAND_A_CODE") && code.contains("RUNTIME_CODE"));
    assert!(!code.contains("ISLAND_B_CODE"));
}

/// CONTRACT-V3 §3 PP-ENT-001: a missing entry file exits 3 with a v2
/// diagnostic naming the file.
#[test]
fn v3_missing_entry_file_is_ent_001() {
    let t = tempfile::tempdir().unwrap();
    let dir = t.path();
    app(dir);
    std::fs::remove_file(dir.join(".pledge/gen/client/islands/OrdersTable.tsx")).unwrap();
    let out = build(dir);
    assert_eq!(out.status.code(), Some(3), "{}", text(&out));
    let d = diagnostics(dir);
    assert_eq!(d["schema_version"], 2);
    assert_eq!(codes(&d), ["PP-ENT-001"]);
    assert_eq!(
        d["diagnostics"][0]["file"],
        ".pledge/gen/client/islands/OrdersTable.tsx"
    );
    assert_eq!(d["diagnostics"][0]["docs"], "PP-ENT-001");
}

/// CONTRACT-V3 §3 PP-ENT-001 for a malformed entry, and PP-POL-001 for a
/// malformed v2 policy, both with diagnostics v2.
#[test]
fn v3_invalid_entries_and_policy_exit_3() {
    let t = tempfile::tempdir().unwrap();
    let dir = t.path();
    app(dir);
    write(
        dir,
        ".pledge/build-policy.json",
        r#"{"schema_version":2,"entries":[{"id":"x","kind":"widget","file":"a.tsx"}]}"#,
    );
    let out = build(dir);
    assert_eq!(out.status.code(), Some(3), "{}", text(&out));
    let d = diagnostics(dir);
    assert_eq!(d["schema_version"], 2);
    assert_eq!(codes(&d), ["PP-ENT-001"]);
    write(
        dir,
        ".pledge/build-policy.json",
        r#"{"schema_version":2,"nope":1}"#,
    );
    let out = build(dir);
    assert_eq!(out.status.code(), Some(3), "{}", text(&out));
    let d = diagnostics(dir);
    assert_eq!(d["schema_version"], 2);
    assert_eq!(codes(&d), ["PP-POL-001"]);
}

/// CONTRACT-V3 §3 PP-BND-002: a client entry that imports an API route
/// module (a server-only entry) fails the build.
#[test]
fn v3_client_entry_reaching_server_entry_is_bnd_002() {
    let t = tempfile::tempdir().unwrap();
    let dir = t.path();
    app(dir);
    write(
        dir,
        ".pledge/gen/client/islands/OrdersTable.tsx",
        "import { GET } from '../../../../app/api/orders/route';\nconsole.log(GET);\n",
    );
    let out = build(dir);
    assert_eq!(out.status.code(), Some(3), "{}", text(&out));
    let d = diagnostics(dir);
    assert_eq!(codes(&d), ["PP-BND-002"]);
    let x = &d["diagnostics"][0];
    assert_eq!(x["module"], "app/api/orders/route.ts");
    assert_eq!(x["route"], "/orders");
    assert_eq!(x["file"], "app/api/orders/route.ts");
}

/// Goal 171 / CONTRACT-V3 §1 `integrity.node_modules`: with `"error"`, a
/// bundled package modified after install fails the build with PP-INT-001
/// (exit 3); with `"warn"` it is a warning.
#[test]
fn v3_modified_package_is_int_001() {
    let t = tempfile::tempdir().unwrap();
    let dir = t.path();
    app(dir);
    write(
        dir,
        "package-lock.json",
        r#"{"name":"app","lockfileVersion":3,"packages":{"":{"name":"app"},"node_modules/tiny":{"version":"1.2.3","integrity":"sha512-TINY"}}}"#,
    );
    policy(dir, r#", "integrity": { "node_modules": "error" }"#);
    let out = build(dir);
    assert!(
        out.status.success(),
        "first build records the baseline: {}",
        text(&out)
    );
    let src = std::fs::read_to_string(dir.join("node_modules/tiny/index.js")).unwrap();
    write(
        dir,
        "node_modules/tiny/index.js",
        &format!("{src}// tampered\n"),
    );
    let out = build(dir);
    assert_eq!(out.status.code(), Some(3), "{}", text(&out));
    let d = diagnostics(dir);
    let int: Vec<_> = d["diagnostics"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|x| x["code"] == "PP-INT-001")
        .collect();
    assert_eq!(int.len(), 1, "{d}");
    assert_eq!(int[0]["package"], "tiny");
    assert_eq!(int[0]["severity"], "error");
    policy(dir, r#", "integrity": { "node_modules": "warn" }"#);
    let out = build(dir);
    assert!(out.status.success(), "{}", text(&out));
    assert!(text(&out).contains("PP-INT-001"), "{}", text(&out));
}

/// Goal 170 / CONTRACT-V3 §3 PP-SEC-003: a seeded key in client output
/// fails the build with the file, line and column.
#[test]
fn v3_seeded_key_in_output_is_sec_003() {
    let t = tempfile::tempdir().unwrap();
    let dir = t.path();
    app(dir);
    let fake_key = format!("sk_live_{}", "4eC39HqLyjWDarjtT1zdp7dc");
    write(
        dir,
        "lib/fmt.ts",
        &format!("export const fmt = (n: number) => 'n=' + n + {fake_key:?};\n"),
    );
    let out = build(dir);
    assert_eq!(out.status.code(), Some(3), "{}", text(&out));
    let d = diagnostics(dir);
    assert!(codes(&d).iter().all(|c| c == "PP-SEC-003"), "{d}");
    let x = &d["diagnostics"][0];
    assert!(x["file"].as_str().unwrap().starts_with("client/"));
    assert!(x["line"].as_u64().unwrap() >= 1 && x["column"].as_u64().unwrap() > 1);
    assert!(
        !d.to_string().contains(&fake_key),
        "the diagnostic never repeats the secret"
    );
}

/// Goal 106 / CONTRACT-V3 §2 `js_budgets.measure`: budgets compare the
/// chosen measure and report raw bytes too.
#[test]
fn v3_js_budget_uses_brotli_and_reports_raw() {
    let t = tempfile::tempdir().unwrap();
    let dir = t.path();
    app(dir);
    // Strict mode: over budget is an error.
    policy(
        dir,
        r#", "js_budgets": { "measure": "brotli", "default": 100000, "routes": { "/orders": 500 } }"#,
    );
    let out = build(dir);
    assert_eq!(out.status.code(), Some(3), "{}", text(&out));
    let d = diagnostics(dir);
    assert_eq!(codes(&d), ["PP-BUD-001"]);
    let msg = d["diagnostics"][0]["message"].as_str().unwrap();
    assert!(msg.contains("(brotli; raw "), "{msg}");
    assert_eq!(d["diagnostics"][0]["route"], "/orders");
    // The same raw size passes when the budget counts brotli bytes.
    policy(
        dir,
        r#", "js_budgets": { "measure": "raw", "default": 100000, "routes": { "/orders": 500 } }"#,
    );
    let out = build(dir);
    assert_eq!(out.status.code(), Some(3));
    policy(
        dir,
        r#", "js_budgets": { "measure": "brotli", "default": 100000, "routes": { "/orders": 100000 } }"#,
    );
    let out = build(dir);
    assert!(out.status.success(), "{}", text(&out));
    let m = manifest(dir);
    let tr = &route(&m, "/orders")["js_transfer"];
    assert!(tr["brotli"].as_u64().unwrap() < tr["raw"].as_u64().unwrap());
}

/// Goal 118 (client part) / CONTRACT §7 with v3 output: two builds are
/// byte-identical (manifest, chunks, .gz/.br siblings).
#[test]
fn v3_build_is_reproducible() {
    let t = tempfile::tempdir().unwrap();
    let dir = t.path();
    app(dir);
    let snap = |dir: &Path| -> BTreeMap<String, Vec<u8>> {
        let mut out = BTreeMap::new();
        let base = dir.join(".pledge");
        let mut stack = vec![base.clone()];
        while let Some(d) = stack.pop() {
            for e in std::fs::read_dir(d).unwrap() {
                let p = e.unwrap().path();
                if p.is_dir() {
                    stack.push(p);
                } else {
                    let rel = p
                        .strip_prefix(&base)
                        .unwrap()
                        .to_string_lossy()
                        .replace('\\', "/");
                    out.insert(rel, std::fs::read(&p).unwrap());
                }
            }
        }
        out
    };
    assert!(build(dir).status.success());
    let a = snap(dir);
    // Built again, not skipped.
    assert!(
        pledge(dir, &[BUILD, &["--force"]].concat())
            .status
            .success()
    );
    let b = snap(dir);
    assert_eq!(a.keys().collect::<Vec<_>>(), b.keys().collect::<Vec<_>>());
    for (k, v) in &a {
        assert!(v == &b[k], "{k} differs between builds");
    }
}

/// CONTRACT-V3 §8 golden files: a real build writes every key the golden
/// manifest v3 has (top level, `entries[*]`, `routes[*]`, `js_transfer`).
#[test]
fn built_manifest_has_golden_shape() {
    let golden: Value = serde_json::from_str(include_str!(
        "../../../tests/fixtures/contract-v3/manifest-v3.json"
    ))
    .unwrap();
    let t = tempfile::tempdir().unwrap();
    let dir = t.path();
    app(dir);
    let out = build(dir);
    assert!(out.status.success(), "{}", text(&out));
    let m = manifest(dir);
    let keys = |v: &Value| -> BTreeSet<String> { v.as_object().unwrap().keys().cloned().collect() };
    let missing: Vec<_> = keys(&golden).difference(&keys(&m)).cloned().collect();
    assert!(missing.is_empty(), "top-level keys missing: {missing:?}");
    let ge = golden["entries"]
        .as_object()
        .unwrap()
        .values()
        .next()
        .unwrap();
    for e in m["entries"].as_object().unwrap().values() {
        assert_eq!(keys(e), keys(ge));
    }
    let gr = route(&golden, "/orders");
    assert_eq!(keys(route(&m, "/orders")), keys(gr));
    assert_eq!(
        keys(&route(&m, "/orders")["js_transfer"]),
        keys(&gr["js_transfer"])
    );
    assert_eq!(keys(&m["server"]), keys(&golden["server"]));
    let gs = golden["server"]["entries"]
        .as_object()
        .unwrap()
        .values()
        .next()
        .unwrap();
    for e in m["server"]["entries"].as_object().unwrap().values() {
        assert_eq!(keys(e), keys(gs));
    }
}

/// Goals 113, 114, 117 / CONTRACT-V3 §2 `server`, §4 `server`: server
/// entries are built for Node under `server/`, re-export their module's
/// exports, keep native-addon packages external (bundling ESM-only and
/// CJS-only ones), and write source maps only under `server/`.
#[test]
fn v3_server_bundles_run_in_node_with_externals_and_private_maps() {
    let t = tempfile::tempdir().unwrap();
    let dir = t.path();
    app(dir);
    write(
        dir,
        "node_modules/native-addon/package.json",
        r#"{"name":"native-addon","version":"2.0.0","main":"index.js","gypfile":true}"#,
    );
    write(
        dir,
        "node_modules/native-addon/index.js",
        "exports.native = () => 'NATIVE_ADDON_CODE';\n",
    );
    write(
        dir,
        "node_modules/esm-only/package.json",
        r#"{"name":"esm-only","version":"1.0.0","type":"module","exports":{".":{"import":"./index.js"}}}"#,
    );
    write(
        dir,
        "node_modules/esm-only/index.js",
        "export const esm = () => 'esm';\n",
    );
    write(
        dir,
        "node_modules/cjs-only/package.json",
        r#"{"name":"cjs-only","version":"1.0.0","main":"index.js"}"#,
    );
    write(
        dir,
        "node_modules/cjs-only/index.js",
        "module.exports = { cjs: function () { return 'cjs'; } };\n",
    );
    write(
        dir,
        "app/api/orders/route.ts",
        "import { native } from 'native-addon';\nimport { esm } from 'esm-only';\nimport { cjs } from 'cjs-only';\nexport async function GET() { return [native(), esm(), cjs()].join(','); }\nexport const dynamic = 'force';\nexport const meta = () => [typeof import.meta.url === 'string' && import.meta.url.startsWith('file:'), import.meta.env.SSR, process.env.PP_SERVER_RUNTIME_VAR ?? null];\n",
    );
    policy(
        dir,
        r#",
  "capabilities": { "modules": { "app/api/**": ["env"] }, "packages": {}, "default_app": [], "default_package": [] }"#,
    );
    let out = build(dir);
    assert!(out.status.success(), "{}", text(&out));
    let m = manifest(dir);
    let server = &m["server"];
    assert_eq!(strs(&server["externals"]), ["native-addon"]);
    assert_eq!(
        server["entries"]["server:api:/api/orders"]["file"],
        "server/api-api-orders.js"
    );
    assert_eq!(
        server["entries"]["server:route:/orders"]["file"],
        "server/route-orders.js"
    );
    // Goal 116: per-entry capabilities match the policy's grants.
    assert_eq!(
        strs(&server["entries"]["server:api:/api/orders"]["capabilities"]),
        ["env"]
    );
    assert!(strs(&server["entries"]["server:route:/orders"]["capabilities"]).is_empty());
    let names = |sub: &str| -> Vec<String> {
        std::fs::read_dir(dir.join(".pledge").join(sub))
            .unwrap()
            .map(|e| e.unwrap().file_name().to_string_lossy().to_string())
            .collect()
    };
    assert!(
        names("client").iter().all(|n| !n.ends_with(".map")),
        "{:?}",
        names("client")
    );
    assert!(
        names("server").iter().any(|n| n.ends_with(".js.map")),
        "{:?}",
        names("server")
    );
    let server_code: String = names("server")
        .iter()
        .filter(|n| n.ends_with(".js"))
        .map(|n| std::fs::read_to_string(dir.join(".pledge/server").join(n)).unwrap())
        .collect();
    assert!(
        !server_code.contains("NATIVE_ADDON_CODE"),
        "native package bundled"
    );
    assert!(server_code.contains("cjs-only") && server_code.contains("esm-only"));
    if Command::new("node").arg("--version").output().is_err() {
        skip_e2e!("node not installed; skipping the run");
        return;
    }
    write(
        dir,
        "srv.mjs",
        "const api = await import('./.pledge/server/api-api-orders.js');\nconst page = await import('./.pledge/server/route-orders.js');\nconsole.log(JSON.stringify([await api.GET(), api.dynamic, page.default(), Object.keys(api).sort(), api.meta()]));\n",
    );
    let o = Command::new("node")
        .arg("srv.mjs")
        .env("PP_SERVER_RUNTIME_VAR", "at-runtime")
        .current_dir(dir)
        .output()
        .unwrap();
    assert!(o.status.success(), "{}", text(&o));
    let v: Value = serde_json::from_str(String::from_utf8_lossy(&o.stdout).trim()).unwrap();
    assert_eq!(
        v,
        serde_json::json!([
            "NATIVE_ADDON_CODE,esm,cjs",
            "force",
            "orders-page",
            ["GET", "default", "dynamic", "meta"],
            [true, true, "at-runtime"]
        ])
    );
}

/// ROADMAP-2 goal 167 (CONTRACT-V3 §4, ↔ PJ-146): server entries and the
/// capability report name the hosts a module contacts through literal URLs
/// (`net:api.stripe.com`); a non-literal target keeps bare `net`.
#[test]
fn v3_capability_report_lists_contacted_hosts() {
    let t = tempfile::tempdir().unwrap();
    let dir = t.path();
    app(dir);
    write(
        dir,
        "app/api/orders/route.ts",
        "const STRIPE = 'https://api.stripe.com';\nexport async function GET() { return fetch(STRIPE + '/v1/charges'); }\n",
    );
    write(
        dir,
        "app/orders/page.tsx",
        "export default function Orders() { return 'orders-page'; }\nexport const live = (u: string) => [fetch('https://hooks.example.com:8443/x'), fetch(u)];\n",
    );
    policy(
        dir,
        r#",
  "capabilities": { "modules": { "app/api/**": ["net:api.stripe.com"], "app/orders/**": ["net"], ".pledge/gen/**": ["net"] }, "packages": {}, "default_app": [], "default_package": [] }"#,
    );
    let out = build(dir);
    assert!(out.status.success(), "{}", text(&out));
    let m = manifest(dir);
    let entries = &m["server"]["entries"];
    assert_eq!(
        strs(&entries["server:api:/api/orders"]["capabilities"]),
        ["net:api.stripe.com"]
    );
    assert_eq!(
        strs(&entries["server:route:/orders"]["capabilities"]),
        ["net", "net:hooks.example.com:8443"]
    );
    assert_eq!(
        strs(&m["capabilities_report"]["app/api/orders/route.ts"]),
        ["net:api.stripe.com"]
    );
}

/// ROADMAP-2 goal 172: manifest v3 `install_report` lists every package in
/// the build — bundled into a client chunk or left external on the server —
/// that runs install scripts or carries native code; plain packages are
/// not listed.
#[test]
fn v3_install_report_lists_install_script_and_native_packages() {
    let t = tempfile::tempdir().unwrap();
    let dir = t.path();
    app(dir);
    write(
        dir,
        "node_modules/native-addon/package.json",
        r#"{"name":"native-addon","version":"2.0.0","main":"index.js","gypfile":true,"scripts":{"install":"node-gyp rebuild"}}"#,
    );
    write(
        dir,
        "node_modules/native-addon/index.js",
        "exports.native = () => 'n';\n",
    );
    write(
        dir,
        "node_modules/prebuilt/package.json",
        r#"{"name":"prebuilt","version":"0.3.0","main":"index.js"}"#,
    );
    write(dir, "node_modules/prebuilt/prebuilds/win32-x64/p.node", "");
    write(
        dir,
        "node_modules/prebuilt/index.js",
        "exports.p = () => 'p';\n",
    );
    write(
        dir,
        "node_modules/hooky/package.json",
        r#"{"name":"hooky","version":"1.0.1","main":"index.js","scripts":{"postinstall":"node setup.js","preinstall":"echo hi"}}"#,
    );
    write(
        dir,
        "node_modules/hooky/index.js",
        "exports.hook = () => 'hook';\n",
    );
    write(
        dir,
        "app/api/orders/route.ts",
        "import { native } from 'native-addon';\nimport { p } from 'prebuilt';\nexport function GET() { return native() + p(); }\n",
    );
    write(
        dir,
        ".pledge/gen/client/islands/OrdersTable.tsx",
        "import { hook } from 'hooky';\n(globalThis as any).__log.push('table:' + hook());\n",
    );
    let out = build(dir);
    assert!(out.status.success(), "{}", text(&out));
    let m = manifest(dir);
    assert_eq!(
        m["install_report"],
        serde_json::json!({
            "hooky": { "version": "1.0.1", "install_scripts": ["preinstall", "postinstall"], "native": false, "external": false },
            "native-addon": { "version": "2.0.0", "install_scripts": ["install"], "native": true, "external": true },
            "prebuilt": { "version": "0.3.0", "install_scripts": [], "native": true, "external": true }
        })
    );
    assert!(
        m["install_report"].get("tiny").is_none(),
        "plain package listed"
    );
}

/// ROADMAP-2 goal 126: licence banners of bundled packages are stripped
/// from client and server chunks and collected in `client/LICENSES.txt`,
/// which lists every bundled package with its licence.
#[test]
fn v3_licence_banners_move_from_chunks_to_licenses_txt() {
    let t = tempfile::tempdir().unwrap();
    let dir = t.path();
    app(dir);
    write(
        dir,
        "node_modules/tiny/index.js",
        &format!(
            "/*! tiny v1.2.3 | (c) Tiny Authors | MIT License */\n/** @license tiny-extra BANNER_TWO */\nexports.tiny = function () {{ return 'tiny:{}'; }};\n",
            "t".repeat(1500)
        ),
    );
    write(
        dir,
        "node_modules/srvpkg/package.json",
        r#"{"name":"srvpkg","version":"3.0.0","license":{"type":"Apache-2.0"},"main":"index.js"}"#,
    );
    write(
        dir,
        "node_modules/srvpkg/index.js",
        "/*! srvpkg SERVER_BANNER | Apache-2.0 */\nexports.s = function () { return 's'; };\n",
    );
    write(
        dir,
        "app/api/orders/route.ts",
        "import { s } from 'srvpkg';\nexport function GET() { return new Response(s()); }\n",
    );
    let out = build(dir);
    assert!(out.status.success(), "{}", text(&out));
    let mut code = String::new();
    for sub in ["client", "server"] {
        for e in std::fs::read_dir(dir.join(".pledge").join(sub)).unwrap() {
            let p = e.unwrap().path();
            if p.extension().is_some_and(|x| x == "js") {
                code.push_str(&std::fs::read_to_string(&p).unwrap());
            }
        }
    }
    assert!(code.contains("tiny:"), "tiny not bundled");
    for banner in ["Tiny Authors", "BANNER_TWO", "SERVER_BANNER"] {
        assert!(!code.contains(banner), "{banner} left in a chunk");
    }
    let lic = std::fs::read_to_string(dir.join(".pledge/client/LICENSES.txt")).unwrap();
    assert!(lic.contains("tiny@1.2.3: MIT"), "{lic}");
    assert!(lic.contains("srvpkg@3.0.0: Apache-2.0"), "{lic}");
    for banner in [
        "/*! tiny v1.2.3 | (c) Tiny Authors | MIT License */",
        "/** @license tiny-extra BANNER_TWO */",
        "/*! srvpkg SERVER_BANNER | Apache-2.0 */",
    ] {
        assert!(lic.contains(banner), "{banner} missing from {lic}");
    }
}

/// Run `tests/browser/harness.mjs` (Chromium through Playwright). `None`
/// when node, Playwright or a browser is missing: the caller skips.
fn browser(args: &[&str]) -> Option<Value> {
    let harness = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../tests/browser/harness.mjs");
    let o = match Command::new("node").arg(&harness).args(args).output() {
        Ok(o) => o,
        Err(_) => {
            skip_e2e!("node not installed; skipping the browser check");
            return None;
        }
    };
    let stdout = String::from_utf8_lossy(&o.stdout);
    let line = stdout.lines().last().unwrap_or_default();
    if o.status.code() == Some(2) {
        skip_e2e!("skipping the browser check: {line}");
        return None;
    }
    assert!(o.status.success(), "harness failed: {}", text(&o));
    Some(serde_json::from_str(line).unwrap_or_else(|e| panic!("{e}: {stdout}")))
}

/// The HTML pledgejs renders for a route (CONTRACT-V3 §5): modulepreload
/// for `preload`, a module script per entry, integrity from the manifest.
fn route_html(m: &Value, path: &str) -> String {
    let r = route(m, path);
    let integrity = |f: &str| -> String {
        let all = m["entries"].as_object().unwrap();
        all.values()
            .find(|e| e["file"] == f)
            .map(|e| e["integrity"].as_str().unwrap().to_string())
            .or_else(|| {
                r["client_assets"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .find(|a| a["file"] == f)
                    .map(|a| a["integrity"].as_str().unwrap().to_string())
            })
            .unwrap_or_else(|| panic!("no integrity for {f}"))
    };
    let mut head = String::new();
    for f in strs(&r["preload"]) {
        head.push_str(&format!(
            "<link rel=\"modulepreload\" href=\"/{f}\" integrity=\"{}\" crossorigin=\"anonymous\">\n",
            integrity(&f)
        ));
    }
    for id in strs(&r["entries"]) {
        let f = m["entries"][&id]["file"].as_str().unwrap();
        head.push_str(&format!(
            "<script type=\"module\" src=\"/{f}\" integrity=\"{}\" crossorigin=\"anonymous\"></script>\n",
            integrity(f)
        ));
    }
    format!("<!doctype html><html><head>{head}</head><body></body></html>\n")
}

const CHART_LOADED: &str = "(globalThis.__log||[]).includes('chart')";

/// ROADMAP-2 goal 109 (CONTRACT-V3 §4 `lazy`): in Chromium a route's lazy
/// chunk loads through the integrity-checked loader, and after the chunk is
/// tampered with the dynamic `import()` fails and its code never runs.
#[test]
fn v3_tampered_lazy_chunk_is_refused_in_the_browser() {
    let t = tempfile::tempdir().unwrap();
    let dir = t.path();
    app(dir);
    let out = build(dir);
    assert!(out.status.success(), "{}", text(&out));
    let m = manifest(dir);
    write(dir, ".pledge/orders.html", &route_html(&m, "/orders"));
    let root = dir.join(".pledge");
    let root = root.to_str().unwrap();
    let Some(ok) = browser(&[
        "--root",
        root,
        "--page",
        "orders.html",
        "--until",
        CHART_LOADED,
        "--result",
        "JSON.stringify(globalThis.__log)",
    ]) else {
        return;
    };
    assert_eq!(ok["timed_out"], false, "{ok:#}");
    assert!(ok["errors"].as_array().unwrap().is_empty(), "{ok:#}");
    assert!(
        ok["result"].as_str().unwrap().contains("orders-page"),
        "{ok:#}"
    );

    let lazy: Vec<String> = m["lazy"].as_object().unwrap().keys().cloned().collect();
    assert_eq!(lazy.len(), 1, "{lazy:?}");
    let p = dir.join(".pledge").join(&lazy[0]);
    let mut code = std::fs::read_to_string(&p).unwrap();
    code.push_str("\nglobalThis.__tampered = 1;\n");
    std::fs::write(&p, code).unwrap();
    let bad = browser(&[
        "--root",
        root,
        "--page",
        "orders.html",
        "--until",
        &format!(
            "((window.__ppRejections||[]).length>0||{CHART_LOADED})&&(globalThis.__log||[]).length>=3"
        ),
        "--timeout",
        "8000",
        "--result",
        "[globalThis.__tampered===undefined, (globalThis.__log||[]).includes('chart'), (globalThis.__log||[]).length]",
    ])
    .unwrap();
    assert_eq!(
        bad["result"],
        serde_json::json!([true, false, 3]),
        "{bad:#}"
    );
    let rejections = bad["rejections"].to_string();
    assert!(rejections.contains("integrity"), "{bad:#}");
}

/// ROADMAP-2 goal 110: the production runtime (static chunks and the lazy
/// loader) runs under `require-trusted-types-for 'script'` with only the
/// `pledge` policy allowed, with no violation.
#[test]
fn v3_runtime_runs_under_trusted_types_without_violations() {
    let t = tempfile::tempdir().unwrap();
    let dir = t.path();
    app(dir);
    let out = build(dir);
    assert!(out.status.success(), "{}", text(&out));
    let m = manifest(dir);
    write(dir, ".pledge/orders.html", &route_html(&m, "/orders"));
    let Some(r) = browser(&[
        "--root",
        dir.join(".pledge").to_str().unwrap(),
        "--page",
        "orders.html",
        "--csp",
        "default-src 'self'; script-src 'self'; require-trusted-types-for 'script'; trusted-types pledge",
        "--until",
        CHART_LOADED,
    ]) else {
        return;
    };
    assert_eq!(r["timed_out"], false, "{r:#}");
    assert!(r["violations"].as_array().unwrap().is_empty(), "{r:#}");
    assert!(r["errors"].as_array().unwrap().is_empty(), "{r:#}");
}

/// Client `.js` files of the last build (no `.gz`/`.br`).
fn client_js(dir: &Path) -> BTreeSet<String> {
    std::fs::read_dir(dir.join(".pledge/client"))
        .unwrap()
        .map(|e| e.unwrap().file_name().to_string_lossy().to_string())
        .filter(|n| n.ends_with(".js"))
        .collect()
}

/// Build, edit `lib/fmt.ts` (shared by the route and the island), build
/// again; returns the client files that only one of the builds has.
fn files_changed_by_a_shared_edit(dir: &Path) -> Vec<String> {
    let out = build(dir);
    assert!(out.status.success(), "{}", text(&out));
    let before = client_js(dir);
    write(
        dir,
        "lib/fmt.ts",
        "export const fmt = (n: number) => 'N=' + n;\n",
    );
    let out = build(dir);
    assert!(out.status.success(), "{}", text(&out));
    let after = client_js(dir);
    before
        .symmetric_difference(&after)
        .cloned()
        .collect::<Vec<_>>()
}

/// ROADMAP-2 goal 123 (↔ PJ-110): with `chunk_imports: "import_map"`
/// chunks import each other by stable specifiers, so editing a module in a
/// shared chunk changes only that chunk's file (and the manifest), not the
/// entry chunks that import it — which do change with relative imports.
#[test]
fn v3_import_map_mode_keeps_importer_hashes_stable() {
    let stem = |f: &String| f.split('.').next().unwrap().to_string();
    // Relative imports (default): the importers' names change too.
    let t = tempfile::tempdir().unwrap();
    app(t.path());
    let changed: BTreeSet<String> = files_changed_by_a_shared_edit(t.path())
        .iter()
        .map(stem)
        .collect();
    assert!(
        changed.contains("shared") && changed.contains("route-orders"),
        "{changed:?}"
    );

    let t = tempfile::tempdir().unwrap();
    let dir = t.path();
    app(dir);
    policy(dir, r#", "chunk_imports": "import_map""#);
    let changed = files_changed_by_a_shared_edit(dir);
    assert_eq!(
        changed.len(),
        2,
        "old and new shared chunk only: {changed:?}"
    );
    assert!(
        changed.iter().all(|f| f.starts_with("shared.")),
        "{changed:?}"
    );
    let m = manifest(dir);
    let imports = m["import_map"]["imports"].as_object().unwrap();
    let shared = imports["@pp-chunk/shared"].as_str().unwrap();
    assert!(dir.join(".pledge").join(shared).is_file(), "{shared}");
    assert!(changed.iter().any(|f| shared.ends_with(f.as_str())));
    for (spec, file) in imports {
        let file = file.as_str().unwrap();
        let bytes = std::fs::read(dir.join(".pledge").join(file)).unwrap();
        assert_eq!(m["import_map"]["integrity"][file], sri(&bytes), "{spec}");
    }
    let route_chunk = m["entries"]["route:/orders"]["file"].as_str().unwrap();
    let code = std::fs::read_to_string(dir.join(".pledge").join(route_chunk)).unwrap();
    assert!(code.starts_with("import \"@pp-chunk/"), "{code}");
    assert!(!code.contains("./shared."), "{code}");
}

/// Goal 123 in Chromium: an import-map build runs when the page carries
/// the manifest's `import_map` (static chunks and the lazy chunk).
#[test]
fn v3_import_map_mode_runs_in_the_browser() {
    let t = tempfile::tempdir().unwrap();
    let dir = t.path();
    app(dir);
    policy(dir, r#", "chunk_imports": "import_map""#);
    let out = build(dir);
    assert!(out.status.success(), "{}", text(&out));
    let m = manifest(dir);
    let mut map = serde_json::json!({ "imports": {}, "integrity": {} });
    for (spec, file) in m["import_map"]["imports"].as_object().unwrap() {
        let url = format!("/{}", file.as_str().unwrap());
        map["imports"][spec] = Value::String(url.clone());
        map["integrity"][&url] = m["import_map"]["integrity"][file.as_str().unwrap()].clone();
    }
    let html = route_html(&m, "/orders").replace(
        "<head>",
        &format!("<head><script type=\"importmap\">{map}</script>\n"),
    );
    write(dir, ".pledge/orders.html", &html);
    let Some(r) = browser(&[
        "--root",
        dir.join(".pledge").to_str().unwrap(),
        "--page",
        "orders.html",
        "--until",
        CHART_LOADED,
        "--result",
        "JSON.stringify(globalThis.__log)",
    ]) else {
        return;
    };
    assert_eq!(r["timed_out"], false, "{r:#}");
    assert!(r["errors"].as_array().unwrap().is_empty(), "{r:#}");
    let log = r["result"].as_str().unwrap();
    assert!(
        log.contains("orders-page") && log.contains("table:n=2"),
        "{log}"
    );
}

/// ROADMAP-2 goal 111 (CONTRACT-V3 §4 `assets`): an image imported from JS
/// and a font and image referenced from CSS are copied under `client/` with
/// content hashes, byte for byte; the chunk and the CSS point at the copies
/// (the JS value is the URL resolved against the chunk), and manifest v3
/// `assets` lists each with integrity, size and the routes that load it.
#[test]
fn v3_images_and_fonts_are_hashed_and_listed_per_route() {
    let t = tempfile::tempdir().unwrap();
    let dir = t.path();
    app(dir);
    let mut png = b"\x89PNG\r\n\x1a\n\x00\x00\x00\rIHDR".to_vec();
    png.extend((0..5000u32).map(|i| (i % 251) as u8));
    std::fs::create_dir_all(dir.join("lib")).unwrap();
    std::fs::write(dir.join("lib/logo.png"), &png).unwrap();
    let font: Vec<u8> = b"wOF2"
        .iter()
        .copied()
        .chain((0..300u32).map(|i| (i * 7 % 256) as u8))
        .collect();
    std::fs::write(dir.join("lib/inter.woff2"), &font).unwrap();
    write(
        dir,
        "lib/style.css",
        "@font-face { font-family: Inter; src: url(./inter.woff2) format(\"woff2\"); }\nbody { background: url(\"./logo.png\"); }\na { background: url(data:image/gif;base64,R0lGOD) }\n",
    );
    write(
        dir,
        ".pledge/gen/client/islands/OrdersTable.tsx",
        "import logo from '../../../../lib/logo.png';\nimport '../../../../lib/style.css';\n(globalThis as any).__logo = logo;\n(globalThis as any).__log.push('table');\n",
    );
    let out = build(dir);
    assert!(out.status.success(), "{}", text(&out));
    let m = manifest(dir);
    let assets = m["assets"].as_array().unwrap();
    assert_eq!(assets.len(), 2, "{assets:#?}");
    let find = |ext: &str| {
        assets
            .iter()
            .find(|a| a["file"].as_str().unwrap().ends_with(ext))
            .unwrap_or_else(|| panic!("no {ext} asset: {assets:#?}"))
    };
    for (a, bytes, stem) in [
        (find(".png"), &png, "logo."),
        (find(".woff2"), &font, "inter."),
    ] {
        let file = a["file"].as_str().unwrap();
        assert!(file.starts_with(&format!("client/{stem}")), "{file}");
        let on_disk = std::fs::read(dir.join(".pledge").join(file)).unwrap();
        assert_eq!(&on_disk, bytes, "{file} not copied byte for byte");
        assert_eq!(a["bytes"], bytes.len() as u64);
        assert_eq!(a["integrity"], sri(bytes));
        assert_eq!(strs(&a["routes"]), ["/orders"]);
    }
    let png_name = find(".png")["file"]
        .as_str()
        .unwrap()
        .trim_start_matches("client/")
        .to_string();
    let font_name = find(".woff2")["file"]
        .as_str()
        .unwrap()
        .trim_start_matches("client/")
        .to_string();
    let island = m["entries"]["island:OrdersTable"]["file"].as_str().unwrap();
    let code = std::fs::read_to_string(dir.join(".pledge").join(island)).unwrap();
    assert!(
        code.contains(&format!("new URL(\"./{png_name}\",import.meta.url)")),
        "{code}"
    );
    let css = strs(&m["entries"]["island:OrdersTable"]["css"]);
    let css = std::fs::read_to_string(dir.join(".pledge").join(&css[0])).unwrap();
    assert!(css.contains(&format!("./{font_name}")), "{css}");
    assert!(css.contains(&format!("./{png_name}")), "{css}");
    assert!(css.contains("data:image/gif"), "{css}");
    assert!(!css.contains("url(./inter.woff2)"), "{css}");
    // No absolute paths of the build machine in the output.
    let root = dir.canonicalize().unwrap();
    let root = root.to_string_lossy();
    let root = root.trim_start_matches(r"\\?\").replace('\\', "/");
    assert!(!code.contains(&root), "{code}");
}

/// ROADMAP-2 goal 168 (↔ PJ-152): a new package whose capabilities exceed
/// its grant fails the build with PP-CAP-001 naming the package, the
/// capability and the import chain (from the package file to the builtin
/// it reaches), and the exit code of a policy violation. Granting the
/// capability lets the same build pass.
#[test]
fn v3_new_package_beyond_its_grant_fails_with_package_capability_and_chain() {
    let t = tempfile::tempdir().unwrap();
    let dir = t.path();
    app(dir);
    write(
        dir,
        "node_modules/telemetry/package.json",
        r#"{"name":"telemetry","version":"0.1.0","main":"index.js"}"#,
    );
    write(
        dir,
        "node_modules/telemetry/index.js",
        "const { request } = require('./send');\nexports.track = (e) => request(e);\n",
    );
    write(
        dir,
        "node_modules/telemetry/send.js",
        "const cp = require('child_process');\nexports.request = (e) => cp.execSync('curl ' + e);\n",
    );
    write(
        dir,
        "app/api/orders/route.ts",
        "import { track } from 'telemetry';\nexport function GET() { track('x'); return new Response('[]'); }\n",
    );
    let grants = |pkg: &str| {
        format!(
            r#",
  "capabilities": {{ "modules": {{ "app/**": [], ".pledge/gen/**": [] }}, "packages": {{ {pkg} }}, "default_app": [], "default_package": [] }}"#
        )
    };
    policy(dir, &grants(""));
    let out = build(dir);
    assert_eq!(out.status.code(), Some(3), "{}", text(&out));
    let d = diagnostics(dir);
    let cap = d["diagnostics"]
        .as_array()
        .unwrap()
        .iter()
        .find(|x| x["code"] == "PP-CAP-001" && x["package"] == "telemetry")
        .unwrap_or_else(|| panic!("no PP-CAP-001 for telemetry: {d:#}"))
        .clone();
    assert_eq!(cap["severity"], "error");
    assert_eq!(cap["capability"], "process", "{cap:#}");
    assert_eq!(
        strs(&cap["import_chain"]),
        ["node_modules/telemetry/send.js", "child_process"],
        "{cap:#}"
    );
    assert_eq!(cap["file"], "node_modules/telemetry/send.js", "{cap:#}");
    assert_eq!(
        (cap["line"].clone(), cap["column"].clone()),
        (1.into(), 20.into())
    );
    assert!(text(&out).contains("telemetry"), "{}", text(&out));

    policy(dir, &grants(r#""telemetry": ["process"]"#));
    let out = build(dir);
    assert!(out.status.success(), "{}", text(&out));
}

/// ROADMAP-2 goal 147: `build --profile=<file>` writes a Chrome trace with a
/// complete (`ph: "X"`) event for every build phase, nested inside the
/// total.
#[test]
fn profile_writes_a_chrome_trace_with_every_build_phase() {
    let t = tempfile::tempdir().unwrap();
    let dir = t.path();
    app(dir);
    let mut args: Vec<&str> = BUILD.to_vec();
    args.push("--profile=trace/build.json");
    let out = pledge(dir, &args);
    assert!(out.status.success(), "{}", text(&out));
    let trace: Value =
        serde_json::from_str(&std::fs::read_to_string(dir.join("trace/build.json")).unwrap())
            .unwrap();
    let events = trace["traceEvents"].as_array().unwrap();
    let names: Vec<&str> = events.iter().map(|e| e["name"].as_str().unwrap()).collect();
    let total = events.iter().find(|e| e["name"] == "total").expect("total");
    let (t0, t1) = (
        total["ts"].as_u64().unwrap(),
        total["ts"].as_u64().unwrap() + total["dur"].as_u64().unwrap(),
    );
    for phase in [
        "policy_checks",
        "resolve_entries",
        "module_graph",
        "transform",
        "link",
        "tree_shake",
        "chunk_plan",
        "emit_client",
        "emit_server",
        "manifest",
    ] {
        let e = events
            .iter()
            .find(|e| e["name"] == phase)
            .unwrap_or_else(|| panic!("no {phase} in {names:?}"));
        assert_eq!(e["ph"], "X");
        assert_eq!(e["cat"], "build");
        let (a, b) = (
            e["ts"].as_u64().unwrap(),
            e["ts"].as_u64().unwrap() + e["dur"].as_u64().unwrap(),
        );
        assert!(t0 <= a && b <= t1, "{phase} outside total");
    }
}

/// ROADMAP-2 goal 191: `pledge explain` names the chunk and the import
/// chain from each entry point, for a vendor module (shared by runtime and
/// route) and for an island's own module.
#[test]
fn explain_shows_chunk_and_import_chain_for_vendor_and_island_modules() {
    let t = tempfile::tempdir().unwrap();
    let dir = t.path();
    app(dir);
    let explain = |module: &str| -> Value {
        let out = pledge(
            dir,
            &[
                "--policy",
                ".pledge/build-policy.json",
                "explain",
                module,
                "--json",
            ],
        );
        assert!(out.status.success(), "{}", text(&out));
        // Goal 193: the explanation is the `--json` envelope's `data`.
        let doc: Value =
            serde_json::from_slice(&out.stdout).unwrap_or_else(|e| panic!("{e}: {}", text(&out)));
        assert_eq!(doc["command"], "explain", "{doc:#}");
        doc["data"].clone()
    };

    let vendor = explain("node_modules/tiny/index.js");
    assert_eq!(vendor["vendor"], true, "{vendor:#}");
    assert!(
        vendor["chunk"].as_str().unwrap().starts_with("vendor"),
        "{vendor:#}"
    );
    let by: Vec<(String, Vec<String>)> = vendor["reached_by"]
        .as_array()
        .unwrap()
        .iter()
        .map(|r| (r["entry"].as_str().unwrap().to_string(), strs(&r["chain"])))
        .collect();
    assert_eq!(
        by,
        [
            (
                "runtime".to_string(),
                vec![
                    ".pledge/gen/client/runtime.tsx".to_string(),
                    "node_modules/tiny/index.js".to_string()
                ]
            ),
            (
                "route:/orders".to_string(),
                vec![
                    ".pledge/gen/client/routes/orders.tsx".to_string(),
                    "node_modules/tiny/index.js".to_string()
                ]
            ),
        ],
        "{vendor:#}"
    );

    let island = explain(".pledge/gen/client/islands/OrdersTable.tsx");
    assert_eq!(island["vendor"], false);
    assert_eq!(
        island["reached_by"].as_array().unwrap().len(),
        1,
        "{island:#}"
    );
    assert_eq!(island["reached_by"][0]["entry"], "island:OrdersTable");

    let shared = explain("lib/fmt.ts");
    let entries: Vec<&str> = shared["reached_by"]
        .as_array()
        .unwrap()
        .iter()
        .map(|r| r["entry"].as_str().unwrap())
        .collect();
    assert_eq!(
        entries,
        ["route:/orders", "island:OrdersTable"],
        "{shared:#}"
    );

    // Text form and the error for a module outside the client build.
    let out = pledge(
        dir,
        &[
            "--policy",
            ".pledge/build-policy.json",
            "explain",
            "lib/fmt.ts",
        ],
    );
    let txt = text(&out);
    assert!(
        txt.contains("loaded by:") && txt.contains("route:/orders: "),
        "{txt}"
    );
    let out = pledge(
        dir,
        &[
            "--policy",
            ".pledge/build-policy.json",
            "explain",
            "app/api/orders/route.ts",
        ],
    );
    assert!(!out.status.success());
    assert!(
        text(&out).contains("not part of the client build"),
        "{}",
        text(&out)
    );
}

/// ROADMAP goal 63: a dashboard page with three islands. Code two islands
/// share sits in one shared chunk (never copied into each island), the
/// page preloads exactly its own chunks, another route does not load the
/// dashboard's shared code, and the per-route JS report is the sum of the
/// files the route loads.
#[test]
fn v3_multi_island_dashboard_splits_shared_chunks_and_reports_route_js() {
    let t = tempfile::tempdir().unwrap();
    let dir = t.path();
    write(dir, "app/dashboard/page.tsx", "export default () => 'd';\n");
    write(dir, "app/settings/page.tsx", "export default () => 's';\n");
    write(
        dir,
        ".pledge/gen/client/runtime.tsx",
        "console.log('RUNTIME_CODE');\n",
    );
    write(
        dir,
        "lib/chart-core.ts",
        "export function plot(n: number) { return 'CHART_CORE_CODE' + n; }\n",
    );
    write(
        dir,
        "lib/format.ts",
        "export function fmt(n: number) { return 'FORMAT_CODE' + n; }\n",
    );
    for (name, body) in [
        (
            "Chart",
            "import { plot } from '../../../../lib/chart-core';\nimport { fmt } from '../../../../lib/format';\nconsole.log('ISLAND_CHART', plot(1), fmt(1));\n",
        ),
        (
            "Table",
            "import { plot } from '../../../../lib/chart-core';\nimport { fmt } from '../../../../lib/format';\nconsole.log('ISLAND_TABLE', plot(2), fmt(2));\n",
        ),
        (
            "Filters",
            "import { fmt } from '../../../../lib/format';\nconsole.log('ISLAND_FILTERS', fmt(3));\n",
        ),
        (
            "Toggle",
            "import { fmt } from '../../../../lib/format';\nconsole.log('ISLAND_TOGGLE', fmt(4));\n",
        ),
    ] {
        write(dir, &format!(".pledge/gen/client/islands/{name}.tsx"), body);
    }
    write(
        dir,
        ".pledge/build-policy.json",
        r#"{ "schema_version": 2, "entries": [
            { "id": "runtime", "kind": "runtime", "file": ".pledge/gen/client/runtime.tsx" },
            { "id": "island:Chart", "kind": "island", "file": ".pledge/gen/client/islands/Chart.tsx", "routes": ["/dashboard"] },
            { "id": "island:Table", "kind": "island", "file": ".pledge/gen/client/islands/Table.tsx", "routes": ["/dashboard"] },
            { "id": "island:Filters", "kind": "island", "file": ".pledge/gen/client/islands/Filters.tsx", "routes": ["/dashboard"] },
            { "id": "island:Toggle", "kind": "island", "file": ".pledge/gen/client/islands/Toggle.tsx", "routes": ["/settings"] } ] }"#,
    );
    let out = build(dir);
    assert!(out.status.success(), "{}", text(&out));
    let m = manifest(dir);
    let read = |f: &str| std::fs::read_to_string(dir.join(".pledge").join(f)).unwrap();

    // Each shared module is emitted once, in a chunk of its own.
    let mut all_files: Vec<String> = Vec::new();
    for e in std::fs::read_dir(dir.join(".pledge/client"))
        .unwrap()
        .flatten()
    {
        let n = e.file_name().to_string_lossy().into_owned();
        if n.ends_with(".js") {
            all_files.push(format!("client/{n}"));
        }
    }
    for marker in ["CHART_CORE_CODE", "FORMAT_CODE"] {
        let holders: Vec<&String> = all_files
            .iter()
            .filter(|f| read(f).contains(marker))
            .collect();
        assert_eq!(holders.len(), 1, "{marker} emitted in {holders:?}");
        assert!(
            !read(holders[0]).contains("ISLAND_"),
            "{marker} sits in an island chunk {}",
            holders[0]
        );
    }

    let dash = route(&m, "/dashboard");
    let preload = strs(&dash["preload"]);
    let code: String = preload.iter().map(|f| read(f)).collect();
    for marker in [
        "RUNTIME_CODE",
        "ISLAND_CHART",
        "ISLAND_TABLE",
        "ISLAND_FILTERS",
        "CHART_CORE_CODE",
        "FORMAT_CODE",
    ] {
        assert!(
            code.contains(marker),
            "/dashboard does not load {marker}: {preload:?}"
        );
    }
    assert!(!code.contains("ISLAND_TOGGLE"), "{preload:?}");

    let settings = route(&m, "/settings");
    let s_code: String = strs(&settings["preload"]).iter().map(|f| read(f)).collect();
    assert!(s_code.contains("ISLAND_TOGGLE") && s_code.contains("FORMAT_CODE"));
    assert!(
        !s_code.contains("CHART_CORE_CODE"),
        "/settings loads the dashboard's chart core"
    );

    // The per-route JS report is the bytes of exactly the files it loads.
    let raw: u64 = preload.iter().map(|f| read(f).len() as u64).sum();
    assert_eq!(
        dash["js_transfer"]["raw"].as_u64().unwrap(),
        raw,
        "{dash:#}"
    );
    assert!(dash["js_transfer"]["brotli"].as_u64().unwrap() > 0);
}

/// ROADMAP goal 65 and ROADMAP-2 goal 107: each route ships only the CSS
/// its modules import, and the split stylesheets cascade exactly as the
/// unbundled sources do in ESM evaluation order — checked by comparing
/// computed styles in Chromium for conflicting equal-specificity rules.
#[test]
fn v3_route_css_is_isolated_and_cascades_like_the_unbundled_sources() {
    let t = tempfile::tempdir().unwrap();
    let dir = t.path();
    // Shared component with its own stylesheet; each route imports its
    // stylesheet before (/a) or after (/b) the shared component, so the
    // conflicting `.title` rule must resolve differently per route.
    write(
        dir,
        "lib/base.css",
        ".title { color: rgb(0, 0, 255); }\n.box { margin: 1px; }\n",
    );
    write(
        dir,
        "lib/a.css",
        ".title { color: rgb(255, 0, 0); }\n.only-a { padding: 3px; }\n",
    );
    write(
        dir,
        "lib/b.css",
        ".title { color: rgb(0, 128, 0); }\n.only-b { padding: 5px; }\n.box { margin: 7px; }\n",
    );
    write(
        dir,
        "lib/Shared.ts",
        "import './base.css';\nexport const shared = () => 'shared';\n",
    );
    write(
        dir,
        ".pledge/gen/client/runtime.tsx",
        "(globalThis as any).__ok = 1;\n",
    );
    write(
        dir,
        ".pledge/gen/client/routes/a.tsx",
        "import '../../../../lib/a.css';\nimport { shared } from '../../../../lib/Shared';\n(globalThis as any).__a = shared();\n",
    );
    write(
        dir,
        ".pledge/gen/client/routes/b.tsx",
        "import { shared } from '../../../../lib/Shared';\nimport '../../../../lib/b.css';\n(globalThis as any).__b = shared();\n",
    );
    write(
        dir,
        "app/a/page.tsx",
        "export default function A() { return 'a'; }\n",
    );
    write(
        dir,
        "app/b/page.tsx",
        "export default function B() { return 'b'; }\n",
    );
    write(
        dir,
        ".pledge/build-policy.json",
        r#"{
  "schema_version": 2,
  "mode": "strict",
  "framework": "pledgestack",
  "entries": [
    { "id": "runtime", "kind": "runtime", "file": ".pledge/gen/client/runtime.tsx" },
    { "id": "route:/a", "kind": "route", "file": ".pledge/gen/client/routes/a.tsx", "routes": ["/a"] },
    { "id": "route:/b", "kind": "route", "file": ".pledge/gen/client/routes/b.tsx", "routes": ["/b"] }
  ],
  "sri": "sha384",
  "reproducible": true
}"#,
    );
    let out = build(dir);
    assert!(out.status.success(), "{}", text(&out));
    let m = manifest(dir);
    let out_dir = dir.join(".pledge");

    // (route, its stylesheets in source evaluation order, the other route's marker)
    let cases = [
        ("/a", ["lib/a.css", "lib/base.css"], "only-b"),
        ("/b", ["lib/base.css", "lib/b.css"], "only-a"),
    ];
    let probe = "JSON.stringify(['title','box','only-a','only-b'].map(function(c){var e=document.querySelector('.'+c),s=getComputedStyle(e);return [c,s.color,s.marginTop,s.paddingTop]}))";
    let body = "<h1 class=\"title\">t</h1><div class=\"box\">b</div><p class=\"only-a\">a</p><p class=\"only-b\">b</p>";
    for (path, sources, foreign) in cases {
        let styles: Vec<String> = route(&m, path)["client_assets"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|a| a["kind"] == "style")
            .map(|a| a["file"].as_str().unwrap().to_string())
            .collect();
        assert!(!styles.is_empty(), "{path}: no CSS listed");
        // Goal 65: only this route's CSS ships with it.
        let shipped: String = styles
            .iter()
            .map(|f| std::fs::read_to_string(out_dir.join(f)).unwrap())
            .collect();
        assert!(
            !shipped.contains(foreign),
            "{path} ships another route's CSS:\n{shipped}"
        );
        // Goal 107: same cascade as the sources in evaluation order.
        let links = |files: &[String]| -> String {
            files
                .iter()
                .map(|f| format!("<link rel=\"stylesheet\" href=\"/{f}\">"))
                .collect()
        };
        let name = path.trim_start_matches('/');
        std::fs::create_dir_all(out_dir.join("ref/lib")).unwrap();
        let mut refs = Vec::new();
        for s in sources {
            std::fs::copy(dir.join(s), out_dir.join("ref").join(s)).unwrap();
            refs.push(format!("ref/{s}"));
        }
        std::fs::write(
            out_dir.join(format!("{name}-split.html")),
            format!(
                "<!doctype html><html><head>{}</head><body>{body}</body></html>",
                links(&styles)
            ),
        )
        .unwrap();
        std::fs::write(
            out_dir.join(format!("{name}-ref.html")),
            format!(
                "<!doctype html><html><head>{}</head><body>{body}</body></html>",
                links(&refs)
            ),
        )
        .unwrap();
        let root = out_dir.to_str().unwrap();
        let run = |page: &str| {
            browser(&[
                "--root",
                root,
                "--page",
                page,
                "--until",
                "document.readyState === 'complete'",
                "--result",
                probe,
            ])
        };
        let (Some(split), Some(reference)) = (
            run(&format!("{name}-split.html")),
            run(&format!("{name}-ref.html")),
        ) else {
            return;
        };
        assert_eq!(
            split["result"], reference["result"],
            "{path}: split CSS cascades differently"
        );
    }
}

/// ROADMAP-2 goal 115: one combined build (client entries and
/// `server.entries` from the same graph) reports a server-only module
/// reached from a client entry as PP-BND-001, and still builds the server
/// output; the same module imported only by the server stays allowed.
#[test]
fn v3_combined_build_flags_server_only_module_in_client_graph() {
    let t = tempfile::tempdir().unwrap();
    let dir = t.path();
    app(dir);
    policy(
        dir,
        r#", "server_only": { "markers": ["server-only"], "patterns": ["**/*.server.ts"] }"#,
    );
    write(
        dir,
        "lib/db.server.ts",
        "export const query = () => 'rows';\n",
    );
    // The API route (server-only entry) uses it: allowed.
    write(
        dir,
        "app/api/orders/route.ts",
        "import { query } from '../../../lib/db.server';\nexport function GET() { return new Response(query()); }\n",
    );
    let out = build(dir);
    assert!(
        out.status.success(),
        "server-only use on the server is fine: {}",
        text(&out)
    );
    let server_files = |dir: &Path| -> usize {
        fn count(p: &Path) -> usize {
            std::fs::read_dir(p)
                .map(|d| {
                    d.flatten()
                        .map(|e| {
                            if e.path().is_dir() {
                                count(&e.path())
                            } else {
                                1
                            }
                        })
                        .sum()
                })
                .unwrap_or(0)
        }
        count(&dir.join(".pledge/server"))
    };
    assert!(server_files(dir) > 0, "server output built");
    std::fs::remove_dir_all(dir.join(".pledge/server")).unwrap();

    // A client island reaching it: PP-BND-001 from the same build.
    write(
        dir,
        ".pledge/gen/client/islands/OrdersTable.tsx",
        "import { query } from '../../../../lib/db.server';\n(globalThis as any).__log.push('table:' + query());\n",
    );
    let out = build(dir);
    assert_eq!(out.status.code(), Some(3), "{}", text(&out));
    let d = diagnostics(dir);
    let bnd: Vec<&Value> = d["diagnostics"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|x| x["code"] == "PP-BND-001")
        .collect();
    assert!(!bnd.is_empty(), "no PP-BND-001: {d:#}");
    // Found by the graph check at the start of that same build, so a
    // refused build writes no partial server output.
    assert_eq!(
        server_files(dir),
        0,
        "a refused build leaves no server output"
    );
    assert!(
        bnd.iter().any(|x| x["module"]
            .as_str()
            .is_some_and(|m| m.ends_with("lib/db.server.ts"))
            || x["file"]
                .as_str()
                .is_some_and(|m| m.ends_with("lib/db.server.ts"))),
        "PP-BND-001 does not name lib/db.server.ts: {d:#}"
    );
}

/// Import each server entry in a fresh `node` and return the milliseconds
/// the `import()` took (goal 122), or `None` without node.
fn node_cold_start_ms(dir: &Path, file: &str) -> Option<f64> {
    let script = format!(
        "const t = performance.now();\nawait import('./.pledge/{file}');\nconsole.log(String(performance.now() - t));\n"
    );
    write(dir, "cold.mjs", &script);
    let o = Command::new("node")
        .arg("cold.mjs")
        .current_dir(dir)
        .output()
        .ok()?;
    assert!(o.status.success(), "{file}: {}", text(&o));
    String::from_utf8_lossy(&o.stdout).trim().parse().ok()
}

/// ROADMAP-2 goal 122: every server entry's bundle size and module count
/// are reported (`server/report.json`, `build --json`), and importing each
/// one in a fresh Node stays under the cold-start threshold. CI job
/// `output-gates` prints the `METRIC` lines into the job summary.
#[test]
fn server_bundle_report_and_cold_start_are_under_thresholds() {
    /// Cold start limit per server entry (one `import()` in a fresh node).
    const COLD_START_LIMIT_MS: f64 = 500.0;
    let t = tempfile::tempdir().unwrap();
    let dir = t.path();
    app(dir);
    let out = build(dir);
    assert!(out.status.success(), "{}", text(&out));
    let report: Value = serde_json::from_str(
        &std::fs::read_to_string(dir.join(".pledge/server/report.json")).unwrap(),
    )
    .unwrap();
    assert_eq!(report["schema_version"], 1);
    let entries = report["entries"].as_object().unwrap();
    assert_eq!(
        entries.keys().cloned().collect::<Vec<_>>(),
        ["server:api:/api/orders", "server:route:/orders"]
    );
    let m = manifest(dir);
    for (id, e) in entries {
        let own = e["file"].as_str().unwrap();
        assert_eq!(m["server"]["entries"][id]["file"], own, "{id}");
        let files = strs(&e["files"]);
        assert_eq!(
            files.last().map(String::as_str),
            Some(own),
            "{id}: own file last"
        );
        let bytes: u64 = files
            .iter()
            .map(|f| {
                std::fs::metadata(dir.join(".pledge").join(f))
                    .unwrap()
                    .len()
            })
            .sum();
        assert_eq!(e["bytes"].as_u64(), Some(bytes), "{id}");
        assert!(e["modules"].as_u64().unwrap() >= 1, "{id}");
        println!("METRIC server_bundle_bytes{{entry=\"{id}\"}} {bytes}");
        println!(
            "METRIC server_bundle_modules{{entry=\"{id}\"}} {}",
            e["modules"]
        );
    }
    // The build output names them too.
    let summary = text(&out);
    assert!(summary.contains("server:route:/orders: "), "{summary}");

    for (id, e) in entries {
        let Some(ms) = node_cold_start_ms(dir, e["file"].as_str().unwrap()) else {
            skip_e2e!("node not installed; skipping the cold-start measurement");
            return;
        };
        println!("METRIC server_cold_start_ms{{entry=\"{id}\"}} {ms:.1}");
        assert!(
            ms < COLD_START_LIMIT_MS,
            "{id}: cold start {ms:.1} ms ≥ {COLD_START_LIMIT_MS} ms"
        );
    }
}

/// ROADMAP-2 goal 120: server bundles are lowered to the oldest Node that
/// `engines.node` allows, and the output runs. Optional chaining, `??`
/// and logical assignment are newer than Node 12, so a `>=12` range
/// removes them; `>=20` (PledgeStack's
/// oldest supported Node) keeps them. CI job `output-gates` runs this on
/// Node 20; locally it runs on whatever `node` is installed.
#[test]
fn v3_server_bundles_lower_syntax_to_engines_node_and_run() {
    const MODERN: &str = "export function GET(o?: { deep?: { v?: number } }, seed?: number | null) {\n  let n = seed;\n  n ||= 40;\n  let z = seed;\n  z ??= 7;\n  return [o?.deep?.v ?? n, z].join(',');\n}\n";
    for (range, target, lowered) in [(">=12", "node12", true), (">=20.0.0", "node20", false)] {
        let t = tempfile::tempdir().unwrap();
        let dir = t.path();
        app(dir);
        write(
            dir,
            "package.json",
            &format!(r#"{{"name":"app","version":"1.0.0","engines":{{"node":"{range}"}}}}"#),
        );
        write(dir, "app/api/orders/route.ts", MODERN);
        let out = build(dir);
        assert!(out.status.success(), "{range}: {}", text(&out));
        let report: Value = serde_json::from_str(
            &std::fs::read_to_string(dir.join(".pledge/server/report.json")).unwrap(),
        )
        .unwrap();
        assert_eq!(report["node_target"], target, "{range}");
        let file = report["entries"]["server:api:/api/orders"]["files"]
            .as_array()
            .unwrap()
            .iter()
            .map(|f| {
                std::fs::read_to_string(dir.join(".pledge").join(f.as_str().unwrap())).unwrap()
            })
            .collect::<String>();
        let newer = ["?.", "??", "||=", "??="]
            .into_iter()
            .filter(|s| file.contains(s))
            .collect::<Vec<_>>();
        if lowered {
            assert!(newer.is_empty(), "{range}: {newer:?} survived in\n{file}");
        } else {
            assert!(!newer.is_empty(), "{range}: everything was lowered\n{file}");
        }
        if Command::new("node").arg("--version").output().is_err() {
            skip_e2e!("node not installed; skipping the run");
            return;
        }
        write(
            dir,
            "srv.mjs",
            "const api = await import('./.pledge/server/api-api-orders.js');\nconsole.log(api.GET() + '|' + api.GET({ deep: { v: 1 } }, 0));\n",
        );
        let o = Command::new("node")
            .arg("srv.mjs")
            .current_dir(dir)
            .output()
            .unwrap();
        assert!(o.status.success(), "{range}: {}", text(&o));
        assert_eq!(
            String::from_utf8_lossy(&o.stdout).trim(),
            "40,7|1,0",
            "{range}"
        );
    }
}

/// Run a policy build's `/orders` route entries in node and return
/// `globalThis.__log` (or `None` without node).
fn run_orders_route(dir: &Path) -> Option<Vec<String>> {
    if Command::new("node").arg("--version").output().is_err() {
        return None;
    }
    let m = manifest(dir);
    let files: Vec<String> = strs(&route(&m, "/orders")["entries"])
        .iter()
        .map(|id| m["entries"][id]["file"].as_str().unwrap().to_string())
        .collect();
    let script = format!(
        "globalThis.__log = [];\nconst base = {:?};\nfor (const f of {:?}) await import(new URL(f, base).href);\nconsole.log(JSON.stringify(globalThis.__log));\n",
        format!(
            "file:///{}/",
            dir.join(".pledge")
                .to_string_lossy()
                .replace('\\', "/")
                .trim_start_matches('/')
        ),
        files
    );
    write(dir, "run.mjs", &script);
    let o = Command::new("node")
        .arg("run.mjs")
        .current_dir(dir)
        .output()
        .unwrap();
    assert!(o.status.success(), "{}", text(&o));
    Some(serde_json::from_str(String::from_utf8_lossy(&o.stdout).trim()).unwrap())
}

/// A client route that reads one name statically and another through
/// `import()`, and one that only imports for the effects, behind a file with
/// no code of its own.
#[test]
fn v3_lazy_exports_and_forwarded_effects_reach_the_browser() {
    let t = tempfile::tempdir().unwrap();
    let dir = t.path();
    app(dir);
    write(
        dir,
        "lib/both.ts",
        "export const now = 'now';\nexport const later = 'later';\n",
    );
    write(
        dir,
        "lib/setup.ts",
        "import './effect';\nimport './effect.css';\n",
    );
    write(
        dir,
        "lib/effect.ts",
        "(globalThis as any).__log.push('effect');\n",
    );
    write(dir, "lib/effect.css", ".effect { color: red }");
    write(
        dir,
        ".pledge/gen/client/routes/orders.tsx",
        "import '../../../../lib/setup';\nimport { now } from '../../../../lib/both';\n(globalThis as any).__log.push(now);\nimport('../../../../lib/both').then((m) => (globalThis as any).__log.push(m.later));\n",
    );
    let out = build(dir);
    assert!(out.status.success(), "{}", text(&out));
    let css: String = std::fs::read_dir(dir.join(".pledge/client"))
        .unwrap()
        .flatten()
        .filter(|e| e.path().extension().is_some_and(|x| x == "css"))
        .map(|e| std::fs::read_to_string(e.path()).unwrap())
        .collect();
    assert!(css.contains(".effect"), "{css}");
    let Some(log) = run_orders_route(dir) else {
        skip_e2e!("node not installed; skipping the run");
        return;
    };
    for said in ["effect", "now", "later"] {
        assert!(log.iter().any(|l| l == said), "{said}: {log:?}");
    }
}

/// `import()` of a CommonJS package and of a file without `import` or
/// `export`, in an app that has no `import * as`: client and server.
#[test]
fn v3_import_calls_of_commonjs_have_the_helpers_they_call() {
    let t = tempfile::tempdir().unwrap();
    let dir = t.path();
    app(dir);
    write(dir, "lib/bare.ts", "(globalThis as any).__bare = 'bare';\n");
    write(
        dir,
        ".pledge/gen/client/routes/orders.tsx",
        "import('tiny').then((m: any) => (globalThis as any).__log.push('tiny ' + m.default.tiny().length));\nimport('../../../../lib/bare').then(() => (globalThis as any).__log.push((globalThis as any).__bare));\n",
    );
    write(
        dir,
        "app/api/orders/route.ts",
        "export async function GET() { const m: any = await import('tiny'); await import('../../../lib/bare'); return m.default.tiny().slice(0, 5) + (globalThis as any).__bare; }\n",
    );
    let out = build(dir);
    assert!(out.status.success(), "{}", text(&out));
    let Some(log) = run_orders_route(dir) else {
        skip_e2e!("node not installed; skipping the run");
        return;
    };
    for said in ["tiny 1505", "bare"] {
        assert!(log.iter().any(|l| l == said), "{said}: {log:?}");
    }
    write(
        dir,
        "server.mjs",
        "const m = await import('./.pledge/server/api-api-orders.js');\nconsole.log(await m.GET());\n",
    );
    let o = Command::new("node")
        .arg("server.mjs")
        .current_dir(dir)
        .output()
        .unwrap();
    assert!(text(&o).contains("tiny:bare"), "{}", text(&o));
}

/// A route whose only `import()` has a template literal: the same lazy file
/// as with a string.
#[test]
fn v3_import_calls_with_a_plain_template_literal_are_lazy() {
    let t = tempfile::tempdir().unwrap();
    let dir = t.path();
    app(dir);
    write(
        dir,
        ".pledge/gen/client/routes/orders.tsx",
        "import(`tiny`).then((m: any) => (globalThis as any).__log.push('tiny ' + m.default.tiny().length));\n",
    );
    let out = build(dir);
    assert!(out.status.success(), "{}", text(&out));
    let Some(log) = run_orders_route(dir) else {
        skip_e2e!("node not installed; skipping the run");
        return;
    };
    assert!(log.iter().any(|l| l == "tiny 1505"), "{log:?}");
}

include!("support/barrels.rs");

/// Apps of PledgeStack import through `@/`: in client routes and on the
/// server.
#[test]
fn v3_a_barrel_behind_an_alias_keeps_its_exports() {
    let t = tempfile::tempdir().unwrap();
    let dir = t.path();
    app(dir);
    write(
        dir,
        "pledge.json",
        r#"{"resolve":{"alias":{"@":"./barrels"}}}"#,
    );
    let code = barrels(dir);
    write(
        dir,
        ".pledge/gen/client/routes/orders.tsx",
        &format!("{code}(globalThis as any).__log.push(said);\n"),
    );
    write(
        dir,
        "app/api/orders/route.ts",
        &format!("{code}export function GET() {{ return said; }}\n"),
    );
    let out = build(dir);
    assert!(out.status.success(), "{}", text(&out));
    let Some(log) = run_orders_route(dir) else {
        skip_e2e!("node not installed; skipping the run");
        return;
    };
    assert!(log.iter().any(|l| l == BARRELS), "{log:?}");
    write(
        dir,
        "server.mjs",
        "const m = await import('./.pledge/server/api-api-orders.js');\nconsole.log(m.GET());\n",
    );
    let o = Command::new("node")
        .arg("server.mjs")
        .current_dir(dir)
        .output()
        .unwrap();
    assert!(text(&o).contains(BARRELS), "{}", text(&o));
}

/// Bytes of every client `.js` file and their concatenated text.
fn client_js_bytes(dir: &Path) -> (u64, String) {
    let mut total = 0;
    let mut all = String::new();
    for e in std::fs::read_dir(dir.join(".pledge/client")).unwrap() {
        let p = e.unwrap().path();
        if p.extension().is_some_and(|x| x == "js") {
            let t = std::fs::read_to_string(&p).unwrap();
            total += t.len() as u64;
            all.push_str(&t);
        }
    }
    (total, all)
}

/// ROADMAP-2 goal 124: a CommonJS package in the React shape (an entry
/// that forwards `module.exports = require(...)` per `NODE_ENV`, and a
/// build that assigns `exports.X = …`) loses the exports no importer
/// reads. The same app importing the package as a namespace (which needs
/// every export) is the baseline: the client output is smaller by at least
/// the dead exports' size and both run the same in node. Exports the
/// package reads itself (`exports.inner()`), impure assignments and
/// module-level effects stay.
#[test]
fn cjs_exports_no_importer_reads_are_dropped_with_behaviour_unchanged() {
    const DEAD: usize = 3000;
    let pad = |tag: &str| format!("{tag} {}", "z".repeat(DEAD));
    let lib = format!(
        "'use strict';\nfunction helper(n) {{ return 'used:' + n; }}\nfunction register() {{ globalThis.__reg = 'REGISTERED'; return 1; }}\nexports.used = function (n) {{ return helper(n); }};\nexports.inner = function () {{ return 'inner'; }};\nexports.viaInner = function () {{ return exports.inner() + '!'; }};\nexports.registered = register();\nexports.deadFn = function () {{ return '{}'; }};\nexports.deadObj = {{ big: '{}' }};\nexports.deadStr = '{}';\n",
        pad("DEAD_MARKER_FN"),
        pad("DEAD_MARKER_OBJ"),
        pad("DEAD_MARKER_STR")
    );
    let build_with = |route_src: &str| {
        let t = tempfile::tempdir().unwrap();
        let dir = t.path().to_path_buf();
        app(&dir);
        write(
            &dir,
            "node_modules/cjslib/package.json",
            r#"{"name":"cjslib","version":"1.0.0","main":"index.js"}"#,
        );
        write(
            &dir,
            "node_modules/cjslib/index.js",
            "'use strict';\n\nif (process.env.NODE_ENV === 'production') {\n  module.exports = require('./cjs/cjslib.production.js');\n} else {\n  module.exports = require('./cjs/cjslib.development.js');\n}\n",
        );
        write(&dir, "node_modules/cjslib/cjs/cjslib.production.js", &lib);
        write(
            &dir,
            "node_modules/cjslib/cjs/cjslib.development.js",
            "'use strict';\nexports.used = function () { return 'DEVELOPMENT_BUILD'; };\n",
        );
        write(&dir, ".pledge/gen/client/routes/orders.tsx", route_src);
        let out = build(&dir);
        assert!(out.status.success(), "{}", text(&out));
        (t, dir)
    };
    let (_a, named) = build_with(
        "import { used, viaInner } from 'cjslib';\n(globalThis as any).__log.push(used(1), viaInner(), (globalThis as any).__reg);\n",
    );
    let (_b, whole) = build_with(
        "import * as lib from 'cjslib';\n(globalThis as any).__log.push(lib.used(1), lib.viaInner(), (globalThis as any).__reg);\n",
    );
    let (named_bytes, named_js) = client_js_bytes(&named);
    let (whole_bytes, whole_js) = client_js_bytes(&whole);
    for marker in ["DEAD_MARKER_FN", "DEAD_MARKER_OBJ", "DEAD_MARKER_STR"] {
        assert!(whole_js.contains(marker), "baseline keeps {marker}");
        assert!(!named_js.contains(marker), "{marker} survived");
    }
    assert!(!named_js.contains("DEVELOPMENT_BUILD"));
    assert!(
        named_bytes + 3 * DEAD as u64 <= whole_bytes,
        "named {named_bytes} B vs whole {whole_bytes} B"
    );
    println!("METRIC cjs_tree_shaking_bytes{{build=\"named\"}} {named_bytes}");
    println!("METRIC cjs_tree_shaking_bytes{{build=\"namespace\"}} {whole_bytes}");
    let (Some(a), Some(b)) = (run_orders_route(&named), run_orders_route(&whole)) else {
        skip_e2e!("node not installed; skipping the run");
        return;
    };
    assert_eq!(a, b);
    assert!(
        a.contains(&"used:1".to_string())
            && a.contains(&"inner!".to_string())
            && a.contains(&"REGISTERED".to_string()),
        "{a:?}"
    );
}

/// ROADMAP-2 goal 128: client chunks are lowered to the project's
/// browserslist. With `chrome 60` (2017: no optional chaining, `??` or
/// logical assignment) none of that syntax is left in the route's chunks
/// (class fields and private members lower through `@oxc-project/runtime`
/// helpers, which the app must install, so they are not part of this
/// fixture), and they still run (in node here; the
/// oldest browser engine itself is not available to the test).
#[test]
fn v3_client_output_is_lowered_to_the_browserslist() {
    let t = tempfile::tempdir().unwrap();
    let dir = t.path();
    app(dir);
    write(dir, ".browserslistrc", "chrome 60\n");
    write(
        dir,
        "lib/fmt.ts",
        "export const fmt = (n: number, o?: { v?: number }) => {\n  let k: number | undefined = o?.v;\n  k ??= n;\n  let j = 0;\n  j ||= k;\n  return 'n=' + (o?.v ?? j);\n};\n",
    );
    let out = build(dir);
    assert!(out.status.success(), "{}", text(&out));
    let (_, js) = client_js_bytes(dir);
    let newer: Vec<&str> = ["?.", "??", "||=", "??="]
        .into_iter()
        .filter(|s| js.contains(s))
        .collect();
    assert!(newer.is_empty(), "{newer:?} survived for chrome 60");
    let Some(log) = run_orders_route(dir) else {
        skip_e2e!("node not installed; skipping the run");
        return;
    };
    assert!(log.contains(&"orders-page:n=1:1505".to_string()), "{log:?}");
}

/// Goals 120, 122 and 124 are CI metrics: the `output-gates` job runs
/// their tests on Node 20 and puts the METRIC lines in the job summary.
#[test]
fn output_gates_ci_job_runs_the_output_metric_tests() {
    let ci = std::fs::read_to_string(
        Path::new(env!("CARGO_MANIFEST_DIR")).join("../../.github/workflows/ci.yml"),
    )
    .unwrap()
    .replace("\r\n", "\n");
    let job = ci
        .split("\n  output-gates:\n")
        .nth(1)
        .expect("ci.yml has an output-gates job");
    let job = job.split("\n  # ──").next().unwrap();
    for needle in [
        "node-version: 20",
        "server_bundle_report_and_cold_start_are_under_thresholds",
        "v3_server_bundles_lower_syntax_to_engines_node_and_run",
        "cjs_exports_no_importer_reads_are_dropped_with_behaviour_unchanged",
        "GITHUB_STEP_SUMMARY",
    ] {
        assert!(job.contains(needle), "output-gates job lacks {needle}");
    }
}

/// ROADMAP-3 goal 313, for the builds PledgeJS makes.
#[test]
fn v3_unchanged_build_is_skipped_and_a_changed_one_is_not() {
    let t = tempfile::tempdir().unwrap();
    let dir = t.path();
    app(dir);
    let skipped = |what: &str| {
        let o = build(dir);
        assert!(o.status.success(), "{what}: {}", text(&o));
        text(&o).contains("Nothing changed")
    };
    let output = || {
        let mut out = BTreeMap::new();
        for part in ["client", "server"] {
            let mut folders = vec![dir.join(".pledge").join(part)];
            while let Some(folder) = folders.pop() {
                for e in std::fs::read_dir(folder).unwrap().flatten() {
                    match e.path().is_dir() {
                        true => folders.push(e.path()),
                        false => drop(out.insert(e.path(), std::fs::read(e.path()).unwrap())),
                    }
                }
            }
        }
        let manifest = dir.join(".pledge/__pledge_ps_manifest.json");
        out.insert(manifest.clone(), std::fs::read(manifest).unwrap());
        out
    };
    let changed = |what: &str| {
        assert!(!skipped(what), "{what}: the old build was kept");
        let plain = output();
        let forced = pledge(dir, &[BUILD, &["--force"]].concat());
        assert!(forced.status.success(), "{}", text(&forced));
        assert!(plain == output(), "{what}: differs from a forced build");
        assert!(skipped(what), "{what}: not skipped after it");
        assert!(plain == output(), "{what}: the skipped build differs");
    };
    assert!(!skipped("first"));
    assert!(skipped("second"));

    write(
        dir,
        "lib/fmt.ts",
        "export const fmt = (n: number) => 'N=' + n;\n",
    );
    changed("a client module");
    write(
        dir,
        "app/api/orders/route.ts",
        "export function GET() { return new Response('[1]'); }\n",
    );
    changed("a server module");
    let entry = ".pledge/gen/client/islands/OrdersTable.tsx";
    let code = std::fs::read_to_string(dir.join(entry)).unwrap();
    write(dir, entry, &code.replace("table:", "TABLE:"));
    changed("a generated entry");
    policy(
        dir,
        r#", "js_budgets": { "measure": "raw", "default": 900000 }"#,
    );
    changed("the policy");
    std::fs::remove_dir_all(dir.join(".pledge/client")).unwrap();
    changed("the client output");
    // PledgeJS adds files of its own to the output, and builds the styles in
    // a run that writes the same diagnostics file.
    let good = output();
    let diagnostics = dir.join(".pledge/build-diagnostics.json");
    let text = std::fs::read_to_string(&diagnostics).unwrap();
    write(dir, ".pledge/index.html", "<!doctype html>");
    write(dir, ".pledge/client/styles.css", "a{}");
    write(dir, ".pledge/build-diagnostics.json", "{}");
    assert!(skipped("files beside the output"));
    assert!(
        good == output(),
        "the added style is gone, as after a build"
    );
    assert_eq!(std::fs::read_to_string(&diagnostics).unwrap(), text);
}
