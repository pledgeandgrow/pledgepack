//! Serving policy e2e: JSON/manifest handling against a real dev server.

use pledgepack_core::BuildEngine;
use pledgepack_core::config::{BuildMode, Framework, PledgeConfig};
use std::path::Path;
use std::sync::Arc;
use std::time::{Duration, Instant};

fn ensure_crypto_provider() {
    use std::sync::OnceLock;
    static PROVIDER: OnceLock<()> = OnceLock::new();
    PROVIDER.get_or_init(|| {
        let _ = rustls::crypto::ring::default_provider().install_default();
    });
}

fn find_free_port() -> u16 {
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    listener.local_addr().unwrap().port()
}

async fn start(root: &Path) -> (u16, tokio::task::JoinHandle<()>) {
    ensure_crypto_provider();
    let port = find_free_port();
    let cfg = PledgeConfig {
        root: root.to_path_buf(),
        framework: Framework::Pledge,
        mode: BuildMode::Development,
        dev_server: pledgepack_core::config::DevServerConfig {
            port,
            host: "127.0.0.1".to_string(),
            hmr: false,
            ..Default::default()
        },
        cache: pledgepack_core::config::CacheConfig {
            enabled: false,
            ..Default::default()
        },
        ..Default::default()
    };
    let engine = BuildEngine::new(Arc::new(cfg.clone()));
    let handle = tokio::spawn(async move {
        let _ = pledgepack_dev_server::serve(engine, &cfg).await;
    });
    let deadline = Instant::now() + Duration::from_secs(20);
    while Instant::now() < deadline {
        if tokio::net::TcpStream::connect(("127.0.0.1", port))
            .await
            .is_ok()
        {
            break;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    (port, handle)
}

fn ctype(r: &reqwest::Response) -> String {
    r.headers()
        .get("content-type")
        .and_then(|v| v.to_str().ok())
        .unwrap_or("")
        .to_string()
}

#[tokio::test]
async fn json_is_data_unless_imported_and_manifests_are_denied() {
    let tmp = tempfile::tempdir().unwrap();
    std::fs::create_dir_all(tmp.path().join("src")).unwrap();
    std::fs::write(tmp.path().join("package.json"), r#"{"name":"secret-app"}"#).unwrap();
    std::fs::write(
        tmp.path().join("package-lock.json"),
        r#"{"lockfileVersion":3}"#,
    )
    .unwrap();
    std::fs::write(tmp.path().join("src/data.json"), r#"{"a":1}"#).unwrap();
    std::fs::write(
        tmp.path().join("src/index.tsx"),
        "import data from './data.json';\nexport default data;\n",
    )
    .unwrap();

    let (port, server) = start(tmp.path()).await;
    let c = reqwest::Client::new();
    let get = |p: &str| c.get(format!("http://127.0.0.1:{port}{p}")).send();

    // package.json / lockfiles: refused to plain fetches.
    assert_eq!(get("/package.json").await.unwrap().status(), 403);
    assert_eq!(get("/package-lock.json").await.unwrap().status(), 403);

    // ...and never served as application/javascript.
    let pj = get("/package.json").await.unwrap();
    assert!(!ctype(&pj).contains("javascript"));

    // A JSON file fetched as data is raw JSON.
    let raw = get("/src/data.json").await.unwrap();
    assert_eq!(raw.status(), 200);
    assert!(ctype(&raw).contains("application/json"), "{}", ctype(&raw));
    assert_eq!(raw.text().await.unwrap(), r#"{"a":1}"#);

    // Imported as a module (?import): wrapped as JS.
    let module = get("/src/data.json?import").await.unwrap();
    assert_eq!(module.status(), 200);
    assert!(ctype(&module).contains("javascript"), "{}", ctype(&module));
    assert!(module.text().await.unwrap().contains("export"));

    // Browsers importing a module send Sec-Fetch-Dest: script.
    let script = c
        .get(format!("http://127.0.0.1:{port}/src/data.json"))
        .header("Sec-Fetch-Dest", "script")
        .send()
        .await
        .unwrap();
    assert!(ctype(&script).contains("javascript"));

    // package.json may still be imported as a module.
    let pj_mod = get("/package.json?import").await.unwrap();
    assert_eq!(pj_mod.status(), 200);
    assert!(ctype(&pj_mod).contains("javascript"));
    // ...but lockfiles never.
    assert_eq!(
        get("/package-lock.json?import").await.unwrap().status(),
        403
    );

    // The importing module's specifier is marked so the browser gets the module.
    let idx = get("/src/index.tsx").await.unwrap().text().await.unwrap();
    assert!(idx.contains("data.json?import"), "index.tsx was: {idx}");

    server.abort();
}

fn write(root: &Path, files: &[(&str, &str)]) {
    for (name, body) in files {
        let file = root.join(name);
        std::fs::create_dir_all(file.parent().unwrap()).unwrap();
        std::fs::write(file, body).unwrap();
    }
}

/// `(status, content type, body)` of a GET with optional headers.
async fn fetch(port: u16, path: &str, headers: &[(&str, &str)]) -> (u16, String, String) {
    let client = reqwest::Client::new();
    let mut request = client.get(format!("http://127.0.0.1:{port}{path}"));
    for (k, v) in headers {
        request = request.header(*k, *v);
    }
    let r = request.send().await.unwrap();
    let (status, ctype) = (r.status().as_u16(), ctype(&r));
    (status, ctype, r.text().await.unwrap())
}

#[tokio::test]
async fn imports_become_addresses_only_where_they_are_imports() {
    let tmp = tempfile::tempdir().unwrap();
    write(
        tmp.path(),
        &[
            (
                "tsconfig.json",
                r#"{"compilerOptions":{"paths":{"~/*":["./web/*"]}}}"#,
            ),
            (
                "web/main.ts",
                "import { a } from './a';\nimport b from '~/b';\nimport old from './a.js';\n\
                 import { dep } from 'dep';\nimport { join } from 'dep/lib/join';\n\
                 export const text = \"import x from './a'\";\n\
                 // import y from 'not-installed'\nconsole.log(a, b, old, dep, join, text);\n",
            ),
            ("web/a.ts", "export const a = 1; export default 2;"),
            ("web/b.ts", "export default 3;"),
            (
                "node_modules/dep/package.json",
                r#"{"name":"dep","version":"1.0.0","main":"index.js"}"#,
            ),
            (
                "node_modules/dep/index.js",
                "exports.dep = require('./lib/join').join;",
            ),
            (
                "node_modules/dep/lib/join.js",
                "exports.join = function join() {};",
            ),
        ],
    );
    let (port, server) = start(tmp.path()).await;
    let (status, _, code) = fetch(port, "/web/main.ts", &[]).await;
    assert_eq!(status, 200);
    assert!(
        code.contains("\"./a.ts\"") || code.contains("'./a.ts'"),
        "{code}"
    );
    // tsconfig `paths`, and `./a.js` written for `a.ts`: the same file has
    // one address.
    assert!(code.contains("/web/b.ts"), "{code}");
    assert!(!code.contains("a.js\""), "{code}");
    // Text that looks like an import stays as written.
    assert!(code.contains("import x from './a'"), "{code}");
    // Packages used outside `src`, `app`, `components`, `lib` are served
    // from the project, not from a CDN.
    assert!(!code.contains("esm.sh"));
    let url = code
        .split(['"', '\''])
        .find(|s| s.starts_with("/node_modules/.pledge-deps/"))
        .unwrap_or_else(|| panic!("dep not pre-bundled: {code}"));
    let (status, _, dep) = fetch(port, url, &[]).await;
    assert_eq!(status, 200);
    assert!(dep.contains("export"), "{dep}");
    server.abort();
}

#[tokio::test]
async fn a_missing_import_says_where_and_what() {
    let tmp = tempfile::tempdir().unwrap();
    write(
        tmp.path(),
        &[
            (
                "src/main.ts",
                "const a = 1;\nimport { b } from './buton';\nconsole.log(a, b);\n",
            ),
            ("src/button.ts", "export const b = 1;"),
        ],
    );
    let (port, server) = start(tmp.path()).await;
    let (status, ctype, code) = fetch(port, "/src/main.ts", &[]).await;
    assert_eq!(status, 200);
    assert!(ctype.contains("javascript"));
    assert!(code.contains("Cannot resolve module: ./buton"), "{code}");
    assert!(code.contains("src/main.ts:2:"), "{code}");
    assert!(code.contains("./button"), "a suggestion: {code}");
    server.abort();
}

#[tokio::test]
async fn files_are_bytes_unless_a_module_asks_for_them() {
    let tmp = tempfile::tempdir().unwrap();
    write(
        tmp.path(),
        &[
            (
                "src/logo.svg",
                "<svg xmlns=\"http://www.w3.org/2000/svg\"/>",
            ),
            ("src/note.txt", "hé"),
            ("src/conf.yaml", "a: 1\n"),
            (
                "src/main.ts",
                "import logo from './logo.svg';\nimport note from './note.txt?raw';\nimport conf from './conf.yaml';\nconsole.log(logo, note, conf);\n",
            ),
            (
                "src/site.css",
                "@import './part/more.css';\na { color: red }",
            ),
            ("src/part/more.css", "b { background: url(./dot.png) }"),
            ("src/part/dot.png", "x"),
        ],
    );
    let (port, server) = start(tmp.path()).await;

    let (_, ctype, body) = fetch(port, "/src/logo.svg", &[]).await;
    assert_eq!(ctype, "image/svg+xml");
    assert!(body.starts_with("<svg"));
    // Not importable until something imports it.
    assert_eq!(fetch(port, "/src/conf.yaml?import", &[]).await.0, 403);

    let (_, _, main) = fetch(port, "/src/main.ts", &[]).await;
    for (url, want) in [
        ("./logo.svg?import", "export default \"/src/logo.svg\""),
        ("./note.txt?import&raw", "export default \"hé\""),
        ("./conf.yaml?import", "export"),
    ] {
        assert!(main.contains(url), "{url}: {main}");
        let (status, ctype, body) = fetch(port, &url.replace("./", "/src/"), &[]).await;
        assert_eq!(status, 200, "{url}");
        assert!(ctype.contains("javascript"), "{url}: {ctype}");
        assert!(body.contains(want), "{url}: {body}");
    }

    // A stylesheet is CSS for <link>, a module for `import`; the parts it
    // imports are inlined and their files keep their place.
    let (_, ctype, css) = fetch(port, "/src/site.css", &[("Sec-Fetch-Dest", "style")]).await;
    assert!(ctype.starts_with("text/css"), "{ctype}");
    assert!(
        css.contains("url(/src/part/dot.png)") || css.contains("url(\"/src/part/dot.png\")"),
        "{css}"
    );
    let (_, ctype, js) = fetch(port, "/src/site.css", &[("Sec-Fetch-Dest", "script")]).await;
    assert!(ctype.contains("javascript"));
    assert!(js.contains("__pledge_style_"), "{js}");
    server.abort();
}

#[tokio::test]
async fn a_workspace_file_is_served_once_it_is_imported_and_secrets_never() {
    let tmp = tempfile::tempdir().unwrap();
    let app = tmp.path().join("app");
    write(
        tmp.path(),
        &[
            (
                "app/src/main.ts",
                "import { ui } from '../../ui/index';\nimport env from '../../ui/.env?raw';\nconsole.log(ui, env);\n",
            ),
            ("package.json", r#"{"workspaces":["app","ui"]}"#),
            ("ui/index.ts", "export const ui: number = 1;"),
            ("ui/other.ts", "export const other = 1;"),
            ("ui/.env", "TOKEN=1"),
        ],
    );
    let (port, server) = start(&app).await;
    let (_, _, main) = fetch(port, "/src/main.ts", &[]).await;
    let urls: Vec<&str> = main
        .split(['"', '\''])
        .filter(|s| s.starts_with("/@fs/"))
        .collect();
    let ui = urls
        .iter()
        .find(|u| u.ends_with("/ui/index.ts"))
        .unwrap_or_else(|| panic!("{main}"));
    let (status, _, code) = fetch(port, ui, &[("Sec-Fetch-Dest", "script")]).await;
    assert_eq!(status, 200);
    // Compiled, not raw TypeScript.
    assert!(
        code.contains("ui = 1") && !code.contains(": number"),
        "{code}"
    );
    let other = ui.replace("index.ts", "other.ts");
    assert_eq!(
        fetch(port, &other, &[("Sec-Fetch-Dest", "script")]).await.0,
        403
    );
    let env = ui.replace("index.ts", ".env?import&raw");
    assert_eq!(fetch(port, &env, &[]).await.0, 403);
    server.abort();
}

/// A path in a stylesheet or a package does not open the rest of the disk.
#[tokio::test]
async fn a_file_outside_the_project_is_not_served_because_something_names_it() {
    let tmp = tempfile::tempdir().unwrap();
    let app = tmp.path().join("app");
    write(
        tmp.path(),
        &[
            (
                "app/src/main.ts",
                "import './a.css';\nimport 'kit/kit.css';\nimport t from '../../outside.txt?raw';\nconsole.log(t);\n",
            ),
            ("app/src/a.css", "a { background: url(../../outside.txt) }"),
            (
                "app/node_modules/kit/kit.css",
                "b { background: url(../../../outside.txt); color: red }",
            ),
            ("app/node_modules/kit/package.json", r#"{"name":"kit"}"#),
            ("outside.txt", "private"),
        ],
    );
    let (port, server) = start(&app).await;
    let (_, _, main) = fetch(port, "/src/main.ts", &[]).await;
    for url in ["/src/a.css", "/node_modules/kit/kit.css"] {
        let (status, _, _) = fetch(port, url, &[("Sec-Fetch-Dest", "script")]).await;
        assert_eq!(status, 200, "{url}: {main}");
    }
    let outside = tmp.path().canonicalize().unwrap().join("outside.txt");
    let outside = outside.to_string_lossy().replace('\\', "/");
    let url = format!(
        "/@fs/{}",
        outside.trim_start_matches("//?/").trim_start_matches('/')
    );
    for query in ["", "?raw", "?import&raw", "?url"] {
        let (status, _, body) = fetch(port, &format!("{url}{query}"), &[]).await;
        assert_eq!(status, 403, "{query}");
        assert!(!body.contains("private"), "{body}");
    }
    server.abort();
}

/// A directory link, as pnpm makes them: a junction on Windows (no
/// privilege needed), a symlink elsewhere.
fn link_dir(target: &Path, link: &Path) {
    std::fs::create_dir_all(link.parent().unwrap()).unwrap();
    #[cfg(windows)]
    {
        let s = |p: &Path| p.to_string_lossy().replace('/', "\\");
        let out = std::process::Command::new("cmd")
            .args(["/C", "mklink", "/J", &s(link), &s(target)])
            .output()
            .unwrap();
        assert!(out.status.success(), "{out:?}");
    }
    #[cfg(unix)]
    std::os::unix::fs::symlink(target, link).unwrap();
}

/// A pnpm workspace: the ES packages the app finds at start-up are links to
/// the store and to a neighbour, both outside the app.
#[tokio::test]
async fn packages_of_a_pnpm_workspace_are_served() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    let app = root.join("app");
    let store = "node_modules/.pnpm/esm@1.0.0/node_modules/esm";
    let manifest = |name: &str| {
        format!(r#"{{"name":"{name}","version":"1.0.0","type":"module","main":"index.js"}}"#)
    };
    write(
        root,
        &[
            ("pnpm-workspace.yaml", "packages: ['app', 'ui']\n"),
            ("package.json", r#"{"name":"root"}"#),
            ("app/package.json", r#"{"name":"app"}"#),
            (
                "app/index.html",
                r#"<script type="module" src="/src/index.ts"></script>"#,
            ),
            (
                "app/src/index.ts",
                "import { esm } from 'esm';\nimport { ui } from 'ui';\nconsole.log(esm, ui);\n",
            ),
            (&format!("{store}/package.json"), &manifest("esm")),
            (
                &format!("{store}/index.js"),
                "export { esm } from './part.js';",
            ),
            (&format!("{store}/part.js"), "export const esm = 'esm';"),
            ("ui/package.json", &manifest("ui")),
            ("ui/index.js", "export { ui } from './part.js';"),
            ("ui/part.js", "export const ui = 'ui';"),
        ],
    );
    link_dir(&root.join(store), &app.join("node_modules/esm"));
    link_dir(&root.join("ui"), &app.join("node_modules/ui"));
    let (port, server) = start(&app).await;
    // What a browser asks for, from the page's script on.
    let mut queue = vec!["/src/index.ts".to_string()];
    let mut seen = Vec::new();
    while let Some(url) = queue.pop() {
        if seen.contains(&url) {
            continue;
        }
        let (status, _, code) = fetch(port, &url, &[("Sec-Fetch-Dest", "script")]).await;
        assert_eq!(status, 200, "{url}: {code}");
        let folder = &url[..url.rfind('/').unwrap()];
        let found = code.split(['"', '\'']).filter(|s| s.ends_with(".js"));
        queue.extend(found.filter_map(|s| match s.strip_prefix("./") {
            Some(file) => Some(format!("{folder}/{file}")),
            None => s.starts_with('/').then(|| s.to_string()),
        }));
        seen.push(url);
    }
    for file in ["esm/part.js", "ui/part.js"] {
        assert!(seen.iter().any(|u| u.ends_with(file)), "{file}: {seen:?}");
    }
    server.abort();
}

#[tokio::test]
async fn hot_reload_polyfill_keeps_source_maps_right() {
    let tmp = tempfile::tempdir().unwrap();
    write(
        tmp.path(),
        &[(
            "src/m.ts",
            "type A = 1;\n\nexport function boom() {\n  throw new Error('x');\n}\n",
        )],
    );
    let (port, server) = start(tmp.path()).await;
    let (_, _, code) = fetch(port, "/src/m.ts", &[]).await;
    if let Some((body, map)) = code.split_once("//# sourceMappingURL=data:application/json;base64,")
    {
        use base64::Engine as _;
        let map = base64::engine::general_purpose::STANDARD
            .decode(map.trim())
            .unwrap();
        let map: serde_json::Value = serde_json::from_slice(&map).unwrap();
        // Lines before the module's first one map to nothing.
        let own = body
            .lines()
            .position(|l| l.contains("function boom"))
            .unwrap();
        let mappings = map["mappings"].as_str().unwrap();
        let first = mappings.split(';').position(|l| !l.is_empty()).unwrap();
        assert_eq!(first, own, "{mappings}");
    } else {
        panic!("no source map: {code}");
    }
    server.abort();
}

#[tokio::test]
async fn package_ids_are_pre_bundled_on_request() {
    let tmp = tempfile::tempdir().unwrap();
    write(
        tmp.path(),
        &[
            (
                "index.html",
                "<!doctype html><html><head></head><body><script type=\"module\">import 'late'</script></body></html>",
            ),
            (
                "about.html",
                "<!doctype html><html><head></head><body>About</body></html>",
            ),
            ("src/index.ts", "export {}"),
            (
                "node_modules/late/package.json",
                r#"{"name":"late","version":"1.0.0"}"#,
            ),
            (
                "node_modules/late/index.js",
                "module.exports = { ok: true };",
            ),
        ],
    );
    let (port, server) = start(tmp.path()).await;
    let (_, _, page) = fetch(port, "/", &[]).await;
    assert!(page.contains("\"late\""), "{page}");
    assert!(!page.contains("esm.sh"), "{page}");
    let (status, ctype, code) = fetch(port, "/@id/late", &[]).await;
    assert_eq!(status, 200);
    assert!(ctype.contains("javascript"));
    assert!(code.contains("export default"), "{code}");
    // Other pages of the project are pages too.
    let (_, ctype, about) = fetch(port, "/about.html", &[]).await;
    assert!(ctype.starts_with("text/html"));
    assert!(
        about.contains("importmap") && about.contains("__pledge_hmr_client.js"),
        "{about}"
    );
    server.abort();
}

/// A page may call the servers it calls once it is built; the policy that
/// guards the dev server's own pages stays.
#[tokio::test]
async fn dev_pages_are_not_held_to_a_policy_the_build_does_not_have() {
    let tmp = tempfile::tempdir().unwrap();
    std::fs::write(tmp.path().join("index.html"), "<p>hi</p>").unwrap();
    let (port, server) = start(tmp.path()).await;
    let r = reqwest::get(format!("http://127.0.0.1:{port}/"))
        .await
        .unwrap();
    let csp = r.headers()["content-security-policy"].to_str().unwrap();
    assert!(csp.contains("frame-ancestors 'none'"), "{csp}");
    for blocked in ["default-src", "connect-src", "img-src", "font-src"] {
        assert!(!csp.contains(blocked), "{csp}");
    }
    server.abort();
}

#[tokio::test]
async fn pages_and_modules_get_the_same_variables_as_in_a_build() {
    let dir = tempfile::tempdir().unwrap();
    write(
        dir.path(),
        &[
            (".env", "PLEDGE_T=Tea & \"co\"\nDB_PASSWORD=hunter2\n"),
            (
                "index.html",
                "<html><head><title>%PLEDGE_T% %MODE% %DB_PASSWORD% 100%</title></head><body><script type=\"module\" src=\"/src/main.ts\"></script></body></html>",
            ),
            (
                "src/main.ts",
                "const { MODE, PLEDGE_T } = import.meta.env;\nconsole.log('import.meta.env.MODE', MODE, PLEDGE_T, import.meta.env.BASE_URL);\n",
            ),
        ],
    );
    let (port, server) = start(dir.path()).await;
    let (_, _, page) = fetch(port, "/", &[]).await;
    assert!(
        page.contains("<title>Tea &amp; &quot;co&quot; development %DB_PASSWORD% 100%</title>"),
        "{page}"
    );
    let (_, _, js) = fetch(port, "/src/main.ts", &[]).await;
    assert!(
        js.contains("import.meta.env={SSR:!1,MODE:\"development\""),
        "{js}"
    );
    assert!(js.contains("\"import.meta.env.MODE\""), "{js}");
    assert!(js.contains("\"PLEDGE_T\": \"Tea & \\\"co\\\"\""), "{js}");
    server.abort();
}

/// The kinds of file a project has besides one page and ES modules.
#[tokio::test]
async fn other_pages_commonjs_files_and_workers_load() {
    let dir = tempfile::tempdir().unwrap();
    write(
        dir.path(),
        &[
            (
                "index.html",
                "<html><head></head><body><p>first</p></body></html>",
            ),
            (
                "admin.html",
                "<html><head><title>%MODE%</title></head><body><p>admin</p></body></html>",
            ),
            (
                "src/old.js",
                "exports.sum = (a, b) => a + b;\nexports.name = 'old';\n",
            ),
            (
                "src/main.ts",
                "import { sum } from './old';\nconst w = new Worker(new URL('./job.ts', import.meta.url), { type: 'module' });\nconsole.log(sum(1, 2), w);\n",
            ),
            (
                "src/job.ts",
                "self.onmessage = (e: MessageEvent) => postMessage(e.data);\n",
            ),
        ],
    );
    let (port, server) = start(dir.path()).await;
    let html = [("Accept", "text/html"), ("Sec-Fetch-Dest", "document")];
    for (path, want) in [("/", "first"), ("/admin.html", "admin")] {
        let (status, ctype, page) = fetch(port, path, &html).await;
        assert_eq!(status, 200, "{path}");
        assert!(ctype.starts_with("text/html"), "{path}: {ctype}");
        assert!(page.contains(&format!("<p>{want}</p>")), "{path}: {page}");
    }
    let (_, _, admin) = fetch(port, "/admin.html", &html).await;
    assert!(admin.contains("<title>development</title>"), "{admin}");
    let (_, _, main) = fetch(port, "/src/main.ts", &[]).await;
    assert!(main.contains("\"/src/job.js\""), "{main}");
    // `import { sum }` needs an ES module with that export.
    let old = main
        .split('"')
        .find(|s| s.contains("old"))
        .unwrap()
        .replace("./", "/src/");
    let (status, _, code) = fetch(port, &old, &[]).await;
    assert_eq!(status, 200, "{old}");
    assert!(
        code.contains("export") && code.contains("sum"),
        "{old}: {code}"
    );
    // A worker has no `window` for the hot-reload code to keep things on.
    let (status, _, job) = fetch(port, "/src/job.js", &[]).await;
    assert_eq!(status, 200);
    assert!(job.contains("typeof window !== 'undefined'"), "{job}");
    server.abort();
}
