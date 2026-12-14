//! ROADMAP goal 93 (SECURITY-100 #93): the security controls of a
//! standalone `pledge build` (CSP `<meta>`, SRI, Trusted Types) and the dev
//! server's access-token gate proven in a real browser (Chromium through
//! Playwright, `tests/browser/harness.mjs`). Skips with a message when
//! node, Playwright or a browser is missing.

#[macro_use]
#[path = "support/skip.rs"]
mod skip;

use serde_json::Value;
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
        .env_remove("PLEDGE_DIST_SIGN_KEY")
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
        "{}\n{}",
        String::from_utf8_lossy(&o.stdout),
        String::from_utf8_lossy(&o.stderr)
    )
}

/// Run the harness; `None` when it cannot drive a browser here.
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

/// An app whose bundle marks `__ok` and records whether a raw string sink
/// (`innerHTML`) was refused by Trusted Types.
fn app(dir: &Path) {
    write(
        dir,
        "pledge.config.ts",
        r#"export default {
  entry: ['src/index.ts'],
  outDir: 'dist',
  security: { sri: true, csp: 'auto', trustedTypes: true },
};
"#,
    );
    write(
        dir,
        "index.html",
        r#"<!DOCTYPE html><html><head><title>t</title></head><body><div id="root"></div>
<script type="module" src="/src/index.ts"></script></body></html>"#,
    );
    write(
        dir,
        "src/index.ts",
        r#"const w = window as any;
try {
  document.getElementById("root")!.innerHTML = "<b>raw</b>";
  w.__ttBlocked = false;
} catch (e) {
  w.__ttBlocked = e instanceof TypeError;
}
w.__ok = 1;
"#,
    );
}

/// The policy the build put in `dist/index.html`'s CSP `<meta>`.
fn meta_csp(html: &str) -> String {
    let at = html
        .find("http-equiv=\"Content-Security-Policy\"")
        .unwrap_or_else(|| panic!("no CSP meta: {html}"));
    let rest = &html[at..];
    let c = rest.find("content=\"").unwrap() + 9;
    rest[c..c + rest[c..].find('"').unwrap()].to_string()
}

#[test]
fn built_csp_sri_and_trusted_types_hold_in_the_browser() {
    let t = tempfile::tempdir().unwrap();
    let dir = t.path();
    app(dir);
    let out = pledge(dir, &["build"]);
    assert!(out.status.success(), "{}", text(&out));
    let dist = dir.join("dist");
    let html = std::fs::read_to_string(dist.join("index.html")).unwrap();
    let csp = meta_csp(&html);
    assert!(csp.contains("script-src"), "{csp}");
    assert!(!csp.contains("'unsafe-inline'"), "{csp}");
    assert!(csp.contains("require-trusted-types-for 'script'"), "{csp}");
    assert!(html.contains("integrity=\"sha"), "{html}");

    // An attacker's inline script lands in the page after the build.
    let injected = html.replace("</body>", "<script>window.__pwned = 1</script></body>");
    std::fs::write(dist.join("index.html"), &injected).unwrap();
    let root = dist.to_str().unwrap();
    let Some(r) = browser(&[
        "--root",
        root,
        "--until",
        "window.__ok === 1",
        "--result",
        "[window.__ok === 1, window.__pwned === undefined, window.__ttBlocked === true]",
    ]) else {
        return;
    };
    assert_eq!(r["timed_out"], false, "{r:#}");
    // CSP: the bundle ran, the injected inline script did not, and the
    // browser reported the violation against script-src.
    // Trusted Types: the raw innerHTML assignment was refused.
    assert_eq!(r["result"], serde_json::json!([true, true, true]), "{r:#}");
    let violations = r["violations"].to_string();
    assert!(violations.contains("script-src"), "{r:#}");

    // SRI: a bundle changed after the build is refused by the browser.
    let bundle = std::fs::read_dir(dist.join("assets"))
        .ok()
        .into_iter()
        .flatten()
        .chain(std::fs::read_dir(&dist).unwrap())
        .flatten()
        .map(|e| e.path())
        .find(|p| {
            p.extension().is_some_and(|x| x == "js")
                && std::fs::read_to_string(p).is_ok_and(|s| s.contains("__ok"))
        })
        .expect("bundle with the app code");
    let mut code = std::fs::read_to_string(&bundle).unwrap();
    code.push_str("\nwindow.__tampered = 1;\n");
    std::fs::write(&bundle, code).unwrap();
    let r = browser(&[
        "--root",
        root,
        "--until",
        "window.__ok === 1",
        "--timeout",
        "3000",
        "--result",
        "[window.__ok === undefined, window.__tampered === undefined]",
    ])
    .unwrap();
    assert_eq!(r["result"], serde_json::json!([true, true]), "{r:#}");
}

#[test]
fn strict_dynamic_csp_loads_every_route_in_the_browser() {
    // ROADMAP-2 goal 177: with `csp: 'strict-dynamic'` the page carries one
    // hashed bootstrap instead of a script-src allowlist of files; each
    // route's lazy chunk loads under that policy (and under the same policy
    // sent as a header), with SRI and Trusted Types still enforced. A plain
    // build under the same header does not run: the bootstrap is what makes
    // it work.
    let t = tempfile::tempdir().unwrap();
    let dir = t.path();
    let app = |csp: &str| {
        write(
            dir,
            "pledge.config.ts",
            &format!(
                "export default {{\n  entry: ['src/index.ts'],\n  outDir: 'dist',\n  security: {{ sri: true, csp: '{csp}', trustedTypes: true }},\n}};\n"
            ),
        );
        write(
            dir,
            "index.html",
            r#"<!DOCTYPE html><html><head><title>t</title></head><body><div id="root"></div>
<script type="module" src="/src/index.ts"></script></body></html>"#,
        );
        write(
            dir,
            "src/index.ts",
            r#"const routes: Record<string, () => Promise<{ render: () => string }>> = {
  home: () => import('./routes/home'),
  about: () => import('./routes/about'),
  settings: () => import('./routes/settings'),
};
const w = window as any;
const name = location.hash.slice(1) || 'home';
routes[name]().then((m) => { w.__route = m.render(); }, (e) => { w.__route = 'failed: ' + e; });
"#,
        );
        for r in ["home", "about", "settings"] {
            write(
                dir,
                &format!("src/routes/{r}.ts"),
                &format!("export const render = () => 'route:{r}';\n"),
            );
        }
        let out = pledge(dir, &["build"]);
        assert!(out.status.success(), "{}", text(&out));
        std::fs::read_to_string(dir.join("dist/index.html")).unwrap()
    };

    let html = app("strict-dynamic");
    let csp = meta_csp(&html);
    assert!(csp.contains("'strict-dynamic'"), "{csp}");
    assert!(csp.contains("'sha"), "bootstrap hash missing: {csp}");
    assert!(
        !html.contains("<script type=\"module\" src="),
        "parser-inserted script left: {html}"
    );
    assert!(html.contains("integrity"), "SRI dropped: {html}");
    // The policy as a header too: 'self' is ignored under 'strict-dynamic'.
    let header = format!(
        "script-src 'strict-dynamic' {}",
        csp.split("; ")
            .find(|d| d.starts_with("script-src"))
            .unwrap()
            .split_whitespace()
            .filter(|w| w.starts_with("'sha"))
            .collect::<Vec<_>>()
            .join(" ")
    );
    let root = dir.join("dist");
    let root = root.to_str().unwrap();
    for r in ["home", "about", "settings"] {
        let page = format!("index.html#{r}");
        let Some(res) = browser(&[
            "--root",
            root,
            "--page",
            &page,
            "--csp",
            &header,
            "--until",
            "window.__route !== undefined",
            "--result",
            "window.__route",
        ]) else {
            return;
        };
        assert_eq!(res["timed_out"], false, "{res:#}");
        assert_eq!(res["result"], format!("route:{r}"), "{res:#}");
        assert_eq!(
            res["violations"].as_array().map(|v| v.len()),
            Some(0),
            "{res:#}"
        );
    }

    // Negative control: the default build under the same header is blocked.
    app("auto");
    let res = browser(&[
        "--root",
        root,
        "--csp",
        &header,
        "--until",
        "window.__route !== undefined",
        "--timeout",
        "3000",
        "--result",
        "window.__route === undefined",
    ])
    .unwrap();
    assert_eq!(
        res["result"], true,
        "a plain build ran under 'strict-dynamic': {res:#}"
    );
}

#[test]
fn worker_loads_under_strict_csp_with_trusted_types() {
    // ROADMAP-2 goal 162: a worker is bundled with its own graph and loads
    // in the browser under the build's strict CSP (no 'unsafe-inline', no
    // blob:) with Trusted Types enforced; it answers a message using code
    // from its own dependency.
    let t = tempfile::tempdir().unwrap();
    let dir = t.path();
    write(
        dir,
        "pledge.config.ts",
        "export default {\n  entry: ['src/index.ts'],\n  outDir: 'dist',\n  security: { sri: true, csp: 'auto', trustedTypes: true },\n};\n",
    );
    write(
        dir,
        "index.html",
        r#"<!DOCTYPE html><html><head><title>t</title></head><body><div id="root"></div>
<script type="module" src="/src/index.ts"></script></body></html>"#,
    );
    write(
        dir,
        "src/index.ts",
        r#"const w = window as any;
try {
  const worker = new Worker(new URL('./job.worker.ts', import.meta.url), { type: 'module' });
  worker.onmessage = (e) => { w.__worker = e.data; };
  worker.onerror = (e) => { w.__worker = 'error: ' + (e.message || 'load failed'); };
  worker.postMessage(20);
} catch (e) {
  w.__worker = 'threw: ' + e;
}
"#,
    );
    write(
        dir,
        "src/job.worker.ts",
        "import { double } from './math';\nself.onmessage = (e: MessageEvent<number>) => { postMessage('worker:' + double(e.data)); };\n",
    );
    write(
        dir,
        "src/math.ts",
        "export const double = (n: number) => n * 2 + 2;\n",
    );
    let out = pledge(dir, &["build"]);
    assert!(out.status.success(), "{}", text(&out));
    let html = std::fs::read_to_string(dir.join("dist/index.html")).unwrap();
    let csp = meta_csp(&html);
    assert!(
        !csp.contains("'unsafe-inline'") && !csp.contains("blob:"),
        "{csp}"
    );
    assert!(csp.contains("require-trusted-types-for 'script'"), "{csp}");
    let root = dir.join("dist");
    // The same policy as a response header (a `<meta>` CSP does not reach
    // the worker's own fetch in every engine; the header does).
    let Some(r) = browser(&[
        "--root",
        root.to_str().unwrap(),
        "--csp",
        &csp,
        "--until",
        "window.__worker !== undefined",
        "--result",
        "window.__worker",
    ]) else {
        return;
    };
    assert_eq!(r["timed_out"], false, "{r:#}");
    assert_eq!(r["result"], "worker:42", "{r:#}");
    assert_eq!(r["violations"], serde_json::json!([]), "{r:#}");
}

/// What the browser sees of the token gate: each navigation's status and
/// whether the page's module ran.
const TOKEN_GATE_STEPS: &str = r#"export default async (page, { until }) => {
  const base = process.env.GATE_BASE;
  const tok = process.env.GATE_TOKEN;
  const visit = async (url, expectRun) => {
    const res = await page.goto(url, { waitUntil: 'load' });
    if (expectRun) await until('window.__ok === 1', 15000);
    return { status: res.status(), ran: await page.evaluate('window.__ok === 1') };
  };
  const r = {};
  r.no_token = await visit(base + '/', false);
  r.wrong_token = await visit(base + '/?token=x' + tok, false);
  r.with_token = await visit(base + '/?token=' + tok, true);
  // The token URL sets an HttpOnly cookie: the page and its module
  // requests load without the query from then on.
  r.cookie = await visit(base + '/', true);
  r.cookie_http_only = await page.evaluate("!document.cookie.includes('" + tok + "')");
  // Another browser profile, without the cookie, is still refused, for the
  // page and for a module URL.
  const other = await page.context().browser().newContext();
  const p2 = await other.newPage();
  r.other_profile_page = (await p2.goto(base + '/')).status();
  r.other_profile_module = (await p2.goto(base + '/src/index.ts')).status();
  await other.close();
  return r;
};
"#;

/// SECURITY-100 #93 (token gate): `pledge dev` with an access token refuses
/// a browser without it (401, the page's code never runs), accepts
/// `?token=`, keeps working through the HttpOnly cookie it sets, and still
/// refuses a second browser profile.
#[test]
fn dev_token_gate_denies_the_browser_without_the_token() {
    let t = tempfile::tempdir().unwrap();
    let dir = t.path();
    write(dir, "pledge.json", r#"{ "entry": ["src/index.ts"] }"#);
    write(
        dir,
        "index.html",
        r#"<!DOCTYPE html><html><head><title>gate</title></head><body>
<script type="module" src="/src/index.ts"></script></body></html>"#,
    );
    write(dir, "src/index.ts", "(window as any).__ok = 1;\n");
    let port = std::net::TcpListener::bind("127.0.0.1:0")
        .unwrap()
        .local_addr()
        .unwrap()
        .port();
    let token = "gate-token-5f1c2e9a";
    let mut child = Command::new(env!("CARGO_BIN_EXE_pledge"))
        .current_dir(dir)
        .args(["dev", "--port", &port.to_string(), "--host", "127.0.0.1"])
        .env("PLEDGEPACK_DEV_TOKEN", token)
        .env("NO_COLOR", "1")
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .expect("spawn pledge dev");
    struct Kill(std::process::Child);
    impl Drop for Kill {
        fn drop(&mut self) {
            let _ = self.0.kill();
            let _ = self.0.wait();
        }
    }
    let deadline = Instant::now() + Duration::from_secs(60);
    while std::net::TcpStream::connect(("127.0.0.1", port)).is_err() {
        if let Ok(Some(status)) = child.try_wait() {
            panic!("pledge dev exited: {status}");
        }
        assert!(Instant::now() < deadline, "pledge dev did not start");
        std::thread::sleep(Duration::from_millis(100));
    }
    let _dev = Kill(child);
    let steps = dir.join("steps.mjs");
    std::fs::write(&steps, TOKEN_GATE_STEPS).unwrap();
    let base = format!("http://127.0.0.1:{port}");
    let harness = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../tests/browser/harness.mjs");
    let o = match Command::new("node")
        .arg(&harness)
        .args([
            "--url",
            &format!("{base}/"),
            "--steps",
            steps.to_str().unwrap(),
            "--timeout",
            "20000",
        ])
        .env("GATE_BASE", &base)
        .env("GATE_TOKEN", token)
        .output()
    {
        Ok(o) => o,
        Err(_) => {
            skip_e2e!("node not installed; skipping the browser check");
            return;
        }
    };
    let stdout = String::from_utf8_lossy(&o.stdout);
    let line = stdout.lines().last().unwrap_or_default();
    if o.status.code() == Some(2) {
        skip_e2e!("skipping the browser check: {line}");
        return;
    }
    assert!(o.status.success(), "harness failed: {}", text(&o));
    let r: Value = serde_json::from_str(line).unwrap_or_else(|e| panic!("{e}: {stdout}"));
    let s = &r["steps"];
    assert_eq!(r["timed_out"], false, "{r:#}");
    assert_eq!(
        s["no_token"],
        serde_json::json!({"status": 401, "ran": false}),
        "{r:#}"
    );
    assert_eq!(
        s["wrong_token"],
        serde_json::json!({"status": 401, "ran": false}),
        "{r:#}"
    );
    assert_eq!(
        s["with_token"],
        serde_json::json!({"status": 200, "ran": true}),
        "{r:#}"
    );
    assert_eq!(
        s["cookie"],
        serde_json::json!({"status": 200, "ran": true}),
        "{r:#}"
    );
    assert_eq!(s["cookie_http_only"], true, "{r:#}");
    assert_eq!(s["other_profile_page"], 401, "{r:#}");
    assert_eq!(s["other_profile_module"], 401, "{r:#}");
}
