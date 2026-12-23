//! `pledge dev` driven in a real browser (Chromium through Playwright, see
//! `tests/browser/harness.mjs`) with a real React app.
//!
//! These tests need node, Playwright and React packages. React, ReactDOM,
//! scheduler and react-refresh are copied from `$PLEDGE_REACT_PACKAGES` (a
//! `node_modules` directory or a pnpm store) or the sibling pledgejs
//! checkout's pnpm store. When any piece is missing the test prints why and
//! passes without checking (CI without a browser).

#[macro_use]
#[path = "support/skip.rs"]
mod skip;

use serde_json::Value;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

fn write(root: &Path, rel: &str, body: &str) {
    let p = root.join(rel);
    std::fs::create_dir_all(p.parent().unwrap()).unwrap();
    std::fs::write(p, body).unwrap();
}

fn copy_dir(from: &Path, to: &Path) {
    std::fs::create_dir_all(to).unwrap();
    for e in std::fs::read_dir(from).unwrap().flatten() {
        let p = e.path();
        let t = to.join(e.file_name());
        if p.is_dir() {
            copy_dir(&p, &t);
        } else {
            std::fs::copy(&p, &t).unwrap();
        }
    }
}

/// Find `<name>` (pnpm store `<name>@<ver>…/node_modules/<name>` or plain
/// `node_modules/<name>`) under the candidate roots.
fn find_package(name: &str) -> Option<PathBuf> {
    let mut roots: Vec<PathBuf> = Vec::new();
    if let Ok(p) = std::env::var("PLEDGE_REACT_PACKAGES") {
        roots.push(PathBuf::from(p));
    }
    let sibling = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../../pledgejs/node_modules");
    roots.push(sibling.join(".pnpm"));
    roots.push(sibling);
    for r in roots {
        let plain = r.join(name);
        if plain.join("package.json").is_file() {
            return Some(plain);
        }
        let Ok(rd) = std::fs::read_dir(&r) else {
            continue;
        };
        let mut hits: Vec<PathBuf> = rd
            .flatten()
            .map(|e| e.path())
            .filter(|p| {
                p.file_name()
                    .and_then(|n| n.to_str())
                    .is_some_and(|n| n.starts_with(&format!("{name}@")))
            })
            .map(|p| p.join("node_modules").join(name))
            .filter(|p| p.join("package.json").is_file())
            .collect();
        hits.sort();
        if let Some(h) = hits.pop() {
            return Some(h);
        }
    }
    None
}

/// A React app with a counter component, or `None` when React packages
/// are not available.
fn react_app(dir: &Path, extra_head: &str) -> Option<()> {
    for name in ["react", "react-dom", "scheduler", "react-refresh"] {
        let Some(src) = find_package(name) else {
            skip_e2e!("{name} not found; skipping the browser check");
            return None;
        };
        copy_dir(&src, &dir.join("node_modules").join(name));
    }
    write(dir, "pledge.json", r#"{"framework":"react"}"#);
    write(
        dir,
        "index.html",
        &format!(
            "<!doctype html><html><head>{extra_head}<title>fr</title></head><body><div id=\"root\"></div><script type=\"module\" src=\"/src/main.tsx\"></script></body></html>\n"
        ),
    );
    write(
        dir,
        "src/main.tsx",
        "import { createRoot } from 'react-dom/client';\nimport { Counter } from './Counter';\ncreateRoot(document.getElementById('root')!).render(<Counter />);\n",
    );
    write(
        dir,
        "src/Counter.tsx",
        "import { useState } from 'react';\nexport function Counter() {\n  const [n, setN] = useState(0);\n  return <button id=\"b\" onClick={() => setN(n + 1)}>label-one {n}</button>;\n}\n",
    );
    write(
        dir,
        ".pledge/build-policy.json",
        r#"{ "schema_version": 2, "mode": "standard", "framework": "pledgestack", "entries": [],
  "dev": { "live_diagnostics": false, "allowed_hosts": ["localhost", "127.0.0.1"], "fast_refresh": true } }"#,
    );
    Some(())
}

struct Dev(Child);
impl Drop for Dev {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

fn free_port() -> u16 {
    std::net::TcpListener::bind("127.0.0.1:0")
        .unwrap()
        .local_addr()
        .unwrap()
        .port()
}

fn start_dev(dir: &Path) -> (Dev, u16) {
    start_dev_with(dir, &["--policy", ".pledge/build-policy.json"])
}

fn start_dev_with(dir: &Path, global: &[&str]) -> (Dev, u16) {
    let port = free_port();
    let child = Command::new(env!("CARGO_BIN_EXE_pledge"))
        .current_dir(dir)
        .args(global)
        .args(["dev", "--port", &port.to_string(), "--host", "127.0.0.1"])
        .env("NO_COLOR", "1")
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .expect("spawn pledge dev");
    let dev = Dev(child);
    let deadline = Instant::now() + Duration::from_secs(60);
    while Instant::now() < deadline {
        if std::net::TcpStream::connect(("127.0.0.1", port)).is_ok() {
            return (dev, port);
        }
        std::thread::sleep(Duration::from_millis(100));
    }
    panic!("pledge dev did not start");
}

fn browser(args: &[&str], env: &[(&str, &Path)]) -> Option<Value> {
    let harness = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../tests/browser/harness.mjs");
    let mut c = Command::new("node");
    c.arg(&harness).args(args);
    for (k, v) in env {
        c.env(k, v);
    }
    let o = match c.output() {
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
    assert!(
        o.status.success(),
        "harness failed: {stdout}{}",
        String::from_utf8_lossy(&o.stderr)
    );
    Some(serde_json::from_str(line).unwrap_or_else(|e| panic!("{e}: {stdout}")))
}

/// Clicks the counter twice, marks the window, edits the component's text
/// and waits for the new text.
const EDIT_STEPS: &str = r#"import { readFileSync, writeFileSync } from 'node:fs';
export default async (page, { until, sleep }) => {
  const file = process.env.FR_FILE;
  await page.click('#b');
  await page.click('#b');
  await until("document.getElementById('b').textContent === 'label-one 2'");
  await page.evaluate('window.__same_page = 1');
  await sleep(300);
  writeFileSync(file, readFileSync(file, 'utf8').replace('label-one', 'label-two'));
  const updated = await until("!!document.getElementById('b') && document.getElementById('b').textContent.startsWith('label-two')", 15000);
  return {
    updated,
    text: await page.evaluate("document.getElementById('b') && document.getElementById('b').textContent"),
    same_page: await page.evaluate('window.__same_page === 1'),
    tt_enforced: await page.evaluate("(() => { try { document.createElement('div').innerHTML = '<b>x</b>'; return false } catch (e) { return true } })()"),
  };
};
"#;

fn run_edit(dir: &Path, port: u16) -> Option<Value> {
    let steps = dir.join("steps.mjs");
    std::fs::write(&steps, EDIT_STEPS).unwrap();
    let url = format!("http://127.0.0.1:{port}/");
    let counter = dir.join("src/Counter.tsx");
    browser(
        &[
            "--url",
            &url,
            "--until",
            "!!document.getElementById('b')",
            "--timeout",
            "30000",
            "--steps",
            steps.to_str().unwrap(),
        ],
        &[("FR_FILE", &counter)],
    )
}

/// ROADMAP-2 goal 134 (CONTRACT-V3 §6, ↔ PJ-114): with `dev.fast_refresh`
/// a React app runs in `pledge dev` (CommonJS React pre-bundled into one
/// shared registry), and editing a component updates it in place: the
/// counter keeps its state and the page is not reloaded.
#[test]
fn fast_refresh_keeps_counter_state_in_the_browser() {
    let t = tempfile::tempdir().unwrap();
    let dir = t.path();
    if react_app(dir, "").is_none() {
        return;
    }
    let (_dev, port) = start_dev(dir);
    let Some(r) = run_edit(dir, port) else {
        return;
    };
    assert_eq!(r["timed_out"], false, "{r:#}");
    assert!(r["errors"].as_array().unwrap().is_empty(), "{r:#}");
    assert_eq!(r["steps"]["updated"], true, "{r:#}");
    assert_eq!(r["steps"]["text"], "label-two 2", "state lost: {r:#}");
    assert_eq!(r["steps"]["same_page"], true, "page reloaded: {r:#}");
    let deps = std::fs::read_dir(dir.join("node_modules/.pledge-deps"))
        .unwrap()
        .count();
    assert!(
        deps >= 4,
        "react, react-dom/client, jsx runtimes, refresh runtime"
    );
}

/// ROADMAP-2 goal 110 (dev side): the dev page — HMR client, refresh
/// runtime, pre-bundled React — runs and hot-updates under
/// `require-trusted-types-for 'script'` with only `pledge` and
/// `pledge#hmr` allowed, with no violation.
#[test]
fn dev_page_hot_updates_under_trusted_types_without_violations() {
    let t = tempfile::tempdir().unwrap();
    let dir = t.path();
    let csp = "<meta http-equiv=\"Content-Security-Policy\" content=\"require-trusted-types-for 'script'; trusted-types pledge pledge#hmr\">";
    if react_app(dir, csp).is_none() {
        return;
    }
    let (_dev, port) = start_dev(dir);
    let Some(r) = run_edit(dir, port) else {
        return;
    };
    assert_eq!(r["steps"]["tt_enforced"], true, "CSP not active: {r:#}");
    assert_eq!(r["steps"]["updated"], true, "{r:#}");
    // The only violation is the probe's own `innerHTML` write.
    let others: Vec<&Value> = r["violations"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|v| !v["sample"].as_str().unwrap_or("").contains("<b>x</b>"))
        .collect();
    assert!(others.is_empty(), "{r:#}");
    assert!(r["errors"].as_array().unwrap().is_empty(), "{r:#}");
}

/// A project with `react-refresh` installed gets Fast Refresh without a
/// policy; a change of a component's hooks starts it afresh.
#[test]
fn fast_refresh_works_in_a_plain_react_project() {
    let t = tempfile::tempdir().unwrap();
    let dir = t.path();
    if react_app(dir, "").is_none() {
        return;
    }
    std::fs::remove_dir_all(dir.join(".pledge")).unwrap();
    let (_dev, port) = start_dev_with(dir, &[]);
    let Some(r) = run_edit(dir, port) else {
        return;
    };
    assert!(r["errors"].as_array().unwrap().is_empty(), "{r:#}");
    assert_eq!(r["steps"]["text"], "label-two 2", "state lost: {r:#}");
    assert_eq!(r["steps"]["same_page"], true, "page reloaded: {r:#}");
}

const HOT_STEPS: &str = r#"import { readFileSync, writeFileSync } from 'node:fs';
export default async (page, { until, sleep }) => {
  const edit = (name, from, to) => {
    const file = process.env.HOT_DIR + '/src/' + name;
    writeFileSync(file, readFileSync(file, 'utf8').replace(from, to));
  };
  const out = {};
  const marked = () => page.evaluate('window.__same_page === 1');
  await page.evaluate('window.__same_page = 1');
  await sleep(300);
  const color = (sel) => `getComputedStyle(document.querySelector('${sel}')).color`;
  edit('imported.css', 'rgb(1, 1, 1)', 'rgb(1, 1, 2)');
  out.imported = await until(color('h1') + " === 'rgb(1, 1, 2)'", 8000);
  edit('linked.css', 'rgb(2, 2, 2)', 'rgb(2, 2, 3)');
  out.linked = await until(color('h2') + " === 'rgb(2, 2, 3)'", 8000);
  edit('part.css', 'rgb(3, 3, 3)', 'rgb(3, 3, 4)');
  out.part = await until(color('h3') + " === 'rgb(3, 3, 4)'", 8000);
  edit('self.js', 'self-1', 'self-2');
  out.self = await until("window.__self === 'self-2 after self-1'", 8000);
  edit('dep.js', 'dep-1', 'dep-2');
  out.dep = await until("window.__dep === 'dep-2'", 8000);
  out.same_page = await marked();
  edit('plain.js', 'plain-1', 'plain-2');
  out.plain = await until("window.__plain === 'plain-2'", 8000);
  out.reloaded = !(await marked());
  return out;
};
"#;

/// Edits in a project without a policy: stylesheets change in place however
/// they were loaded, `import.meta.hot` handlers run, and a module nobody
/// handles reloads the page.
#[test]
fn edits_reach_the_page_without_a_policy() {
    let t = tempfile::tempdir().unwrap();
    let dir = t.path();
    write(dir, "pledge.json", r#"{"entry":["src/main.js"]}"#);
    write(
        dir,
        "index.html",
        "<!doctype html><html><head><link rel=\"stylesheet\" href=\"/src/linked.css\"></head><body><h1>1</h1><h2>2</h2><h3>3</h3><script type=\"module\" src=\"/src/main.js\"></script></body></html>",
    );
    write(dir, "src/linked.css", "h2 { color: rgb(2, 2, 2) }");
    write(
        dir,
        "src/imported.css",
        "@import './part.css';\nh1 { color: rgb(1, 1, 1) }",
    );
    write(dir, "src/part.css", "h3 { color: rgb(3, 3, 3) }");
    write(
        dir,
        "src/self.js",
        "export const v = 'self-1';\nwindow.__self = v + (import.meta.hot.data.last ? ' after ' + import.meta.hot.data.last : '');\nimport.meta.hot.dispose((d) => { d.last = v; });\nimport.meta.hot.accept();\n",
    );
    write(dir, "src/dep.js", "export const dep = 'dep-1';\n");
    write(dir, "src/plain.js", "export const plain = 'plain-1';\n");
    write(
        dir,
        "src/main.js",
        "import './imported.css';\nimport './self.js';\nimport { dep } from './dep.js';\nimport { plain } from './plain.js';\nwindow.__dep = dep;\nwindow.__plain = plain;\nif (import.meta.hot) import.meta.hot.accept('./dep.js', (m) => { window.__dep = m.dep; });\nwindow.__ready = true;\n",
    );
    let (_dev, port) = start_dev_with(dir, &[]);
    let steps = dir.join("steps.mjs");
    std::fs::write(&steps, HOT_STEPS).unwrap();
    let url = format!("http://127.0.0.1:{port}/");
    let args = [
        "--url",
        &url,
        "--until",
        "window.__ready === true",
        "--timeout",
        "30000",
        "--steps",
        steps.to_str().unwrap(),
    ];
    let Some(r) = browser(&args, &[("HOT_DIR", dir)]) else {
        return;
    };
    for step in [
        "imported",
        "linked",
        "part",
        "self",
        "dep",
        "same_page",
        "plain",
        "reloaded",
    ] {
        assert_eq!(r["steps"][step], true, "{step}: {r:#}");
    }
}
