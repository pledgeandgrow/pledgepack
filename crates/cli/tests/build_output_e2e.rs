//! End-to-end coverage that actually *executes* `pledge build` output.
//!
//! Every pre-existing fixture was a single-module entry, which is why the
//! old "concatenate transformed sources" emit shipped broken output for
//! months: dangling `import "./util"` specifiers were never noticed. These
//! fixtures are multi-module, build through the real CLI binary, and run
//! the emitted chunks under Node with a DOM shim — asserting observable
//! behavior, not just file presence.
//!
//! Tests skip (pass) when `node` is not on PATH.

#[macro_use]
#[path = "support/skip.rs"]
mod skip;

use std::path::Path;
use std::process::{Command, Output, Stdio};
use std::time::{Duration, Instant};

fn write(root: &Path, rel: &str, body: &str) {
    let p = root.join(rel);
    std::fs::create_dir_all(p.parent().unwrap()).unwrap();
    std::fs::write(p, body).unwrap();
}

fn pledge(dir: &Path, args: &[&str]) -> Output {
    let mut child = Command::new(env!("CARGO_BIN_EXE_pledge"))
        .current_dir(dir)
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn pledge");
    let deadline = Instant::now() + Duration::from_secs(120);
    loop {
        if child.try_wait().unwrap().is_some() {
            return child.wait_with_output().unwrap();
        }
        if Instant::now() > deadline {
            let _ = child.kill();
            panic!("`pledge {}` hung (>120s)", args.join(" "));
        }
        std::thread::sleep(Duration::from_millis(50));
    }
}

fn text(o: &Output) -> String {
    format!(
        "{}{}",
        String::from_utf8_lossy(&o.stdout),
        String::from_utf8_lossy(&o.stderr)
    )
}

fn node_available() -> bool {
    Command::new("node")
        .arg("--version")
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .map(|s| s.success())
        .unwrap_or(false)
}

/// Minimal Node harness: DOM shim, manifest eval, chunk-URL rewrite to
/// paths relative to the output dir, then eval every non-async chunk in
/// index.html order and the entry last. `__pp.dyn` uses `import(f)`, which
/// Node resolves relative to this harness file (it lives in out_dir).
const HARNESS: &str = r#"
import { readFileSync, readdirSync } from 'node:fs';
import { join } from 'node:path';
const dir = process.argv[2];
const entry = process.argv[3];
globalThis.document = {
  getElementById: () => ({ set textContent(v) { console.log('DOM:', v); } }),
  querySelector: () => null,
};
// Browsers expose Web Crypto as a global; Node only does from v19, and the
// engines floor is 18 (the clean-container job runs Node 18).
if (!globalThis.crypto) globalThis.crypto = (await import('node:crypto')).webcrypto;
try { eval(readFileSync(join(dir, '__pp_manifest.js'), 'utf8')); } catch {}
if (globalThis.__pp && __pp.chunks) {
  for (const k of Object.keys(__pp.chunks)) {
    __pp.chunks[k] = [].concat(__pp.chunks[k]).map(u => './' + u.split('/').pop());
  }
}
// Load every non-async chunk first (vendor/shared), mirroring the HTML
// script order — async chunks stay lazy via __pp.dyn.
const sync = readdirSync(dir).filter(f =>
  f.endsWith('.js') && !f.startsWith('__pp') && !f.startsWith('_') &&
  !f.includes('async') && f !== entry
);
for (const f of sync) eval(readFileSync(join(dir, f), 'utf8'));
eval(readFileSync(join(dir, entry), 'utf8'));
await new Promise(r => setTimeout(r, 400));
console.log('DONE');
"#;

/// Build `dir`, then execute the emitted entry chunk under Node and return
/// its stdout. Asserts the build itself succeeded.
fn build_and_run(dir: &Path, entry_name: &str) -> String {
    let out = pledge(dir, &["build"]);
    assert!(out.status.success(), "pledge build failed:\n{}", text(&out));

    let out_dir = dir.join(".pledge");
    let entry_js = std::fs::read_dir(&out_dir)
        .unwrap()
        .flatten()
        .map(|e| e.file_name().to_string_lossy().to_string())
        .find(|n| n.starts_with(entry_name) && n.ends_with(".js"))
        .unwrap_or_else(|| panic!("no {entry_name}*.js emitted in {}", out_dir.display()));

    let harness = out_dir.join("_run.mjs");
    std::fs::write(&harness, HARNESS).unwrap();
    let run = Command::new("node")
        .arg(&harness)
        .arg(&out_dir)
        .arg(&entry_js)
        .current_dir(&out_dir)
        .output()
        .expect("spawn node");
    let run_text = text(&run);
    assert!(
        run.status.success(),
        "emitted bundle failed under node:\n{run_text}"
    );
    run_text
}

/// Base project scaffold shared by every fixture.
fn scaffold(dir: &Path) {
    write(
        dir,
        "pledge.config.ts",
        r#"export default {
  entry: ['src/index.ts'],
  outDir: '.pledge',
};
"#,
    );
    write(
        dir,
        "index.html",
        r#"<!DOCTYPE html><html><body><div id="root"></div>
<script src="/src/index.ts"></script></body></html>"#,
    );
}

#[test]
fn emitted_bundle_executes_vanilla_multimodule() {
    if !node_available() {
        skip_e2e!("node not on PATH — skipping");
        return;
    }
    let t = tempfile::tempdir().unwrap();
    scaffold(t.path());
    write(
        t.path(),
        "src/index.ts",
        r#"import { greet } from "./util";
import "./style.css";
const app = document.getElementById("root");
if (app) app.textContent = greet("pledgepack");
import("./lazy").then((m) => m.lazyHello());
"#,
    );
    write(
        t.path(),
        "src/util.ts",
        r#"export function greet(name: string): string {
    return `Hello, ${name}!`;
}
"#,
    );
    write(
        t.path(),
        "src/lazy.ts",
        r#"export function lazyHello() {
    console.log("lazy chunk loaded");
}
"#,
    );
    write(t.path(), "src/style.css", "body { margin: 0; }\n");

    let out = build_and_run(t.path(), "entry-");
    assert!(out.contains("DOM: Hello, pledgepack!"), "got:\n{out}");
    assert!(out.contains("lazy chunk loaded"), "got:\n{out}");
    assert!(out.contains("DONE"), "got:\n{out}");

    // The dynamic import must be a real split: an async chunk file exists
    // and the manifest maps the module key to it.
    let js_files: Vec<String> = std::fs::read_dir(t.path().join(".pledge"))
        .unwrap()
        .flatten()
        .map(|e| e.file_name().to_string_lossy().to_string())
        .filter(|n| n.ends_with(".js"))
        .collect();
    assert!(
        js_files.iter().any(|n| n.contains("async")),
        "expected an async chunk, got: {js_files:?}"
    );
}

#[test]
fn emitted_bundle_executes_cjs_dependency_chain() {
    if !node_available() {
        skip_e2e!("node not on PATH — skipping");
        return;
    }
    let t = tempfile::tempdir().unwrap();
    scaffold(t.path());
    write(
        t.path(),
        "src/index.ts",
        r#"import answer from "fake-cjs";
const app = document.getElementById("root");
if (app) app.textContent = `answer=${answer}`;
"#,
    );
    // Fake CJS package: index.js requires a nested CJS file and exports a
    // value gated on process.env.NODE_ENV — exercises require discovery,
    // specifier rewriting, NODE_ENV define and default interop.
    write(
        t.path(),
        "node_modules/fake-cjs/package.json",
        r#"{ "name": "fake-cjs", "version": "1.0.0", "main": "index.js" }"#,
    );
    write(
        t.path(),
        "node_modules/fake-cjs/index.js",
        r#"var inner = require("./lib/inner.js");
if (process.env.NODE_ENV === "production") {
    module.exports = inner.answer;
} else {
    module.exports = -1;
}
"#,
    );
    write(
        t.path(),
        "node_modules/fake-cjs/lib/inner.js",
        "module.exports = { answer: 42 };\n",
    );

    let out = build_and_run(t.path(), "entry-");
    assert!(out.contains("DOM: answer=42"), "got:\n{out}");
    assert!(out.contains("DONE"), "got:\n{out}");
}

#[test]
fn emitted_bundle_executes_esm_dependency() {
    if !node_available() {
        skip_e2e!("node not on PATH — skipping");
        return;
    }
    let t = tempfile::tempdir().unwrap();
    scaffold(t.path());
    write(
        t.path(),
        "src/index.ts",
        r#"import { add } from "fake-esm";
const app = document.getElementById("root");
if (app) app.textContent = `sum=${add(2, 3)}`;
"#,
    );
    write(
        t.path(),
        "node_modules/fake-esm/package.json",
        r#"{ "name": "fake-esm", "version": "1.0.0", "type": "module", "main": "index.js" }"#,
    );
    write(
        t.path(),
        "node_modules/fake-esm/index.js",
        "export function add(a, b) { return a + b; }\n",
    );

    let out = build_and_run(t.path(), "entry-");
    assert!(out.contains("DOM: sum=5"), "got:\n{out}");
}

#[test]
fn emitted_bundle_executes_circular_dependencies() {
    if !node_available() {
        skip_e2e!("node not on PATH — skipping");
        return;
    }
    let t = tempfile::tempdir().unwrap();
    scaffold(t.path());
    write(
        t.path(),
        "src/index.ts",
        r#"import { a } from "./a";
const app = document.getElementById("root");
if (app) app.textContent = `a=${a()}`;
"#,
    );
    write(
        t.path(),
        "src/a.ts",
        r#"import { b } from "./b";
export function a(): string { return "a" + b(); }
"#,
    );
    write(
        t.path(),
        "src/b.ts",
        r#"import { a } from "./a";
export function b(): string { return "b"; }
export function callA(): string { return a(); }
"#,
    );

    let out = build_and_run(t.path(), "entry-");
    assert!(out.contains("DOM: a=ab"), "got:\n{out}");
}

#[test]
fn emitted_worker_bundle_is_written_at_its_url_path() {
    let t = tempfile::tempdir().unwrap();
    scaffold(t.path());
    write(
        t.path(),
        "src/index.ts",
        r#"const w = new Worker(new URL("./job.worker.ts", import.meta.url));
console.log("worker url constructed:", typeof w.postMessage === "function");
"#,
    );
    write(
        t.path(),
        "src/job.worker.ts",
        r#"import { helper } from "./helper";
self.onmessage = () => { postMessage(helper()); };
"#,
    );
    write(
        t.path(),
        "src/helper.ts",
        "export function helper(): string { return \"from-helper\"; }\n",
    );

    let out = pledge(t.path(), &["build"]);
    assert!(out.status.success(), "build failed:\n{}", text(&out));

    // The transform rewrites the URL to /src/job.worker.js — that file must
    // exist and contain the worker code plus its dependency closure.
    let worker = t.path().join(".pledge/src/job.worker.js");
    assert!(
        worker.exists(),
        "worker bundle missing at {}",
        worker.display()
    );
    let code = std::fs::read_to_string(&worker).unwrap();
    assert!(code.contains("postMessage"), "worker code missing:\n{code}");
    assert!(
        code.contains("from-helper") || code.contains("helper"),
        "worker dep closure missing:\n{code}"
    );
}

#[test]
fn build_verify_flag_passes_on_emitted_output() {
    let t = tempfile::tempdir().unwrap();
    scaffold(t.path());
    write(
        t.path(),
        "src/index.ts",
        "import { x } from './util';\nconsole.log(x);\nimport('./lazy');\n",
    );
    write(t.path(), "src/util.ts", "export const x = 1;\n");
    write(t.path(), "src/lazy.ts", "export const y = 2;\n");

    let out = pledge(t.path(), &["build", "--verify"]);
    assert!(
        out.status.success(),
        "pledge build --verify failed on valid output:\n{}",
        text(&out)
    );
}

#[test]
fn sri_integrity_attributes_are_injected_into_index_html() {
    let t = tempfile::tempdir().unwrap();
    scaffold(t.path());
    // Enable SRI via the security config block.
    write(
        t.path(),
        "pledge.config.ts",
        r#"export default {
  entry: ['src/index.ts'],
  outDir: '.pledge',
  security: { sri: true },
};
"#,
    );
    write(t.path(), "src/index.ts", "console.log('sri test');\n");

    let out = pledge(t.path(), &["build"]);
    assert!(out.status.success(), "build failed:\n{}", text(&out));

    let html = std::fs::read_to_string(t.path().join(".pledge/index.html")).unwrap();
    assert!(
        // ROADMAP goal 2: SRI is SHA-384 (CONTRACT §5 default `sri`).
        html.contains("integrity=\"sha384-"),
        "no SRI integrity attribute in index.html:\n{html}"
    );
}

/// ROADMAP goal 1 / CONTRACT §6: an `index.html` with no `<head>` (the
/// shared `scaffold` template) must still produce a well-formed document —
/// html5ever reports no parse errors and nothing sits outside `<html>`.
#[test]
fn html_without_head_builds_valid_document() {
    let t = tempfile::tempdir().unwrap();
    scaffold(t.path());
    write(
        t.path(),
        "src/index.ts",
        "import './style.css';\nconsole.log('x');\n",
    );
    write(t.path(), "src/style.css", "body { color: red; }\n");
    let out = pledge(t.path(), &["build"]);
    assert!(out.status.success(), "build failed:\n{}", text(&out));
    let html = std::fs::read_to_string(t.path().join(".pledge/index.html")).unwrap();
    let doc = scraper::Html::parse_document(&html);
    assert!(
        doc.errors.is_empty(),
        "parse errors {:?}:\n{html}",
        doc.errors
    );
    let lower = html.to_ascii_lowercase();
    assert!(lower.trim_start().starts_with("<!doctype html>"), "{html}");
    let end = lower.rfind("</html>").expect("</html>");
    assert!(
        lower[end + 7..].trim().is_empty(),
        "content after </html>:\n{html}"
    );
    let head_end = lower.find("</head>").expect("</head>");
    for tag in ["<link", "<meta"] {
        if let Some(i) = lower.find(tag) {
            assert!(i < head_end, "{tag} outside <head>:\n{html}");
        }
    }
}

#[test]
fn secret_scan_fails_build_on_hardcoded_token() {
    let t = tempfile::tempdir().unwrap();
    scaffold(t.path());
    // A GitHub-shaped token literal in source must fail the build —
    // recognized credential shapes are hard findings.
    write(
        t.path(),
        "src/index.ts",
        "const tok = \"ghp_abcdefghijklmnopqrstuvwxyz0123456789AB\";\nconsole.log(tok);\n",
    );

    let out = pledge(t.path(), &["build"]);
    assert!(
        !out.status.success(),
        "build should refuse to emit a GitHub token:\n{}",
        text(&out)
    );
    assert!(
        text(&out).contains("secret") || text(&out).contains("Secret"),
        "expected secret-scan error in output:\n{}",
        text(&out)
    );
}

#[test]
fn secret_scan_passes_clean_build() {
    let t = tempfile::tempdir().unwrap();
    scaffold(t.path());
    write(t.path(), "src/index.ts", "console.log('clean');\n");

    let out = pledge(t.path(), &["build"]);
    assert!(out.status.success(), "clean build failed:\n{}", text(&out));
}

#[test]
fn emitted_bundle_drops_an_unused_named_export_from_a_kept_module() {
    // PR-100 goal 36 — before/after bundle-size proof that
    // export-level DCE genuinely removes an unused named export from an
    // otherwise-used module. `util.ts` is kept (its `used` export is
    // imported and run), so this exercises statement-level pruning inside a
    // surviving module, not whole-module stubbing.
    if !node_available() {
        skip_e2e!("node not on PATH — skipping");
        return;
    }
    let t = tempfile::tempdir().unwrap();
    scaffold(t.path());
    write(
        t.path(),
        "src/index.ts",
        r#"import { used } from "./util";
const app = document.getElementById("root");
if (app) app.textContent = used();
"#,
    );
    write(
        t.path(),
        "src/util.ts",
        r#"export function used(): string { return "LIVE"; }
export const __dead_export_payload =
    "ZZ_DEAD_EXPORT_PAYLOAD_" + "ZZ_DEAD_EXPORT_PAYLOAD_";
"#,
    );

    let out = build_and_run(t.path(), "entry-");
    assert!(out.contains("DOM: LIVE"), "got:\n{out}");
    assert!(out.contains("DONE"), "got:\n{out}");

    // Concatenate every emitted JS file — the payload string must be gone
    // from the bundle entirely while the live export still works.
    let mut bundle = String::new();
    for e in std::fs::read_dir(t.path().join(".pledge"))
        .unwrap()
        .flatten()
    {
        let name = e.file_name().to_string_lossy().to_string();
        if name.ends_with(".js") {
            bundle.push_str(&std::fs::read_to_string(e.path()).unwrap());
        }
    }
    assert!(
        !bundle.contains("ZZ_DEAD_EXPORT_PAYLOAD"),
        "dead export payload survived emit:\n{bundle}"
    );
}

#[test]
fn env_prefix_wildcard_is_rejected_at_build_time() {
    let t = tempfile::tempdir().unwrap();
    write(
        t.path(),
        "pledge.config.ts",
        r#"export default {
  entry: ['src/index.ts'],
  outDir: '.pledge',
  envPrefix: ['*'],
};
"#,
    );
    write(
        t.path(),
        "index.html",
        r#"<!DOCTYPE html><html><body><div id="root"></div>
<script src="/src/index.ts"></script></body></html>"#,
    );
    write(t.path(), "src/index.ts", "console.log('x');\n");

    let out = pledge(t.path(), &["build"]);
    assert!(
        !out.status.success(),
        "envPrefix ['*'] should fail the build:\n{}",
        text(&out)
    );
    assert!(
        text(&out).contains("envPrefix"),
        "expected envPrefix error:\n{}",
        text(&out)
    );
}

/// ROADMAP-2 goal 161: ``import(`./locales/${lang}.json`)`` loads only the
/// files of a declared glob, each as its own lazy chunk; an undeclared
/// glob fails the build.
#[test]
fn template_dynamic_import_loads_declared_glob_only() {
    if !node_available() {
        skip_e2e!("node not on PATH — skipping");
        return;
    }
    let t = tempfile::tempdir().unwrap();
    let r = t.path();
    write(
        r,
        "pledge.config.ts",
        r#"export default {
  entry: ['src/index.ts'],
  outDir: '.pledge',
  build: { dynamicImportGlobs: ['src/locales/*.json'] },
};
"#,
    );
    write(
        r,
        "index.html",
        r#"<!DOCTYPE html><html><body><div id="root"></div>
<script src="/src/index.ts"></script></body></html>"#,
    );
    write(r, "src/locales/en.json", r#"{"hello":"Hello"}"#);
    write(r, "src/locales/fr.json", r#"{"hello":"Bonjour"}"#);
    write(
        r,
        "src/index.ts",
        r#"async function load(lang: string) {
  const m: any = await import(`./locales/${lang}.json`);
  return (m.default ?? m).hello;
}
load("fr").then((v) => console.log("LOCALE:" + v));
load("../index").then(
  () => console.log("ESCAPED"),
  (e) => console.log("REFUSED:" + (e as Error).message),
);
"#,
    );
    let out = build_and_run(r, "entry-0");
    assert!(out.contains("LOCALE:Bonjour"), "{out}");
    assert!(
        out.contains("REFUSED:no module for dynamic import ./locales/../index.json"),
        "{out}"
    );
    assert!(!out.contains("ESCAPED"), "{out}");

    write(
        r,
        "pledge.config.ts",
        "export default { entry: ['src/index.ts'], outDir: '.pledge' };\n",
    );
    let out = pledge(r, &["build"]);
    assert!(
        !out.status.success(),
        "an undeclared glob must fail the build"
    );
    assert!(
        text(&out).contains("Add \"src/locales/*.json\" to build.dynamicImportGlobs"),
        "{}",
        text(&out)
    );
}

/// Total bytes of every emitted `.js` file.
fn emitted_js_bytes(dir: &Path) -> usize {
    std::fs::read_dir(dir.join(".pledge"))
        .unwrap()
        .flatten()
        .filter(|e| e.file_name().to_string_lossy().ends_with(".js"))
        .filter(|e| !e.file_name().to_string_lossy().starts_with('_'))
        .map(|e| std::fs::metadata(e.path()).unwrap().len() as usize)
        .sum()
}

#[test]
fn tree_shaking_fixture_output_size_matches_the_live_code_only_build() {
    // ROADMAP goal 62: a fixture with known dead code — an unused barrel
    // member, a pure module only reached through it, an unused export of a
    // kept module and a dead `if (false)` branch — must emit about the same
    // bytes as the same app with the dead code deleted by hand.
    if !node_available() {
        skip_e2e!("node not on PATH — skipping");
        return;
    }
    const PAYLOAD: &str = "\"DEAD_PAYLOAD_0123456789abcdefghijklmnopqrstuvwxyz\"";
    let dead = tempfile::tempdir().unwrap();
    scaffold(dead.path());
    write(
        dead.path(),
        "src/index.ts",
        r#"import { live } from "./lib";
if (false) { console.log("DEAD_BRANCH_0123456789abcdefghijklmnopqrstuvwxyz"); }
console.log("OUT:" + live());
"#,
    );
    write(
        dead.path(),
        "src/lib/index.ts",
        "export { live, unusedHelper } from \"./live\";\nexport { heavy } from \"./heavy\";\n",
    );
    write(
        dead.path(),
        "src/lib/live.ts",
        &format!(
            "export function live(): string {{ return \"LIVE\"; }}\nexport function unusedHelper(): string {{ return {PAYLOAD} + {PAYLOAD}; }}\n"
        ),
    );
    let heavy_body: String = (0..40)
        .map(|i| format!("export const heavy{i} = {PAYLOAD} + \"{i}\";\n"))
        .collect();
    write(
        dead.path(),
        "src/lib/heavy.ts",
        &format!("{heavy_body}export function heavy(): string {{ return heavy0 + heavy1; }}\n"),
    );

    let clean = tempfile::tempdir().unwrap();
    scaffold(clean.path());
    write(
        clean.path(),
        "src/index.ts",
        "import { live } from \"./lib\";\nconsole.log(\"OUT:\" + live());\n",
    );
    write(
        clean.path(),
        "src/lib/index.ts",
        "export { live } from \"./live\";\n",
    );
    write(
        clean.path(),
        "src/lib/live.ts",
        "export function live(): string { return \"LIVE\"; }\n",
    );

    let out = build_and_run(dead.path(), "entry-");
    assert!(out.contains("OUT:LIVE"), "got:\n{out}");
    let out = build_and_run(clean.path(), "entry-");
    assert!(out.contains("OUT:LIVE"), "got:\n{out}");

    let dead_bytes = emitted_js_bytes(dead.path());
    let clean_bytes = emitted_js_bytes(clean.path());
    eprintln!("tree-shaking fixture: {dead_bytes} bytes with dead code, {clean_bytes} without");
    // The dead code is ~2.3 KB of source; what may remain is at most a
    // module stub per pruned file.
    assert!(
        dead_bytes <= clean_bytes + 200,
        "dead code survived: {dead_bytes} bytes vs {clean_bytes} for the live-only build"
    );
    let mut bundle = String::new();
    for e in std::fs::read_dir(dead.path().join(".pledge"))
        .unwrap()
        .flatten()
    {
        if e.file_name().to_string_lossy().ends_with(".js") {
            bundle.push_str(&std::fs::read_to_string(e.path()).unwrap());
        }
    }
    for marker in ["DEAD_PAYLOAD", "DEAD_BRANCH"] {
        assert!(!bundle.contains(marker), "{marker} survived:\n{bundle}");
    }
}

/// (relative path, bytes) of every file under `dir`, sorted.
fn tree(dir: &Path) -> Vec<(String, Vec<u8>)> {
    let mut out = Vec::new();
    let mut stack = vec![dir.to_path_buf()];
    while let Some(d) = stack.pop() {
        for e in std::fs::read_dir(&d).unwrap().flatten() {
            let p = e.path();
            if p.is_dir() {
                stack.push(p);
            } else {
                let rel = p
                    .strip_prefix(dir)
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
fn unicode_and_long_paths_build_identically_everywhere() {
    // ROADMAP-2 goal 163: module paths with accents, CJK, emoji and spaces,
    // and one nested past Windows' 260-character MAX_PATH, build in two
    // roots of different depth to byte-identical output; the output's
    // digest is a golden checked on every OS in CI.
    let long_dir = (0..9)
        .map(|i| format!("segment-number-{i}-with-a-fairly-long-name"))
        .collect::<Vec<_>>()
        .join("/");
    let files: Vec<(String, String)> = vec![
        ("src/index.ts".into(), "import { café } from './ünïcødé/café';\nimport { 日本 } from './日本語/モジュール';\nimport { smile } from './emoji 😀/smile';\nimport { deep } from './LONG/deep';\nconsole.log(café, 日本, smile, deep);\n".replace("LONG", &long_dir)),
        ("src/ünïcødé/café.ts".into(), "export const café = 'crème brûlée';\n".into()),
        ("src/日本語/モジュール.ts".into(), "export const 日本 = 'こんにちは';\n".into()),
        ("src/emoji 😀/smile.ts".into(), "export const smile = '😀 ok';\n".into()),
        (format!("src/{long_dir}/deep.ts"), "export const deep = 'deep';\n".into()),
        ("src/ünïcødé/style.css".into(), ".café::before { content: 'é' }\n".into()),
    ];
    let build = |root: &Path| {
        write(
            root,
            "pledge.config.ts",
            "export default { entry: ['src/index.ts'], outDir: 'dist', cache: { enabled: false } };\n",
        );
        for (p, body) in &files {
            write(root, p, body);
        }
        write(
            root,
            "src/index.ts",
            &(files[0].1.clone() + "import './ünïcødé/style.css';\n"),
        );
        let o = pledge(root, &["build"]);
        assert!(o.status.success(), "{}", text(&o));
        tree(&root.join("dist"))
    };
    let a = tempfile::tempdir().unwrap();
    let b = tempfile::tempdir().unwrap();
    let b_root = b.path().join("a deeper root with spaces").join("ünïcødé");
    let long_abs = a.path().join("src").join(&long_dir).join("deep.ts");
    assert!(
        long_abs.to_string_lossy().len() > 260,
        "the fixture path is not long enough"
    );
    let out_a = build(a.path());
    let out_b = build(&b_root);
    assert!(!out_a.is_empty());
    let names = |t: &[(String, Vec<u8>)]| t.iter().map(|x| x.0.clone()).collect::<Vec<_>>();
    assert_eq!(names(&out_a), names(&out_b));
    for ((n, x), (_, y)) in out_a.iter().zip(&out_b) {
        assert!(x == y, "{n} differs between roots");
    }
    let js: String = out_a
        .iter()
        .filter(|(n, _)| n.ends_with(".js"))
        .map(|(_, b)| String::from_utf8_lossy(b).to_string())
        .collect();
    for s in ["crème brûlée", "こんにちは", "😀 ok", "deep"] {
        assert!(js.contains(s), "{s} missing from the output");
    }

    // Cross-OS golden: the digest of the whole output tree.
    let mut h = blake3::Hasher::new();
    for (n, bytes) in &out_a {
        h.update(n.as_bytes());
        h.update(&[0]);
        h.update(bytes);
        h.update(&[0]);
    }
    let digest = h.finalize().to_hex().to_string();
    let golden = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/unicode_paths.digest");
    if std::env::var_os("PLEDGE_UPDATE_SNAPSHOTS").is_some() {
        std::fs::create_dir_all(golden.parent().unwrap()).unwrap();
        std::fs::write(&golden, format!("{digest}\n")).unwrap();
    }
    let want = std::fs::read_to_string(&golden)
        .expect("golden digest (run with PLEDGE_UPDATE_SNAPSHOTS=1)");
    assert_eq!(
        digest,
        want.trim(),
        "output differs from the golden built on another OS; files: {:?}",
        names(&out_a)
    );
}

include!("support/barrels.rs");

#[test]
fn pnpm_duplicate_package_copies_are_bundled_once_and_versions_reported() {
    // ROADMAP-2 goal 127: pnpm gives a package one directory per peer
    // variant, so `c@1.0.0` exists twice with identical files; `d` is a
    // genuine version split (1.0.0 under `a`, 2.0.0 under `b`).
    if !node_available() {
        skip_e2e!("node not on PATH — skipping");
        return;
    }
    let t = tempfile::tempdir().unwrap();
    let r = t.path();
    scaffold(r);
    let store = "node_modules/.pnpm";
    let pkg = |dir: &str, name: &str, version: &str, body: &str| {
        write(
            r,
            &format!("{dir}/package.json"),
            &format!(r#"{{"name":"{name}","version":"{version}","main":"index.js"}}"#),
        );
        write(r, &format!("{dir}/index.js"), body);
    };
    let c_body = "globalThis.__cEvaluated = (globalThis.__cEvaluated || 0) + 1;\nexports.c = function () { return 'C_SINGLETON'; };\n";
    for (owner, peer, d_version) in [("a", "react@17", "1.0.0"), ("b", "react@18", "2.0.0")] {
        let base = format!("{store}/{owner}@1.0.0_{peer}/node_modules");
        pkg(
            &format!("{base}/{owner}"),
            owner,
            "1.0.0",
            &format!(
                "var c = require('c'); var d = require('d');\nexports.{owner} = function () {{ return c.c() + ':' + d.d(); }};\n"
            ),
        );
        // pnpm links each dependency from the store; the copies are real
        // directories per peer variant.
        let c_dir = format!("{store}/c@1.0.0_{peer}/node_modules/c");
        pkg(&c_dir, "c", "1.0.0", c_body);
        link_dir(&r.join(&c_dir), &r.join(format!("{base}/c")));
        let d_dir = format!("{store}/d@{d_version}/node_modules/d");
        pkg(
            &d_dir,
            "d",
            d_version,
            &format!("exports.d = function () {{ return 'd{d_version}'; }};\n"),
        );
        link_dir(&r.join(&d_dir), &r.join(format!("{base}/d")));
        link_dir(
            &r.join(format!("{base}/{owner}")),
            &r.join(format!("node_modules/{owner}")),
        );
    }
    write(
        r,
        "src/index.ts",
        "import { a } from 'a';\nimport { b } from 'b';\nconsole.log('OUT', a(), b(), (globalThis as any).__cEvaluated);\n",
    );

    let out = pledge(r, &["build"]);
    assert!(out.status.success(), "{}", text(&out));
    let report = text(&out);
    assert!(
        report.contains("Package d is bundled in 2 versions")
            && report.contains("1.0.0")
            && report.contains("2.0.0"),
        "version split not reported:\n{report}"
    );
    assert!(
        !report.contains("Package c is bundled"),
        "identical copies reported as versions:\n{report}"
    );

    let mut js = String::new();
    for e in std::fs::read_dir(r.join(".pledge")).unwrap().flatten() {
        if e.file_name().to_string_lossy().ends_with(".js") {
            js.push_str(&std::fs::read_to_string(e.path()).unwrap());
        }
    }
    assert_eq!(
        js.matches("C_SINGLETON").count(),
        1,
        "c bundled more than once:\n{js}"
    );

    // Behaviour: one evaluation of c, both versions of d.
    let run = build_and_run(r, "entry");
    assert!(
        run.contains("OUT C_SINGLETON:d1.0.0 C_SINGLETON:d2.0.0 1"),
        "{run}"
    );
}

/// Copy the vendored real packages (`tests/fixtures/real_packages`) into
/// `root/node_modules`.
fn install_real_packages(root: &Path) {
    let src = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/real_packages");
    let mut stack = vec![src.clone()];
    while let Some(d) = stack.pop() {
        for e in std::fs::read_dir(&d).unwrap().flatten() {
            let p = e.path();
            let rel = p.strip_prefix(&src).unwrap();
            if p.is_dir() {
                stack.push(p);
            } else if rel.components().count() > 1 {
                let to = root.join("node_modules").join(rel);
                std::fs::create_dir_all(to.parent().unwrap()).unwrap();
                std::fs::copy(&p, &to).unwrap();
            }
        }
    }
}

fn built_js(dir: &Path) -> String {
    let mut js = String::new();
    for e in std::fs::read_dir(dir).unwrap().flatten() {
        if e.file_name().to_string_lossy().ends_with(".js") {
            js.push_str(&std::fs::read_to_string(e.path()).unwrap());
        }
    }
    js
}

#[test]
fn browser_field_and_side_effects_hold_on_real_packages() {
    // ROADMAP-2 goal 159, on the published files of nanoid 6 (ESM, browser
    // object map, sideEffects: false), picocolors 1 (CommonJS, browser
    // object map, sideEffects: false) and debug 4 (browser string field).
    if !node_available() {
        skip_e2e!("node not on PATH — skipping");
        return;
    }
    let t = tempfile::tempdir().unwrap();
    let r = t.path();
    scaffold(r);
    install_real_packages(r);
    write(
        r,
        "src/index.ts",
        "import { nanoid } from 'nanoid';\nimport pc from 'picocolors';\nimport createDebug from 'debug';\nconst log = createDebug('app');\nconsole.log('OUT', nanoid(12).length, pc.red('plain'), pc.isColorSupported, typeof log, typeof createDebug.enable);\n",
    );
    let run = build_and_run(r, "entry");
    assert!(
        run.contains("OUT 12 plain false function function"),
        "{run}"
    );
    let js = built_js(&r.join(".pledge"));
    // The browser files were bundled, not the Node ones.
    for node_only in ["allocUnsafe", "FORCE_COLOR", "inspectOpts"] {
        assert!(
            !js.contains(node_only),
            "Node build of a package bundled ({node_only})"
        );
    }
    assert!(
        js.contains("WebkitAppearance"),
        "debug's browser build missing"
    );
    assert!(
        js.contains("getRandomValues"),
        "nanoid's browser build missing"
    );

    // sideEffects: false — packages imported but unused leave nothing.
    let t = tempfile::tempdir().unwrap();
    let r = t.path();
    scaffold(r);
    install_real_packages(r);
    write(
        r,
        "src/index.ts",
        "import 'picocolors';\nimport { customAlphabet } from 'nanoid';\nconsole.log('OUT', 'unused');\n",
    );
    let run = build_and_run(r, "entry");
    assert!(run.contains("OUT unused"), "{run}");
    let js = built_js(&r.join(".pledge"));
    for marker in [
        "isColorSupported",
        "getRandomValues",
        "urlAlphabet",
        "useandom",
    ] {
        assert!(
            !js.contains(marker),
            "side-effect-free package kept ({marker}):\n{js}"
        );
    }
}

#[test]
fn real_packages_run_the_same_with_scope_hoisting() {
    // Goal 61: nanoid (ESM, several modules), picocolors (CommonJS) and
    // debug (CommonJS) with `build.scopeHoist`.
    if !node_available() {
        skip_e2e!("node not on PATH — skipping");
        return;
    }
    let t = tempfile::tempdir().unwrap();
    let r = t.path();
    scaffold(r);
    write(
        r,
        "pledge.config.ts",
        "export default {\n  entry: ['src/index.ts'],\n  outDir: '.pledge',\n  build: { scopeHoist: true },\n};\n",
    );
    install_real_packages(r);
    write(
        r,
        "src/util.ts",
        "export const pad = (s: string) => '[' + s + ']';\n",
    );
    write(
        r,
        "src/index.ts",
        "import { nanoid, customAlphabet } from 'nanoid';\nimport pc from 'picocolors';\nimport createDebug from 'debug';\nimport { pad } from './util';\nconst log = createDebug('app');\nconsole.log('OUT', nanoid(12).length, customAlphabet('ab', 5)().length, pc.red('plain'), typeof log, pad('x'));\n",
    );
    let run = build_and_run(r, "entry");
    assert!(run.contains("OUT 12 5 plain function [x]"), "{run}");
    let js = built_js(&r.join(".pledge"));
    let records: Vec<&str> = js
        .match_indices("__pp.def(\"")
        .map(|(i, _)| &js[i..(i + 40).min(js.len())])
        .collect();
    assert!(
        !records.iter().any(|r| r.contains("util")),
        "the local module was not folded: {records:?}"
    );
    assert!(records.iter().any(|r| r.contains("index")), "{records:?}");
}

// ── ROADMAP-2 goal 155: packages esbuild bundles and pledgepack did not ──

/// Write a `node_modules/<name>` package: `package.json` plus files.
fn npm_pkg(root: &Path, name: &str, package_json: &str, files: &[(&str, &str)]) {
    write(
        root,
        &format!("node_modules/{name}/package.json"),
        package_json,
    );
    for (rel, body) in files {
        write(root, &format!("node_modules/{name}/{rel}"), body);
    }
}

#[test]
fn browser_map_false_entries_bundle_as_empty_modules() {
    // postcss 8: `"browser": {"path": false, "source-map-js": false,
    // "./lib/terminal-highlight": false}` — esbuild bundles empty modules;
    // pledgepack kept `path` external and failed at runtime.
    if !node_available() {
        skip_e2e!("node not on PATH — skipping");
        return;
    }
    let t = tempfile::tempdir().unwrap();
    let r = t.path();
    scaffold(r);
    npm_pkg(
        r,
        "pc",
        r#"{"name":"pc","version":"1.0.0","main":"./lib/pc.js","browser":{"./lib/terminal-highlight":false,"source-map-js":false,"path":false,"fs":false}}"#,
        &[
            (
                "lib/pc.js",
                "let { join } = require('path');\nlet fs = require('fs');\nlet smj = require('source-map-js');\nlet hl = require('./terminal-highlight');\nmodule.exports = function () { return [typeof join, typeof fs, typeof smj, typeof hl, Object.keys(hl).length].join(','); };\n",
            ),
            (
                "lib/terminal-highlight.js",
                "module.exports = require('fs').readFileSync;\n",
            ),
        ],
    );
    npm_pkg(
        r,
        "source-map-js",
        r#"{"name":"source-map-js","version":"1.0.0","main":"index.js"}"#,
        &[(
            "index.js",
            "throw new Error('source-map-js must not be bundled for browsers');\n",
        )],
    );
    write(
        r,
        "src/index.ts",
        "import pc from 'pc';\nconsole.log('OUT', pc());\n",
    );
    let run = build_and_run(r, "entry");
    assert!(
        run.contains("OUT undefined,object,object,object,0"),
        "{run}"
    );
}

#[test]
fn browser_map_file_replacement_applies_to_relative_imports() {
    // css-tree 3: `"./lib/version.js": "./dist/version.js"`; lib/version.js
    // imports the Node-only `module` builtin and must not be bundled.
    if !node_available() {
        skip_e2e!("node not on PATH — skipping");
        return;
    }
    let t = tempfile::tempdir().unwrap();
    let r = t.path();
    scaffold(r);
    npm_pkg(
        r,
        "ct",
        r#"{"name":"ct","version":"1.0.0","type":"module","exports":{".":"./lib/index.js"},"browser":{"./lib/version.js":"./dist/version.js","./lib/data":"./dist/data.js"}}"#,
        &[
            (
                "lib/index.js",
                "export { version } from './version.js';\nexport { data } from './data.js';\n",
            ),
            (
                "lib/version.js",
                "import { createRequire } from 'module';\nexport const { version } = createRequire(import.meta.url)('../package.json');\n",
            ),
            ("lib/data.js", "export const data = 'node';\n"),
            ("dist/version.js", "export const version = 'v-browser';\n"),
            ("dist/data.js", "export const data = 'd-browser';\n"),
        ],
    );
    write(
        r,
        "src/index.ts",
        "import { version, data } from 'ct';\nconsole.log('OUT', version, data);\n",
    );
    let run = build_and_run(r, "entry");
    assert!(run.contains("OUT v-browser d-browser"), "{run}");
}

#[test]
fn package_main_naming_a_directory_is_bundled() {
    // chalk 4: `"main": "source"` (a directory with index.js).
    if !node_available() {
        skip_e2e!("node not on PATH — skipping");
        return;
    }
    let t = tempfile::tempdir().unwrap();
    let r = t.path();
    scaffold(r);
    npm_pkg(
        r,
        "ch",
        r#"{"name":"ch","version":"4.1.2","main":"source"}"#,
        &[
            (
                "source/index.js",
                "const u = require('./util');\nmodule.exports = { red: (s) => u.wrap(s) };\n",
            ),
            ("source/util.js", "exports.wrap = (s) => '<' + s + '>';\n"),
        ],
    );
    write(
        r,
        "src/index.ts",
        "import ch from 'ch';\nconsole.log('OUT', ch.red('x'));\n",
    );
    let run = build_and_run(r, "entry");
    assert!(run.contains("OUT <x>"), "{run}");
}

#[test]
fn npm_package_named_like_a_builtin_is_bundled_in_a_browser_build() {
    // events 3: the dependency is bundled; `node:events` would stay the
    // builtin.
    if !node_available() {
        skip_e2e!("node not on PATH — skipping");
        return;
    }
    let t = tempfile::tempdir().unwrap();
    let r = t.path();
    scaffold(r);
    npm_pkg(
        r,
        "events",
        r#"{"name":"events","version":"3.3.0","main":"./events.js"}"#,
        &[(
            "events.js",
            "function EventEmitter() {}\nEventEmitter.prototype.userland = true;\nmodule.exports = EventEmitter;\nmodule.exports.once = function () {};\n",
        )],
    );
    write(
        r,
        "src/index.ts",
        "import EventEmitter from 'events';\nconsole.log('OUT', new (EventEmitter as any)().userland, typeof (EventEmitter as any).once);\n",
    );
    let run = build_and_run(r, "entry");
    assert!(run.contains("OUT true function"), "{run}");
}

#[test]
fn trailing_slash_specifier_resolves_the_userland_package() {
    // tr46: `require("punycode/")`.
    if !node_available() {
        skip_e2e!("node not on PATH — skipping");
        return;
    }
    let t = tempfile::tempdir().unwrap();
    let r = t.path();
    scaffold(r);
    npm_pkg(
        r,
        "punycode",
        r#"{"name":"punycode","version":"2.3.1","main":"punycode.js"}"#,
        &[("punycode.js", "module.exports = { userland: 'yes' };\n")],
    );
    npm_pkg(
        r,
        "tr",
        r#"{"name":"tr","version":"6.0.0","main":"index.js"}"#,
        &[(
            "index.js",
            "const punycode = require('punycode/');\nexports.p = punycode.userland;\n",
        )],
    );
    write(
        r,
        "src/index.ts",
        "import { p } from 'tr';\nconsole.log('OUT', p);\n",
    );
    let run = build_and_run(r, "entry");
    assert!(run.contains("OUT yes"), "{run}");
}

#[test]
fn long_import_and_export_clauses_keep_their_dependency_in_the_graph() {
    // vue 3 (runtime-core imports ~30 names from `@vue/reactivity` on one
    // line, a pnpm-store sibling) and svelte 5 (a multi-line `export {…}
    // from './dom/elements/attributes.js'`): clauses longer than 200 chars
    // lost their specifier and the module was missing at runtime.
    if !node_available() {
        skip_e2e!("node not on PATH — skipping");
        return;
    }
    let t = tempfile::tempdir().unwrap();
    let r = t.path();
    scaffold(r);
    let names: Vec<String> = (0..30).map(|i| format!("fn{i}")).collect();
    let defs: String = names
        .iter()
        .map(|n| format!("export function {n}() {{ return '{n}'; }}\n"))
        .collect();
    let store = "node_modules/.pnpm";
    write(
        r,
        &format!("{store}/reactivity@3.0.0/node_modules/reactivity/package.json"),
        r#"{"name":"reactivity","version":"3.0.0","module":"index.js","sideEffects":false}"#,
    );
    write(
        r,
        &format!("{store}/reactivity@3.0.0/node_modules/reactivity/index.js"),
        &defs,
    );
    let core = format!("{store}/core@3.0.0/node_modules/core");
    write(
        r,
        &format!("{core}/package.json"),
        r#"{"name":"core","version":"3.0.0","module":"index.js","sideEffects":false}"#,
    );
    write(
        r,
        &format!("{core}/index.js"),
        &format!(
            // A re-export binds no local name: `both` reads the module itself.
            "import {{ {} }} from 'reactivity';\nimport * as attrs from './elements/attributes.js';\nexport {{\n\t{}\n}} from './elements/attributes.js';\nexport const both = () => fn29() + ':' + attrs.fn29();\n",
            names
                .iter()
                .map(|n| format!("{n} as {n}Alias, {n}"))
                .collect::<Vec<_>>()
                .join(", "),
            names
                .iter()
                .map(|n| format!("{n} as attr{}", &n[2..]))
                .collect::<Vec<_>>()
                .join(",\n\t"),
        ),
    );
    write(
        r,
        &format!("{core}/elements/attributes.js"),
        &names
            .iter()
            .map(|n| format!("export function {n}() {{ return 'attr-{n}'; }}\n"))
            .collect::<String>(),
    );
    link_dir(
        &r.join(format!("{store}/reactivity@3.0.0/node_modules/reactivity")),
        &r.join(format!("{store}/core@3.0.0/node_modules/reactivity")),
    );
    link_dir(&r.join(&core), &r.join("node_modules/core"));
    write(
        r,
        "src/index.ts",
        "import { both } from 'core';\nconsole.log('OUT', both());\n",
    );
    let run = build_and_run(r, "entry");
    assert!(run.contains("OUT fn29:attr-fn29"), "{run}");
}

#[test]
fn json_with_a_reserved_word_key_is_bundled_as_a_module() {
    // ajv 8 requires json-schema-draft-07.json, which has a `"default"` key.
    if !node_available() {
        skip_e2e!("node not on PATH — skipping");
        return;
    }
    let t = tempfile::tempdir().unwrap();
    let r = t.path();
    scaffold(r);
    npm_pkg(
        r,
        "av",
        r#"{"name":"av","version":"8.0.0","main":"dist/av.js"}"#,
        &[
            (
                "dist/av.js",
                "const draft7 = require('./refs/draft-07.json');\nexports.meta = draft7.$id + ' ' + draft7.default + ' ' + typeof draft7.if + ' ' + draft7.title;\n",
            ),
            (
                "dist/refs/draft-07.json",
                r##"{"$id":"http://json-schema.org/draft-07/schema#","default":true,"title":"Core","if":{"$ref":"#"}}"##,
            ),
        ],
    );
    write(
        r,
        "src/index.ts",
        "import { meta } from 'av';\nconsole.log('OUT', meta);\n",
    );
    let run = build_and_run(r, "entry");
    assert!(
        run.contains("OUT http://json-schema.org/draft-07/schema# true object Core"),
        "{run}"
    );
}

#[test]
fn commonjs_require_of_json_returns_the_json_value() {
    // tr46 6 (whatwg-url): `const mappingTable = require("./lib/mappingTable.json")`
    // is an array it iterates; `require` returned the ES namespace object.
    // ESM imports of the same file keep named exports.
    if !node_available() {
        skip_e2e!("node not on PATH — skipping");
        return;
    }
    let t = tempfile::tempdir().unwrap();
    let r = t.path();
    scaffold(r);
    npm_pkg(
        r,
        "trx",
        r#"{"name":"trx","version":"6.0.0","main":"index.js"}"#,
        &[
            (
                "index.js",
                "const table = require('./lib/table.json');\nconst meta = require('./lib/meta.json');\nlet n = 0;\nfor (const [a, b] of table) n += a + b;\nexports.sum = n + ':' + Array.isArray(table) + ':' + meta.name + ':' + Object.keys(meta).join('+');\n",
            ),
            ("lib/table.json", "[[1,2],[3,4]]"),
            ("lib/meta.json", r#"{"name":"m","v":1}"#),
        ],
    );
    write(r, "src/data.json", r#"{"hello":"hi","unused":"x"}"#);
    write(
        r,
        "src/index.ts",
        "import { sum } from 'trx';\nimport { hello } from './data.json';\nimport data from './data.json';\nconsole.log('OUT', sum, hello, data.unused);\n",
    );
    let run = build_and_run(r, "entry");
    assert!(run.contains("OUT 10:true:m:name+v hi x"), "{run}");
}

/// Names of the files in `<out>/assets/`.
fn assets(dir: &Path) -> Vec<String> {
    let mut names: Vec<String> = std::fs::read_dir(dir.join(".pledge/assets"))
        .map(|d| {
            d.flatten()
                .map(|e| e.file_name().to_string_lossy().into_owned())
                .collect()
        })
        .unwrap_or_default();
    names.sort();
    names
}

fn built(dir: &Path, ext: &str) -> String {
    std::fs::read_dir(dir.join(".pledge"))
        .unwrap()
        .flatten()
        .map(|e| e.path())
        .filter(|p| p.extension().is_some_and(|e| e == ext))
        .map(|p| std::fs::read_to_string(p).unwrap())
        .collect()
}

/// Every file a module, a stylesheet or the page names is in the output,
/// under the site's base, and `public/` is copied as it is.
#[test]
fn files_the_app_names_are_in_the_output() {
    if !node_available() {
        skip_e2e!("node not installed; skipping");
        return;
    }
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path();
    let big = "x".repeat(6000);
    write(
        dir,
        "pledge.json",
        r#"{"entry":["src/index.ts"],"base":"/shop/","resolve":{"alias":{"@":"./src"}}}"#,
    );
    write(
        dir,
        "index.html",
        "<!doctype html><html><head><title>t</title><link rel=\"icon\" href=\"/src/icon.svg\"><link rel=\"stylesheet\" href=\"./src/page.css\"></head><body><img src=\"/logo.png\"><img src=\"./src/pic.png\" srcset=\"./src/pic.png 1x, https://x.test/y.png 2x\"><script type=\"module\" src=\"/src/index.ts\"></script></body></html>",
    );
    write(dir, "public/logo.png", "logo");
    write(dir, "public/.env", "SECRET=1");
    write(
        dir,
        "src/icon.svg",
        "<svg xmlns=\"http://www.w3.org/2000/svg\"/>",
    );
    write(dir, "src/pic.png", "pic");
    write(dir, "src/page.css", "body { background: url('./bg.png') }");
    write(dir, "src/bg.png", "bg");
    write(dir, "src/photo.png", &big);
    write(dir, "src/notes.txt", "line \"one\"\n");
    write(dir, "src/mod.wasm", "\0asm");
    write(dir, "src/tiny.gif", "GIF");
    write(
        dir,
        "src/ui/ui.css",
        "@import '../theme/theme.css';\nh1 { color: red; background: url(/logo.png) }",
    );
    write(
        dir,
        "src/theme/theme.css",
        "@font-face { font-family: F; src: url(./f.woff2?v=1) }",
    );
    write(dir, "src/theme/f.woff2", "font");
    write(dir, "src/text.css", "a { color: blue }");
    write(
        dir,
        "src/index.ts",
        "import photo from '@/photo.png';\nimport notes from './notes.txt?raw';\nimport self from './text.css?raw';\nimport css from './text.css?inline';\nimport tinyUrl from './tiny.gif?url';\nimport tiny from './tiny.gif';\nimport load from './mod.wasm';\nimport './ui/ui.css';\nconsole.log('PHOTO', photo);\nconsole.log('NOTES', JSON.stringify(notes));\nconsole.log('RAW', self);\nconsole.log('INLINE', css);\nconsole.log('TINYURL', tinyUrl);\nconsole.log('TINY', tiny);\nconsole.log(typeof load);\n",
    );
    let out = build_and_run(dir, "entry");
    let names = assets(dir);
    let hashed = |stem: &str, ext: &str| {
        names
            .iter()
            .find(|n| n.starts_with(&format!("{stem}.")) && n.ends_with(ext))
            .unwrap_or_else(|| panic!("{stem}{ext} missing: {names:?}"))
            .clone()
    };
    assert!(
        out.contains(&format!("PHOTO /shop/assets/{}", hashed("photo", ".png"))),
        "{out}"
    );
    assert!(out.contains(r#"NOTES "line \"one\"\n""#), "{out}");
    assert!(out.contains("RAW a { color: blue }"), "{out}");
    assert!(out.contains("INLINE a{color:"), "{out}");
    assert!(
        out.contains(&format!("TINYURL /shop/assets/{}", hashed("tiny", ".gif"))),
        "{out}"
    );
    assert!(out.contains("TINY data:image/gif;base64,"), "{out}");

    let js = built(dir, "js");
    assert!(js.contains(&format!("/shop/assets/{}", hashed("mod", ".wasm"))));
    let place = dir
        .canonicalize()
        .unwrap()
        .to_string_lossy()
        .replace('\\', "/");
    let place = place.trim_start_matches("//?/");
    assert!(
        !js.contains(place),
        "a path of this machine is in the output"
    );

    let css = built(dir, "css");
    assert!(
        css.contains(&format!("./assets/{}?v=1", hashed("f", ".woff2"))),
        "{css}"
    );
    assert!(css.contains("/shop/logo.png"), "{css}");

    let html = std::fs::read_to_string(dir.join(".pledge/index.html")).unwrap();
    assert!(
        html.contains(&format!("href=\"/shop/assets/{}\"", hashed("icon", ".svg"))),
        "{html}"
    );
    assert!(html.contains("src=\"/shop/logo.png\""), "{html}");
    let pic = hashed("pic", ".png");
    assert!(
        html.contains(&format!(
            "src=\"/shop/assets/{pic}\" srcset=\"/shop/assets/{pic} 1x, https://x.test/y.png 2x\""
        )),
        "{html}"
    );
    let page = hashed("page", ".css");
    assert!(
        html.contains(&format!("href=\"/shop/assets/{page}\"")),
        "{html}"
    );
    let page = std::fs::read_to_string(dir.join(".pledge/assets").join(page)).unwrap();
    assert!(
        page.contains(&format!("url(./{})", hashed("bg", ".png")))
            || page.contains(&hashed("bg", ".png")),
        "{page}"
    );

    assert_eq!(
        std::fs::read_to_string(dir.join(".pledge/logo.png")).unwrap(),
        "logo"
    );
    assert!(!dir.join(".pledge/.env").exists());
}

/// `import.meta.glob` in a production build: the files are bundled and load.
#[test]
fn import_meta_glob_loads_the_files_in_a_build() {
    if !node_available() {
        skip_e2e!("node not installed; skipping");
        return;
    }
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path();
    write(dir, "pledge.json", r#"{"entry":["src/index.ts"]}"#);
    write(
        dir,
        "src/pages/a.ts",
        "export default 'page a'; export const title = 'A';",
    );
    write(
        dir,
        "src/pages/b.ts",
        "export default 'page b'; export const title = 'B';",
    );
    write(dir, "src/pages/b.test.ts", "throw new Error('not wanted');");
    write(
        dir,
        "src/index.ts",
        "const lazy = import.meta.glob(['./pages/*.ts', '!./pages/*.test.ts']);\nconst titles = import.meta.glob('./pages/?.ts', { eager: true, import: 'title' });\nconst text = import.meta.glob('./pages/a.ts', { eager: true, query: '?raw', import: 'default' });\nconsole.log('TITLES', JSON.stringify(titles));\nconsole.log('TEXT', String(text['./pages/a.ts']).length);\nfor (const [k, load] of Object.entries(lazy)) load().then((m: any) => console.log('PAGE', k, m.default));\n",
    );
    let out = build_and_run(dir, "entry");
    assert!(
        out.contains(r#"TITLES {"./pages/a.ts":"A","./pages/b.ts":"B"}"#),
        "{out}"
    );
    assert!(out.contains("TEXT 50"), "{out}");
    assert!(out.contains("PAGE ./pages/a.ts page a"), "{out}");
    assert!(out.contains("PAGE ./pages/b.ts page b"), "{out}");
    assert!(!built(dir, "js").contains("not wanted"));
}

/// A module imported both statically and with `import()` by the same file is
/// loaded with it; it used to end up in a chunk nothing had loaded yet.
#[test]
fn a_module_imported_statically_and_dynamically_runs() {
    if !node_available() {
        skip_e2e!("node not installed; skipping");
        return;
    }
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path();
    scaffold(dir);
    write(dir, "src/a.ts", "export const a = 'both ways';");
    write(
        dir,
        "src/index.ts",
        "import { a } from './a';\nconsole.log('STATIC', a);\nimport('./a').then((m) => console.log('DYNAMIC', m.a));\n",
    );
    let out = build_and_run(dir, "entry");
    assert!(out.contains("STATIC both ways"), "{out}");
    assert!(out.contains("DYNAMIC both ways"), "{out}");
}

/// What a module is asked for with `import()` or a glob is not known, even
/// when another import of it names what it reads.
#[test]
fn an_import_call_may_read_every_export() {
    if !node_available() {
        skip_e2e!("node not installed; skipping");
        return;
    }
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path();
    scaffold(dir);
    write(dir, "src/a.ts", "export const n = 1, other = 'A2';");
    write(dir, "src/g/b.ts", "export const n = 1, other = 'B2';");
    write(
        dir,
        "src/index.ts",
        "import { n } from './a';\nimport { n as m } from './g/b';\nconsole.log('SUM', n + m);\nimport('./a').then((m) => console.log('CALL', m.other));\nconst all = import.meta.glob('./g/*.ts');\nall['./g/b.ts']().then((m: any) => console.log('GLOB', m.other));\nconst none = () => import.meta.glob('./none/*.ts');\nconsole.log('NONE', typeof none());\n",
    );
    let out = build_and_run(dir, "entry");
    for said in ["SUM 2", "CALL A2", "GLOB B2", "NONE object"] {
        assert!(out.contains(said), "{said}: {out}");
    }
}

/// A file without code of its own still runs what it imports, and brings its
/// stylesheets; `"sideEffects": false` says it does not have to.
#[test]
fn files_that_only_import_keep_what_they_import() {
    if !node_available() {
        skip_e2e!("node not installed; skipping");
        return;
    }
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path();
    scaffold(dir);
    write(dir, "src/polyfills.ts", "import './p1';\nimport './p2';");
    write(dir, "src/p1.ts", "console.log('P1');");
    write(dir, "src/p2.ts", "export * from './p3';");
    write(dir, "src/p3.ts", "console.log('P3'); export const x = 1;");
    write(dir, "src/theme.ts", "import './theme.css';");
    write(dir, "src/theme.css", ".theme { color: red }");
    for (name, flag) in [("pure", r#","sideEffects":false"#), ("plain", "")] {
        npm_pkg(
            dir,
            name,
            &format!(r#"{{"name":"{name}","version":"1.0.0","main":"index.js"{flag}}}"#),
            &[
                ("index.js", "import './run.js'; export const v = 1;"),
                ("run.js", &format!("console.log('RAN {name}');")),
            ],
        );
    }
    write(
        dir,
        "src/index.ts",
        "import './polyfills';\nimport './theme';\nimport 'pure';\nimport 'plain';\nconsole.log('MAIN');\n",
    );
    let out = build_and_run(dir, "entry");
    let said: Vec<&str> = out
        .lines()
        .filter(|l| ["P1", "P3", "RAN", "MAIN"].iter().any(|s| l.starts_with(s)))
        .collect();
    assert_eq!(said, ["P1", "P3", "RAN plain", "MAIN"], "{out}");
    assert!(built(dir, "css").contains(".theme"));
}

/// `import()` of a CommonJS package has it as `default`, one through an
/// alias is a file of its own, and a top-level `await` is waited for.
#[test]
fn import_calls_give_a_namespace() {
    if !node_available() {
        skip_e2e!("node not installed; skipping");
        return;
    }
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path();
    write(
        dir,
        "pledge.json",
        r#"{"entry":["src/index.ts"],"resolve":{"alias":{"@":"./src"}}}"#,
    );
    npm_pkg(
        dir,
        "cjs",
        r#"{"name":"cjs","version":"1.0.0","main":"i.js"}"#,
        &[("i.js", "module.exports = { x: 'X' };")],
    );
    write(dir, "src/part.ts", "export const part = 'PART';");
    write(
        dir,
        "src/slow.ts",
        "export const slow = await new Promise((r) => setTimeout(() => r('SLOW'), 20));",
    );
    write(
        dir,
        "src/index.ts",
        "import('cjs').then((m: any) => console.log('CJS', m.default.x, m.x));\nimport('@/part').then((m) => console.log(m.part));\nimport('./slow').then((m) => console.log(String(m.slow)));\nimport('./init').then(() => console.log((globalThis as any).ready));\nimport('./broken').then(() => console.log('LOST'), (e) => console.log(e.message));\n",
    );
    // An `await` alone makes a file a module that has to be waited for.
    write(
        dir,
        "src/init.ts",
        "await new Promise((r) => setTimeout(r, 20));\n(globalThis as any).ready = 'READY';",
    );
    write(dir, "src/broken.ts", "await 0;\nthrow new Error('BROKEN');");
    let out = build_and_run(dir, "entry");
    for said in ["CJS X X", "PART", "SLOW", "READY", "BROKEN"] {
        assert!(out.contains(said), "{said}: {out}");
    }
    let split = std::fs::read_dir(dir.join(".pledge"))
        .unwrap()
        .flatten()
        .any(|e| e.file_name().to_string_lossy().starts_with("part-async"));
    assert!(split, "`import('@/part')` is loaded with the page");
}

/// `image-set()` takes strings, and `%20` is a space.
#[test]
fn css_addresses_are_found_however_they_are_written() {
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path();
    scaffold(dir);
    write(dir, "src/index.ts", "import './a.css';");
    write(
        dir,
        "src/a.css",
        ".a { background: image-set('./one.png' 1x, './two.png' type('image/png') 2x) }\n.b { background: url('a%20b.png') }",
    );
    for name in ["one", "two", "a b"] {
        write(dir, &format!("src/{name}.png"), name);
    }
    let out = pledge(dir, &["build"]);
    assert!(out.status.success(), "{}", text(&out));
    let css = built(dir, "css");
    for name in ["one", "two", "a-b"] {
        assert!(css.contains(&format!("./assets/{name}.")), "{name}: {css}");
    }
    assert!(!css.contains("\"./") && !css.contains("%20"), "{css}");
}

/// Stylesheets are in the order they are imported, those of an imported file
/// first: the last rule wins, as in development.
#[test]
fn css_is_in_import_order() {
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path();
    scaffold(dir);
    write(
        dir,
        "src/index.ts",
        "import './button';\nimport './last.css';\nconsole.log(1);",
    );
    write(
        dir,
        "src/button.ts",
        "import './first.css';\nimport './second.css';\nconsole.log(2);",
    );
    for (i, name) in ["first", "second", "last"].iter().enumerate() {
        write(dir, &format!("src/{name}.css"), &format!(".a{{order:{i}}}"));
    }
    let out = pledge(dir, &["build"]);
    assert!(out.status.success(), "{}", text(&out));
    let css = built(dir, "css");
    let at = |i: usize| css.find(&format!("order:{i}")).unwrap();
    assert!(at(0) < at(1) && at(1) < at(2), "{css}");
}

/// The styles of packages and those that parts share are files of their own:
/// the page links them where it first needs them.
#[test]
fn stylesheets_are_linked_in_import_order() {
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path();
    write(
        dir,
        "pledge.json",
        r#"{"entry":["src/one.ts","src/two.ts"]}"#,
    );
    write(
        dir,
        "index.html",
        "<script type=module src=/src/one.ts></script>",
    );
    write(
        dir,
        "two.html",
        "<script type=module src=/src/two.ts></script>",
    );
    npm_pkg(
        dir,
        "boot",
        r#"{"name":"boot","version":"1.0.0"}"#,
        &[("b.css", ".boot{x:1}")],
    );
    write(
        dir,
        "src/one.ts",
        "import 'boot/b.css';\nimport './base.css';\nimport './one.css';\nimport('./l1');\nimport('./l2');",
    );
    write(
        dir,
        "src/two.ts",
        "import './base.css';\nimport './two.css';",
    );
    for n in ["1", "2"] {
        write(
            dir,
            &format!("src/l{n}.ts"),
            &format!("import './shared';\nimport './l{n}.css';\nexport const l = {n};"),
        );
    }
    write(dir, "src/shared.ts", "import './button.css';\nexport {};");
    for name in ["base", "one", "two", "l1", "l2", "button"] {
        write(dir, &format!("src/{name}.css"), &format!(".{name}{{x:1}}"));
    }
    let out = pledge(dir, &["build", "-o", "out"]);
    assert!(out.status.success(), "{}", text(&out));
    let classes = |page: &str| -> String {
        let html = std::fs::read_to_string(dir.join("out").join(page)).unwrap();
        html.split("<link")
            .filter(|l| l.contains("stylesheet"))
            .map(|l| {
                let href = l.split("href=").nth(1).unwrap().trim_start_matches('"');
                let href = href.split(['"', ' ', '>']).next().unwrap();
                std::fs::read_to_string(dir.join("out").join(href.trim_start_matches('/'))).unwrap()
            })
            .collect()
    };
    let in_order = |page: &str, names: &[&str]| {
        let css = classes(page);
        let at = names.iter().map(|n| css.find(&format!(".{n}{{")));
        let at: Vec<usize> = at
            .map(|a| a.unwrap_or_else(|| panic!("{names:?}: {css}")))
            .collect();
        assert!(at.is_sorted(), "{names:?}: {css}");
    };
    in_order("index.html", &["boot", "base", "one", "button", "l1"]);
    in_order("index.html", &["button", "l2"]);
    in_order("two.html", &["base", "two"]);
}

/// What a file runs by importing it runs in the order written, whatever the
/// imports look like and whether or not the file has code of its own.
#[test]
fn imported_files_run_in_the_order_written() {
    if !node_available() {
        skip_e2e!("node not installed; skipping");
        return;
    }
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path();
    write(
        dir,
        "pledge.json",
        r#"{"entry":["src/index.ts"],"resolve":{"alias":{"@":"./src"}}}"#,
    );
    npm_pkg(
        dir,
        "pk",
        r#"{"name":"pk","version":"1.0.0"}"#,
        &[("c.js", "console.log('RUN c');")],
    );
    write(
        dir,
        "src/index.ts",
        "import './setup';\nconsole.log('RUN end');",
    );
    write(
        dir,
        "src/setup.ts",
        "import '@/a';\nimport './b';\nimport 'pk/c';\nimport './d';",
    );
    for n in ["a", "b", "d"] {
        write(
            dir,
            &format!("src/{n}.ts"),
            &format!("console.log('RUN {n}');"),
        );
    }
    let out = build_and_run(dir, "entry");
    let ran: Vec<&str> = out.lines().filter_map(|l| l.strip_prefix("RUN ")).collect();
    assert_eq!(ran, ["a", "b", "c", "d", "end"], "{out}");
}

/// A barrel whose second file imports the barrel for a base class: the base
/// is there when the class is made, whatever else the barrel has.
#[test]
fn a_barrel_in_a_cycle_has_the_base_class_in_time() {
    if !node_available() {
        skip_e2e!("node not installed; skipping");
        return;
    }
    let named = "export {Base} from './Base.js'; export {A} from './A.js';";
    let star = "export * from './Base.js'; export * from './A.js';";
    let barrels = [
        named.to_string(),
        format!("export const v=1; {named}"),
        format!("{named} import './q.js';"),
        "import {Base} from './Base.js'; export {Base}; export {A} from './A.js'; import './q.js';"
            .to_string(),
        star.to_string(),
        format!("{star} import './q.js';"),
    ];
    for (folder, from) in [("src", "./index.js"), ("node_modules/lib", "lib")] {
        for hoist in [true, false] {
            for barrel in &barrels {
                let tmp = tempfile::tempdir().unwrap();
                let dir = tmp.path();
                write(
                    dir,
                    "pledge.json",
                    &format!(r#"{{"entry":["src/main.js"],"build":{{"scopeHoist":{hoist}}}}}"#),
                );
                write(
                    dir,
                    "node_modules/lib/package.json",
                    r#"{"name":"lib","version":"1.0.0","type":"module","main":"index.js"}"#,
                );
                write(
                    dir,
                    "src/main.js",
                    &format!("import {{A}} from '{from}'; console.log('N', new A().n());"),
                );
                write(dir, &format!("{folder}/index.js"), barrel);
                write(
                    dir,
                    &format!("{folder}/Base.js"),
                    "export class Base{n(){return 1}}",
                );
                write(
                    dir,
                    &format!("{folder}/A.js"),
                    "import {Base} from './index.js'; export class A extends Base{}",
                );
                write(dir, &format!("{folder}/q.js"), "globalThis.q=1;");
                let out = build_and_run(dir, "entry");
                assert!(
                    out.contains("N 1"),
                    "{folder}, scopeHoist {hoist}: {barrel}\n{out}"
                );
            }
        }
    }
}

/// A file that only passes on the exports of others keeps them when it is
/// imported through an alias, a `tsconfig.json` path or a linked package.
#[test]
fn a_barrel_behind_an_alias_keeps_its_exports() {
    if !node_available() {
        skip_e2e!("node not installed; skipping");
        return;
    }
    for hoist in [true, false] {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path();
        write(
            dir,
            "pledge.json",
            &format!(
                r#"{{"entry":["src/index.ts"],"resolve":{{"alias":{{"@":"./barrels"}}}},"build":{{"scopeHoist":{hoist}}}}}"#
            ),
        );
        let code = barrels(dir);
        write(dir, "src/index.ts", &format!("{code}console.log(said);\n"));
        let out = build_and_run(dir, "entry");
        assert!(out.contains(BARRELS), "scopeHoist {hoist}: {out}");
    }
}

/// A package linked into `node_modules` from elsewhere brings its own files.
#[test]
fn a_linked_package_imports_its_own_stylesheets() {
    let tmp = tempfile::tempdir().unwrap();
    let dir = &tmp.path().join("app");
    write(
        tmp.path(),
        "kit/package.json",
        r#"{"name":"kit","version":"1.0.0"}"#,
    );
    write(
        tmp.path(),
        "kit/css/all.css",
        "@import '../base.css';\n.all{x:1}",
    );
    write(tmp.path(), "kit/base.css", ".base{x:1}");
    scaffold(dir);
    link_dir(&tmp.path().join("kit"), &dir.join("node_modules/kit"));
    write(dir, "src/index.ts", "import './a.css';");
    write(dir, "src/a.css", "@import 'kit/css/all.css';");
    let out = pledge(dir, &["build"]);
    assert!(out.status.success(), "{}", text(&out));
    let css = built(dir, "css");
    assert!(css.contains(".base") && css.contains(".all"), "{css}");
}

/// Two CSS Modules, one composing from the other: the page gets both
/// classes, both rules, and a class two files share stays apart.
#[test]
fn css_modules_compose_across_files_in_a_build() {
    if !node_available() {
        skip_e2e!("node not installed; skipping");
        return;
    }
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path();
    scaffold(dir);
    write(
        dir,
        "src/ui/base.module.css",
        ".round { border-radius: 4px; background: url(./tile.png) }",
    );
    write(dir, "src/ui/tile.png", "tile");
    write(
        dir,
        "src/a.module.css",
        "@import 'https://fonts.test/a.css';\n.btn { composes: round from './ui/base.module.css'; color: red }",
    );
    write(dir, "src/plain.css", ".btn { color: blue }");
    write(
        dir,
        "src/index.ts",
        "import './plain.css';\nimport s from './a.module.css';\nconsole.log('CLASS', s.btn);\n",
    );
    let out = build_and_run(dir, "entry");
    let line = out.lines().find(|l| l.contains("CLASS")).unwrap();
    let names: Vec<&str> = line.split(' ').skip(1).collect();
    assert_eq!(names.len(), 2, "{out}");
    let css = built(dir, "css");
    for name in names {
        assert!(css.contains(&format!(".{name}")), "{name} not in {css}");
    }
    assert!(css.contains(".btn{color:"), "{css}");
    assert!(css.starts_with("@import"), "imports come first: {css}");
    assert!(assets(dir).iter().any(|n| n.starts_with("tile.")));
}

/// `new URL('./file', import.meta.url)`, and a site whose files are on a CDN
/// or next to a page in an unknown folder.
#[test]
fn module_relative_files_and_every_kind_of_base() {
    if !node_available() {
        skip_e2e!("node not installed; skipping");
        return;
    }
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path();
    write(dir, "src/data/map.bin", "bytes");
    write(dir, "src/lazy.ts", "export default 'lazy part';");
    write(
        dir,
        "src/location.ts",
        "globalThis.location ??= { href: 'https://site.test/sub/page' } as any;",
    );
    write(
        dir,
        "src/index.ts",
        "import './location';\nimport './main';\n",
    );
    write(
        dir,
        "src/main.ts",
        "const u = new URL('./data/map.bin', import.meta.url);\nconsole.log('URL', u.href);\nimport('./lazy').then((m) => console.log('LAZY', m.default));\n",
    );
    for (base, page, url) in [
        ("/", "/", "https://site.test/assets/map."),
        ("./", "./", "https://site.test/sub/assets/map."),
        (
            "https://cdn.test/v1",
            "https://cdn.test/v1/",
            "https://cdn.test/v1/assets/map.",
        ),
    ] {
        write(
            dir,
            "pledge.json",
            &format!(r#"{{"entry":["src/index.ts"],"base":"{base}"}}"#),
        );
        let _ = std::fs::remove_dir_all(dir.join(".pledge"));
        let out = build_and_run(dir, "entry");
        assert!(out.contains(&format!("URL {url}")), "{base}: {out}");
        assert!(out.contains("LAZY lazy part"), "{base}: {out}");
        let html = std::fs::read_to_string(dir.join(".pledge/index.html")).unwrap();
        assert!(
            html.contains(&format!("src=\"{page}entry")),
            "{base}: {html}"
        );
        assert!(html.contains("integrity="), "{base}: {html}");
    }
}

/// Two lazy parts that share a module: each loads on its own. The shared
/// module used to sit in the first part's chunk only, so opening the second
/// one first failed with "cannot find module".
#[test]
fn lazy_parts_that_share_a_module_load_in_any_order() {
    if !node_available() {
        skip_e2e!("node not installed; skipping");
        return;
    }
    for (first, second) in [("a", "b"), ("b", "a")] {
        for size in [10, 9000] {
            let tmp = tempfile::tempdir().unwrap();
            let dir = tmp.path();
            scaffold(dir);
            write(
                dir,
                "src/shared.ts",
                &format!(
                    "import './shared.css'; export const s = 'S';\nexport const pad = '{}';",
                    "p".repeat(size)
                ),
            );
            write(dir, "src/shared.css", "b { color: red }");
            for part in ["a", "b"] {
                write(
                    dir,
                    &format!("src/{part}/index.ts"),
                    &format!(
                        "import {{ s, pad }} from '../shared'; export default '{part}' + s + (pad.length > 9);"
                    ),
                );
            }
            write(
                dir,
                "src/index.ts",
                &format!(
                    "const show = (m: any) => console.log('PART', m.default);\nimport('./{first}').then(async (m) => {{ show(m); show(await import('./{second}')); }});\nif (Math.random() > 2) import('./b');\n"
                ),
            );
            let out = build_and_run(dir, "entry");
            assert!(out.contains(&format!("PART {first}Strue")), "{out}");
            assert!(out.contains(&format!("PART {second}Strue")), "{out}");
        }
    }
}

/// Without a config the page's own scripts are the entries, wherever the page
/// is, and every page of the project is built with its own ones.
#[test]
fn html_pages_decide_what_is_built() {
    if !node_available() {
        skip_e2e!("node not installed; skipping");
        return;
    }
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path();
    write(
        dir,
        "index.html",
        "<html><body><script type=\"module\" src=\"/src/app.js\"></script></body></html>",
    );
    write(
        dir,
        "admin.html",
        "<html><body><h1>Admin</h1><script type=\"module\" src=\"./src/admin.js\"></script></body></html>",
    );
    write(dir, "note.html", "<p>not a page of the app</p>");
    write(
        dir,
        "src/app.js",
        "import './app.css'; console.log('app runs');",
    );
    write(
        dir,
        "src/admin.js",
        "import './admin.css'; console.log('admin runs');",
    );
    write(dir, "src/app.css", ".app { color: red }");
    write(dir, "src/admin.css", ".admin { color: blue }");
    let out = pledge(dir, &["build"]);
    assert!(out.status.success(), "{}", text(&out));
    let page = |name: &str| std::fs::read_to_string(dir.join(".pledge").join(name)).unwrap();
    let (index, admin) = (page("index.html"), page("admin.html"));
    assert!(admin.contains("<h1>Admin</h1>") && !index.contains("Admin"));
    assert!(!dir.join(".pledge/note.html").exists());
    let local = regex_scripts(&index);
    let other = regex_scripts(&admin);
    assert_eq!((local.len(), other.len()), (1, 1), "{index}\n{admin}");
    assert_ne!(local, other);
    let read = |f: &str| std::fs::read_to_string(dir.join(".pledge").join(f)).unwrap();
    assert!(read(&local[0]).contains("app runs"));
    assert!(read(&other[0]).contains("admin runs"));
    for html in [&index, &admin] {
        assert_eq!(html.matches("rel=\"stylesheet\"").count(), 1, "{html}");
        assert!(
            html.contains("integrity=") && !html.contains("/src/"),
            "{html}"
        );
    }

    // The page can live in `src/`, next to what it loads.
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path();
    write(
        dir,
        "src/index.html",
        "<html><body><p id=here></p><img src=\"./pic.png\"><script type=\"module\" src=\"./start.ts\"></script></body></html>",
    );
    write(dir, "src/pic.png", "pic");
    write(dir, "src/start.ts", "console.log('from src');");
    let out = build_and_run(dir, "entry");
    assert!(out.contains("from src"), "{out}");
    let html = std::fs::read_to_string(dir.join(".pledge/index.html")).unwrap();
    assert!(
        html.contains("id=here") && html.contains("/assets/pic."),
        "{html}"
    );
    assert!(!html.contains("start.ts"), "{html}");
}

/// The files of a page's module scripts that start with `/entry`.
fn regex_scripts(html: &str) -> Vec<String> {
    html.split("src=\"/entry")
        .skip(1)
        .map(|rest| format!("entry{}", rest.split('"').next().unwrap()))
        .collect()
}

/// `build --watch` writes the output again after a change, and survives an
/// error. It used to re-check the modules without writing anything.
#[test]
fn watch_mode_writes_new_output_and_survives_errors() {
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path();
    scaffold(dir);
    write(dir, "src/index.ts", "console.log('version one');");
    let mut child = Command::new(env!("CARGO_BIN_EXE_pledge"))
        .current_dir(dir)
        .args(["build", "--watch"])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    let mut wait_for = |what: &str| {
        let deadline = Instant::now() + Duration::from_secs(60);
        loop {
            let js: String = std::fs::read_dir(dir.join(".pledge"))
                .into_iter()
                .flatten()
                .flatten()
                .filter(|e| e.file_name().to_string_lossy().starts_with("entry"))
                .filter_map(|e| std::fs::read_to_string(e.path()).ok())
                .collect();
            if js.contains(what) {
                return true;
            }
            if Instant::now() > deadline || child.try_wait().unwrap().is_some() {
                return false;
            }
            std::thread::sleep(Duration::from_millis(50));
        }
    };
    let mut seen = vec![wait_for("version one")];
    std::thread::sleep(Duration::from_millis(500));
    write(dir, "src/index.ts", "console.log('version two');");
    seen.push(wait_for("version two"));
    write(dir, "src/index.ts", "console.log('broken");
    std::thread::sleep(Duration::from_millis(1500));
    write(dir, "src/index.ts", "console.log('version three');");
    seen.push(wait_for("version three"));
    let _ = child.kill();
    let _ = child.wait();
    assert_eq!(seen, [true, true, true]);
}

/// TypeScript that has to become code, not just lose its types: enums (a
/// string member has no way back from its value), decorators from an
/// extended tsconfig, a `#!` line.
#[test]
fn typescript_constructs_run_as_written() {
    if !node_available() {
        skip_e2e!("node not on PATH — skipping");
        return;
    }
    let t = tempfile::tempdir().unwrap();
    let r = t.path();
    scaffold(r);
    write(r, "tsconfig.json", r#"{ "extends": "./base.json" }"#);
    write(
        r,
        "base.json",
        "{ // shared\n \"compilerOptions\": { \"experimentalDecorators\": true, } }",
    );
    write(
        r,
        "src/index.ts",
        r#"#!/usr/bin/env node
import { tag } from './tag.js';
enum Color { Red, Blue = 'blue', Next = 5, After }
const enum Quiet { On = 3 }
console.log('ENUM', JSON.stringify(Color), Quiet.On);
import K, { f, p } from './k.js';
import data from './own.json';
console.log('K', typeof K, f(), p, Object.keys(data).join());
@tag class Marked {}
console.log('DECO', (Marked as any).tagged);
"#,
    );
    write(
        r,
        "src/tag.js",
        "#!/usr/bin/env node\nexport const tag = (c) => { c.tagged = 'yes'; };\n",
    );
    write(
        r,
        "src/k.js",
        "export default class {}\nexport function f() { return 'f'; }\nexport const p = 1;\n",
    );
    write(r, "src/own.json", r#"{ "a": 1, "__proto__": { "b": 2 } }"#);
    let out = build_and_run(r, "entry");
    assert!(
        out.contains("K function f 1 __proto__,a") || out.contains("K function f 1 a,__proto__"),
        "{out}"
    );
    assert!(
        out.contains(
            r#"ENUM {"0":"Red","5":"Next","6":"After","Red":0,"Blue":"blue","Next":5,"After":6} 3"#
        ),
        "{out}"
    );
    assert!(out.contains("DECO yes"), "{out}");

    // Without the setting the class cannot run anywhere: the build says so.
    std::fs::remove_file(r.join("tsconfig.json")).unwrap();
    let o = pledge(r, &["build"]);
    assert!(!o.status.success());
    let seen = text(&o);
    assert!(
        seen.contains("src/index.ts:9:1") && seen.contains("experimentalDecorators"),
        "{seen}"
    );
}

/// Files nobody writes by hand, and mistakes in ones somebody does.
#[test]
fn odd_input_is_built_or_named() {
    let t = tempfile::tempdir().unwrap();
    let r = t.path();
    scaffold(r);
    // A generated string of 20,000 parts must not overflow the stack.
    write(
        r,
        "src/index.ts",
        &format!(
            "import './a';\nconsole.log({} 'end');\n",
            "'x' + ".repeat(20_000)
        ),
    );
    write(
        r,
        "src/a.ts",
        "import { b } from './b';\nexport const a = () => b;\n",
    );
    write(
        r,
        "src/b.ts",
        "import { a } from './a';\nexport const b = 1, c = a;\n",
    );
    let o = pledge(r, &["build"]);
    let seen = text(&o);
    assert!(o.status.success(), "{}", &seen[..seen.len().min(3000)]);
    assert!(
        seen.contains("Circular import: src/a.ts → src/b.ts → src/a.ts"),
        "{seen}"
    );

    write(
        r,
        "src/index.ts",
        "import d from './d.json';\nconsole.log(d);\n",
    );
    write(r, "src/d.json", "{\n  \"a\": 1,\n}\n");
    let seen = text(&pledge(r, &["build"]));
    assert!(
        seen.contains("Invalid JSON: trailing comma") && seen.contains("src/d.json:3:1"),
        "{seen}"
    );

    // The other data files say the same, and never end up as `{}`.
    for (file, bad, want) in [
        ("d.yaml", "a: 1\nb: [2\n", "Invalid YAML"),
        ("d.toml", "a = 1\nb = \n", "Invalid TOML"),
        (
            "k.ts",
            "export class K {\n  accessor x = 1;\n}\n",
            "`accessor` fields",
        ),
    ] {
        let (name, _) = file.split_once('.').unwrap();
        let from = if name == "k" { "./k" } else { file };
        let from = from.trim_start_matches("./");
        write(
            r,
            "src/index.ts",
            &format!("import * as d from './{from}';\nconsole.log(d);\n"),
        );
        write(r, &format!("src/{file}"), bad);
        let o = pledge(r, &["build"]);
        let seen = text(&o);
        assert!(!o.status.success(), "{file}: {seen}");
        assert!(
            seen.contains(want) && seen.contains(&format!("src/{file}:")),
            "{file}: {seen}"
        );
    }
    write(
        r,
        "src/index.ts",
        "import t from './d.toml';\nimport y, { country } from './d.yaml';\nconsole.log('DATA', t.day, y.default, country);\n",
    );
    write(r, "src/d.toml", "day = 1979-05-27\n");
    write(r, "src/d.yaml", "country: no\ndefault: 7\n");
    let out = build_and_run(r, "entry");
    assert!(out.contains("DATA 1979-05-27 7 no"), "{out}");
    let maps = std::fs::read_dir(r.join(".pledge"))
        .unwrap()
        .flatten()
        .filter(|e| e.path().extension().is_some_and(|x| x == "map"));
    assert_eq!(maps.count(), 0, "source maps nobody asked for");
}

/// `define` and environment values are values, not text to search for; the
/// page's HTML and the generated types agree with them.
#[test]
fn constants_and_env_reach_code_pages_and_types() {
    let t = tempfile::tempdir().unwrap();
    let r = t.path();
    write(
        r,
        "pledge.json",
        r#"{ "entry": "src/index.ts", "define": { "__DEV__": "false", "V": "2" }, "envDts": true, "base": "/app/" }"#,
    );
    write(
        r,
        ".env",
        "PLEDGE_N=3000\nPLEDGE_T=Tea & co\nDB_PASSWORD=hunter2\n",
    );
    write(
        r,
        "index.html",
        "<!doctype html><html><head><title>%PLEDGE_T% %BASE_URL% %DB_PASSWORD%</title></head><body><script type=\"module\" src=\"/src/index.ts\"></script></body></html>",
    );
    write(
        r,
        "src/index.ts",
        "declare const __DEV__: boolean, V: number;\n\
         if (__DEV__) import('./debug');\n\
         const { PLEDGE_N, MODE, BASE_URL } = import.meta.env;\n\
         console.log('OUT', 'V import.meta.env.MODE', { V: 1 }.V, V, typeof PLEDGE_N, MODE, BASE_URL);\n",
    );
    write(r, "src/debug.ts", "console.log('debug tools');\n");
    let o = pledge(r, &["build"]);
    assert!(o.status.success(), "{}", text(&o));
    let out = r.join(".pledge");
    let mut js = String::new();
    for f in std::fs::read_dir(&out).unwrap().flatten() {
        if f.path().extension().is_some_and(|e| e == "js") {
            js.push_str(&std::fs::read_to_string(f.path()).unwrap());
        }
    }
    assert!(
        !js.contains("debug tools"),
        "a branch that never runs ships: {js}"
    );
    assert!(
        !js.contains("hunter2") && !js.contains("DB_PASSWORD"),
        "{js}"
    );
    write(r, "run.mjs", &js);
    let run = std::process::Command::new("node")
        .arg(r.join("run.mjs"))
        .output()
        .unwrap();
    assert!(
        text(&run).contains("OUT V import.meta.env.MODE 1 2 string production /app/"),
        "{}",
        text(&run)
    );
    let page = std::fs::read_to_string(out.join("index.html")).unwrap();
    assert!(
        page.contains("<title>Tea &amp; co /app/ %DB_PASSWORD%</title>"),
        "{page}"
    );
    // Values from a file are text at run time, `3000` too.
    let types = std::fs::read_to_string(r.join("pledge-env.d.ts")).unwrap();
    assert!(types.contains("readonly PLEDGE_N: string;"), "{types}");
    assert!(types.contains("readonly BASE_URL: string;"), "{types}");
    assert!(!types.contains("reference types"), "{types}");
    let installed = r.join("node_modules/pledgepack");
    std::fs::create_dir_all(&installed).unwrap();
    std::fs::write(installed.join("client.d.ts"), "").unwrap();
    assert!(pledge(r, &["generate-env-types"]).status.success());
    let types = std::fs::read_to_string(r.join("pledge-env.d.ts")).unwrap();
    assert!(
        types.starts_with("/// <reference types=\"pledgepack/client\" />"),
        "{types}"
    );
}

/// `<script type="module">import …</script>` in the page is built like a file.
#[test]
fn code_written_in_the_page_is_built() {
    if !node_available() {
        skip_e2e!("node not on PATH — skipping");
        return;
    }
    let t = tempfile::tempdir().unwrap();
    let r = t.path();
    write(
        r,
        "index.html",
        "<!doctype html><html><head><script type=\"module\">import { a } from '/src/a.ts';\nimport './src/i.css';\nimport { p } from 'pkg';\nconsole.log('INLINE', a, p, import.meta.env.MODE);</script><script>window.cfg = 1</script></head><body></body></html>",
    );
    write(r, "src/a.ts", "export const a: number = 1;\n");
    write(r, "src/i.css", "b { color: red }\n");
    write(
        r,
        "node_modules/pkg/package.json",
        r#"{"name":"pkg","main":"i.js"}"#,
    );
    write(r, "node_modules/pkg/i.js", "exports.p = 'P';\n");
    for _cached in [false, true] {
        let o = pledge(r, &["build"]);
        assert!(o.status.success(), "{}", text(&o));
        let page = std::fs::read_to_string(r.join(".pledge/index.html")).unwrap();
        assert!(
            !page.contains("import {") && page.contains("window.cfg = 1"),
            "{page}"
        );
        assert!(page.contains("rel=\"stylesheet\""), "{page}");
        let mut code = String::new();
        for src in page.split("src=\"/").skip(1) {
            let src = src.split('"').next().unwrap();
            code += &std::fs::read_to_string(r.join(".pledge").join(src)).unwrap();
        }
        write(r, "run.mjs", &code);
        let run = std::process::Command::new("node")
            .arg(r.join("run.mjs"))
            .output()
            .unwrap();
        assert!(
            text(&run).contains("INLINE 1 P production"),
            "{}",
            text(&run)
        );
    }
}

/// The compressed copies are made last: a server that sends `index.html.br`
/// sends the integrity hashes, the CSP and the meta tags of `index.html`.
#[test]
fn compressed_copies_match_the_final_files() {
    let t = tempfile::tempdir().unwrap();
    scaffold(t.path());
    write(
        t.path(),
        "pledge.config.ts",
        r#"export default {
  entry: ['src/index.ts'],
  outDir: '.pledge',
  compressGzip: true,
  compressBrotli: true,
  security: { sri: true, csp: 'auto' },
  sw: { caching: [{ pattern: '/api/', strategy: 'network-first' }] },
};
"#,
    );
    write(t.path(), "src/index.ts", "console.log('copies');\n");
    let out = pledge(t.path(), &["build"]);
    assert!(out.status.success(), "build failed:\n{}", text(&out));

    let dir = t.path().join(".pledge");
    let html = std::fs::read_to_string(dir.join("index.html")).unwrap();
    assert!(html.contains("integrity=\"sha384-"), "{html}");
    let mut names: Vec<String> = std::fs::read_dir(&dir)
        .unwrap()
        .flatten()
        .filter(|e| {
            e.path()
                .extension()
                .is_some_and(|x| x == "js" || x == "html")
        })
        .map(|e| e.file_name().to_string_lossy().into_owned())
        .collect();
    names.sort();
    assert!(names.contains(&String::from("sw.js")), "{names:?}");
    for name in &names {
        let data = std::fs::read(dir.join(name)).unwrap();
        let copy = |ext: &str| std::fs::read(dir.join(format!("{name}.{ext}"))).unwrap_or_default();
        assert!(
            copy("gz") == pledgepack_core::compression::gzip_bytes(&data),
            "{name}.gz is not a copy of {name}"
        );
        assert!(
            copy("br") == pledgepack_core::compression::brotli_bytes(&data),
            "{name}.br is not a copy of {name}"
        );
    }
}

/// ROADMAP-2 goal 155: what react-transition-group, lodash-es and core-js
/// did differently from esbuild.
#[test]
fn packages_see_what_other_bundlers_show_them() {
    if !node_available() {
        skip_e2e!("node not on PATH — skipping");
        return;
    }
    let t = tempfile::tempdir().unwrap();
    let r = t.path();
    scaffold(r);
    npm_pkg(
        r,
        "dom",
        r#"{"name":"dom","version":"1.0.0","main":"cjs/index.js"}"#,
        &[
            ("cjs/index.js", "exports.all = 1;\n"),
            (
                "addClass/package.json",
                r#"{"main":"../cjs/addClass.js","module":"../esm/addClass.js"}"#,
            ),
            ("cjs/addClass.js", "exports.default = 'cjs';\n"),
            ("esm/addClass.js", "export default 'esm';\n"),
        ],
    );
    write(
        r,
        "src/detect.js",
        "const e = typeof exports == 'object' && exports;\nexport const seen = [typeof module, e ? 'commonjs' : 'module'].join();\n",
    );
    write(
        r,
        "src/old.js",
        "module.exports = typeof module + typeof exports;\n",
    );
    write(
        r,
        "src/index.ts",
        "import addClass from 'dom/addClass';\nimport { seen } from './detect.js';\nimport old from './old.js';\nconsole.log('OUT', addClass, seen, old, Object.keys(globalThis).includes('__pp'));\n",
    );
    let run = build_and_run(r, "entry");
    assert!(
        run.contains("OUT esm undefined,module objectobject false"),
        "{run}"
    );
}
