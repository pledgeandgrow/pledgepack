//! CONTRACT-V3 §6: `pledge dev` with a v2 policy — allowed hosts, the
//! `pledge:*` HMR messages, Fast Refresh registration, live diagnostics and
//! schema header 3. Real server, real watcher, real WebSocket client.

use futures_util::StreamExt;
use pledgepack_core::BuildEngine;
use pledgepack_core::config::{BuildMode, DevContract, Framework, PledgeConfig};
use std::path::Path;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio_tungstenite::tungstenite::Message;
use tokio_tungstenite::tungstenite::client::IntoClientRequest;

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

/// Diagnostics follow the content of `lib/util.ts`: a `BAD` marker there is
/// one PP-SEC-001 error. Its frame makes the document larger than 4 KiB,
/// as a real one with import chains and code frames can be: such messages
/// were once sent as binary frames, which the browser client cannot parse.
fn diagnose_for(root: &Path) -> serde_json::Value {
    let util = std::fs::read_to_string(root.join("lib/util.ts")).unwrap_or_default();
    let diags = if util.contains("BAD") {
        serde_json::json!([{ "code": "PP-SEC-001", "severity": "error", "message": "marker", "module": "lib/util.ts", "frame": "x".repeat(5000) }])
    } else {
        serde_json::json!([])
    };
    serde_json::json!({ "schema_version": 2, "diagnostics": diags })
}

fn project(root: &Path) {
    let w = |rel: &str, body: &str| {
        let p = root.join(rel);
        std::fs::create_dir_all(p.parent().unwrap()).unwrap();
        std::fs::write(p, body).unwrap();
    };
    w(
        "index.html",
        "<!doctype html><html><head><title>t</title></head><body><script type=\"module\" src=\"/src/main.tsx\"></script></body></html>",
    );
    w(
        "src/main.tsx",
        "import { Button } from './Button';\nconsole.log(Button);\n",
    );
    w(
        "src/Button.tsx",
        "export function Button() { return <button>hi</button>; }\nexport default Button;\n",
    );
    w("lib/util.ts", "export const util = 1;\n");
    w("styles/a.css", "body { color: red; }\n");
    w(
        "src/Broken.tsx",
        "export function Broken() { return <div>; }\n",
    );
}

async fn start(root: &Path) -> (u16, tokio::task::JoinHandle<()>) {
    ensure_crypto_provider();
    let port = find_free_port();
    let r = root.to_path_buf();
    let cfg = PledgeConfig {
        root: root.to_path_buf(),
        framework: Framework::Pledge,
        mode: BuildMode::Development,
        dev_server: pledgepack_core::config::DevServerConfig {
            port,
            host: "127.0.0.1".to_string(),
            hmr: true,
            contract: Some(DevContract {
                allowed_hosts: vec!["localhost".into(), "127.0.0.1".into(), "app.test".into()],
                live_diagnostics: true,
                fast_refresh: true,
                diagnose: Some(Arc::new(move || diagnose_for(&r))),
                last_diagnostics: Arc::new(Mutex::new(Some(diagnose_for(root)))),
            }),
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

/// Raw HTTP/1.1 GET with an explicit `Host` header; returns (status, head
/// + body).
async fn get_with_host(port: u16, path: &str, host: &str) -> (u16, String) {
    let mut s = tokio::net::TcpStream::connect(("127.0.0.1", port))
        .await
        .unwrap();
    s.write_all(
        format!("GET {path} HTTP/1.1\r\nHost: {host}\r\nAccept-Encoding: identity\r\nConnection: close\r\n\r\n").as_bytes(),
    )
    .await
    .unwrap();
    let mut buf = Vec::new();
    let _ = tokio::time::timeout(Duration::from_secs(10), s.read_to_end(&mut buf)).await;
    let text = String::from_utf8_lossy(&buf).to_string();
    let status = text
        .split_whitespace()
        .nth(1)
        .and_then(|c| c.parse().ok())
        .unwrap_or(0);
    (status, text)
}

type Ws =
    tokio_tungstenite::WebSocketStream<tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>>;

async fn ws_connect(port: u16, origin: &str) -> Result<Ws, String> {
    let mut req = format!("ws://127.0.0.1:{port}/__pledge_hmr")
        .into_client_request()
        .unwrap();
    req.headers_mut().insert("origin", origin.parse().unwrap());
    tokio_tungstenite::connect_async(req)
        .await
        .map(|(ws, _)| ws)
        .map_err(|e| e.to_string())
}

async fn next_matching(
    ws: &mut Ws,
    within: Duration,
    pred: impl Fn(&serde_json::Value) -> bool,
) -> Option<serde_json::Value> {
    let deadline = Instant::now() + within;
    while let Some(left) = deadline.checked_duration_since(Instant::now()) {
        let msg = match tokio::time::timeout(left, ws.next()).await {
            Ok(Some(Ok(m))) => m,
            _ => return None,
        };
        let text = match msg {
            Message::Text(t) => t.to_string(),
            // The HMR client parses `event.data` as JSON: a binary frame
            // (a Blob in the browser) is lost.
            Message::Binary(b) => panic!(
                "binary HMR frame ({} bytes): the client cannot read it",
                b.len()
            ),
            _ => continue,
        };
        if let Ok(v) = serde_json::from_str::<serde_json::Value>(&text)
            && pred(&v)
        {
            return Some(v);
        }
    }
    None
}

/// Append to `file` until a message matching `pred` arrives (the first
/// edits can race the watcher start-up).
async fn edit_until(
    ws: &mut Ws,
    file: &Path,
    extra: &str,
    pred: impl Fn(&serde_json::Value) -> bool + Copy,
) -> serde_json::Value {
    let deadline = Instant::now() + Duration::from_secs(20);
    while Instant::now() < deadline {
        let mut c = std::fs::read_to_string(file).unwrap();
        c.push_str(extra);
        std::fs::write(file, c).unwrap();
        if let Some(v) = next_matching(ws, Duration::from_secs(2), pred).await {
            return v;
        }
    }
    panic!("no matching message after editing {}", file.display());
}

/// Goal 142 (Host and Origin checks) and the schema header 3 (CONTRACT-V3 §6).
#[tokio::test]
async fn v3_dev_refuses_hosts_and_origins_outside_allowed_hosts() {
    let tmp = tempfile::tempdir().unwrap();
    project(tmp.path());
    let (port, server) = start(tmp.path()).await;

    let (ok, text) = get_with_host(port, "/", &format!("localhost:{port}")).await;
    assert_eq!(ok, 200, "{text}");
    assert!(
        text.to_ascii_lowercase()
            .contains("x-pledgepack-schema-version: 3"),
        "{text}"
    );
    assert!(
        text.contains("/__pledge_refresh_runtime.js"),
        "refresh runtime injected: {text}"
    );
    let (ok2, _) = get_with_host(port, "/src/main.tsx", "app.test").await;
    assert_eq!(ok2, 200);
    let (bad, _) = get_with_host(port, "/", "evil.example").await;
    assert_eq!(bad, 403);
    let (bad2, _) = get_with_host(port, "/", &format!("192.168.0.9:{port}")).await;
    assert_eq!(bad2, 403);

    assert!(ws_connect(port, "http://evil.example").await.is_err());
    assert!(ws_connect(port, "null").await.is_err());
    let mut ws = ws_connect(port, &format!("http://localhost:{port}"))
        .await
        .expect("allowed origin connects");
    // A new client gets the current diagnostics document.
    let d = next_matching(&mut ws, Duration::from_secs(5), |v| {
        v["type"] == "pledge:diagnostics"
    })
    .await
    .expect("initial pledge:diagnostics");
    assert_eq!(d["schema_version"], 2);
    assert_eq!(d["diagnostics"], serde_json::json!([]));
    server.abort();
}

/// Goals 134 (Fast Refresh boundaries) and 139 (live diagnostics: a
/// violation appears and disappears), and the CONTRACT-V3 §6
/// `pledge:update` / `pledge:error` messages.
#[tokio::test]
async fn v3_dev_pushes_pledge_update_error_and_diagnostics_messages() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    project(root);
    let (port, server) = start(root).await;
    let mut ws = ws_connect(port, &format!("http://127.0.0.1:{port}"))
        .await
        .expect("connect");

    // A component-only module is served with React Refresh registrations.
    let (st, body) = get_with_host(port, "/src/Button.tsx", "127.0.0.1").await;
    assert_eq!(st, 200, "{body}");
    assert!(
        body.contains("window.__pledge_refresh.register(Button, \"src/Button.tsx Button\")"),
        "{body}"
    );
    let (_, util_body) = get_with_host(port, "/lib/util.ts", "127.0.0.1").await;
    assert!(!util_body.contains("__pledge_refresh.register"));

    // Component module edit → refresh.
    let u = edit_until(&mut ws, &root.join("src/Button.tsx"), "\n// edit\n", |v| {
        v["type"] == "pledge:update" && v["modules"][0] == "src/Button.tsx"
    })
    .await;
    assert_eq!(u["kind"], "refresh", "{u}");

    // Non-component module edit → reload; the live diagnostics change too.
    let u = edit_until(
        &mut ws,
        &root.join("lib/util.ts"),
        "\nexport const n = 2;\n",
        |v| v["type"] == "pledge:update" && v["modules"][0] == "lib/util.ts",
    )
    .await;
    assert_eq!(u["kind"], "reload", "{u}");
    let d = edit_until(&mut ws, &root.join("lib/util.ts"), "\n// BAD\n", |v| {
        v["type"] == "pledge:diagnostics"
    })
    .await;
    assert_eq!(d["diagnostics"][0]["code"], "PP-SEC-001", "{d}");
    // Fixing the violation pushes the (empty) replacement document.
    let fixed = std::fs::read_to_string(root.join("lib/util.ts"))
        .unwrap()
        .replace("BAD", "ok");
    std::fs::write(root.join("lib/util.ts"), fixed).unwrap();
    let d = edit_until(&mut ws, &root.join("lib/util.ts"), "\n// fixed\n", |v| {
        v["type"] == "pledge:diagnostics"
    })
    .await;
    assert_eq!(d["diagnostics"], serde_json::json!([]), "{d}");

    // CSS → kind css.
    let u = edit_until(
        &mut ws,
        &root.join("styles/a.css"),
        "\na { color: blue; }\n",
        |v| v["type"] == "pledge:update" && v["modules"][0] == "styles/a.css",
    )
    .await;
    assert_eq!(u["kind"], "css", "{u}");

    // A transform error → pledge:error with location and frame.
    let _ = get_with_host(port, "/src/Broken.tsx", "127.0.0.1").await;
    let e = next_matching(&mut ws, Duration::from_secs(10), |v| {
        v["type"] == "pledge:error"
    })
    .await
    .expect("pledge:error");
    assert!(e["file"].as_str().unwrap().ends_with("Broken.tsx"), "{e}");
    assert!(e["message"].as_str().is_some_and(|m| !m.is_empty()), "{e}");
    assert!(
        e.get("line").is_some() && e.get("column").is_some() && e.get("frame").is_some(),
        "{e}"
    );
    server.abort();
}

/// ROADMAP-2 goal 141 (CONTRACT-V3 §6): with a v2 policy `node_modules`
/// files are served only when resolved — import-map targets, pre-bundles
/// and files a served module imports. Other package files (sources nobody
/// imports, `package.json`) are refused, also before their importer is
/// served.
#[tokio::test]
async fn v3_dev_serves_only_resolved_node_modules_files() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    project(root);
    let w = |rel: &str, body: &str| {
        let p = root.join(rel);
        std::fs::create_dir_all(p.parent().unwrap()).unwrap();
        std::fs::write(p, body).unwrap();
    };
    w(
        "node_modules/pkg/package.json",
        r#"{"name":"pkg","version":"1.0.0","type":"module","main":"index.js"}"#,
    );
    w(
        "node_modules/pkg/index.js",
        "import { x } from './lib.js';\nexport const y = x + 1;\n",
    );
    w("node_modules/pkg/lib.js", "export const x = 1;\n");
    w(
        "node_modules/pkg/secret.js",
        "export const token = 'not imported';\n",
    );
    w(
        "src/main.tsx",
        "import { y } from 'pkg';\nimport { Button } from './Button';\nconsole.log(Button, y);\n",
    );
    let (port, server) = start(root).await;
    let host = format!("127.0.0.1:{port}");
    let status = |p: &'static str| {
        let host = host.clone();
        async move { get_with_host(port, p, &host).await.0 }
    };
    assert_eq!(status("/node_modules/pkg/secret.js").await, 403);
    assert_eq!(
        status("/node_modules/pkg/lib.js").await,
        403,
        "importer not served yet"
    );
    assert_eq!(status("/node_modules/pkg/package.json").await, 403);
    // The page, the app module, the dependency (through the import map or
    // its pre-bundle), then the file the dependency imports.
    assert_eq!(status("/").await, 200);
    assert_eq!(status("/src/main.tsx").await, 200);
    assert_eq!(status("/node_modules/.pledge-deps/pkg.js").await, 200);
    assert_eq!(status("/node_modules/pkg/index.js").await, 200);
    assert_eq!(status("/node_modules/pkg/lib.js").await, 200);
    assert_eq!(status("/node_modules/pkg/secret.js").await, 403);
    server.abort();
}

/// ROADMAP-2 goal 143: dev error text never shows the machine's absolute
/// project path — not the verbatim `\\?\` form, not the plain one, not with
/// forward slashes — only project-relative POSIX paths.
#[test]
fn dev_error_text_uses_project_relative_paths() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    std::fs::create_dir_all(root.join("src")).unwrap();
    let canon = root.canonicalize().unwrap();
    let plain = canon
        .to_string_lossy()
        .trim_start_matches(r"\\?\")
        .to_string();
    let text = format!(
        "error in {}\\src\\Broken.tsx:1:5; see {}/src/x.ts and \"{}\\lib\\y.ts\"",
        canon.display(),
        plain.replace('\\', "/"),
        plain.to_uppercase(),
    );
    let rel = pledgepack_dev_server::project_relative(root, &text);
    assert_eq!(
        rel,
        "error in src/Broken.tsx:1:5; see src/x.ts and \"lib/y.ts\""
    );
    assert!(!rel.contains(r"\\?\"), "{rel}");
}

/// Goal 143 end to end: the `pledge:error` message of a failed transform
/// names the file project-relative.
#[tokio::test]
async fn v3_dev_error_message_has_no_absolute_paths() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    project(root);
    let (port, server) = start(root).await;
    let mut ws = ws_connect(port, &format!("http://127.0.0.1:{port}"))
        .await
        .expect("connect");
    let _ = get_with_host(port, "/src/Broken.tsx", "127.0.0.1").await;
    let e = next_matching(&mut ws, Duration::from_secs(10), |v| {
        v["type"] == "pledge:error"
    })
    .await
    .expect("pledge:error");
    assert_eq!(e["file"], "src/Broken.tsx", "{e}");
    let all = e.to_string();
    let canon = root.canonicalize().unwrap();
    let plain = canon
        .to_string_lossy()
        .trim_start_matches(r"\\?\")
        .to_string();
    assert!(!all.contains(r"\\\\?\\"), "{all}");
    assert!(
        !all.to_lowercase()
            .contains(&plain.to_lowercase().replace('\\', "\\\\")),
        "{all}"
    );
    assert!(
        !all.to_lowercase()
            .contains(&plain.to_lowercase().replace('\\', "/")),
        "{all}"
    );
    server.abort();
}
