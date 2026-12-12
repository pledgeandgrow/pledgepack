//! ROADMAP-2 goal 139 (CONTRACT-V3 §6): `pledge dev` with
//! `dev.live_diagnostics` reruns the real policy checks after each change
//! and pushes `pledge:diagnostics` when the set changes. The binary, the
//! watcher and the graph checker are all real.

use std::net::TcpStream;
use std::path::Path;
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};
use tokio_tungstenite::tungstenite::client::IntoClientRequest;
use tokio_tungstenite::tungstenite::stream::MaybeTlsStream;
use tokio_tungstenite::tungstenite::{Message, WebSocket};

fn write(dir: &Path, rel: &str, body: &str) {
    let p = dir.join(rel);
    std::fs::create_dir_all(p.parent().unwrap()).unwrap();
    std::fs::write(p, body).unwrap();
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

type Ws = WebSocket<MaybeTlsStream<TcpStream>>;

/// Next `pledge:diagnostics` message within `within`.
fn next_diagnostics(
    ws: &mut Ws,
    within: Duration,
    pred: impl Fn(&serde_json::Value) -> bool,
) -> Option<serde_json::Value> {
    let deadline = Instant::now() + within;
    while Instant::now() < deadline {
        match ws.read() {
            Ok(Message::Text(t)) => {
                if let Ok(v) = serde_json::from_str::<serde_json::Value>(&t)
                    && v["type"] == "pledge:diagnostics"
                    && pred(&v)
                {
                    return Some(v);
                }
            }
            Ok(_) => {}
            Err(_) => {} // read timeout
        }
    }
    None
}

/// Rewrite `file` with `body` (plus a changing comment, so repeated writes
/// are changes) until a `pledge:diagnostics` message matching `pred`
/// arrives: the first writes can race the watcher start-up.
fn edit_until_diagnostics(
    ws: &mut Ws,
    file: &Path,
    body: &str,
    pred: impl Fn(&serde_json::Value) -> bool + Copy,
) -> serde_json::Value {
    let deadline = Instant::now() + Duration::from_secs(40);
    let mut n = 0;
    while Instant::now() < deadline {
        n += 1;
        std::fs::write(file, format!("{body}\n// edit {n}\n")).unwrap();
        if let Some(v) = next_diagnostics(ws, Duration::from_secs(3), pred) {
            return v;
        }
    }
    panic!("no pledge:diagnostics after editing {}", file.display());
}

#[test]
fn live_diagnostics_report_and_clear_a_real_violation() {
    let t = tempfile::tempdir().unwrap();
    let dir = t.path();
    write(
        dir,
        ".pledge/build-policy.json",
        r#"{ "schema_version": 2, "mode": "standard", "framework": "pledgestack", "entries": [],
  "capabilities": { "modules": {}, "packages": {}, "default_app": [], "default_package": [] },
  "dev": { "live_diagnostics": true, "allowed_hosts": ["localhost", "127.0.0.1"], "fast_refresh": false } }"#,
    );
    write(
        dir,
        "index.html",
        "<!doctype html><html><head><title>t</title></head><body></body></html>\n",
    );
    write(
        dir,
        "app/orders/page.tsx",
        "import { total } from '../../lib/report';\nexport default function Page() { return <p>{total}</p>; }\n",
    );
    let clean = "export const total = 1;";
    write(dir, "lib/report.ts", clean);

    let port = free_port();
    let child = Command::new(env!("CARGO_BIN_EXE_pledge"))
        .current_dir(dir)
        .args([
            "--policy",
            ".pledge/build-policy.json",
            "dev",
            "--port",
            &port.to_string(),
            "--host",
            "127.0.0.1",
        ])
        .env("NO_COLOR", "1")
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .expect("spawn pledge dev");
    let _dev = Dev(child);
    let deadline = Instant::now() + Duration::from_secs(60);
    while TcpStream::connect(("127.0.0.1", port)).is_err() {
        assert!(Instant::now() < deadline, "pledge dev did not start");
        std::thread::sleep(Duration::from_millis(100));
    }
    let mut req = format!("ws://127.0.0.1:{port}/__pledge_hmr")
        .into_client_request()
        .unwrap();
    req.headers_mut().insert(
        "origin",
        format!("http://127.0.0.1:{port}").parse().unwrap(),
    );
    let (mut ws, _) = tokio_tungstenite::tungstenite::connect(req).expect("ws connect");
    if let MaybeTlsStream::Plain(s) = ws.get_ref() {
        s.set_read_timeout(Some(Duration::from_millis(250)))
            .unwrap();
    }

    // Introduce: lib/report.ts reads the file system, which no grant allows.
    let report = dir.join("lib/report.ts");
    let bad =
        "import { readFileSync } from 'node:fs';\nexport const total = readFileSync('x').length;";
    let has_errors =
        |v: &serde_json::Value| v["diagnostics"].as_array().is_some_and(|a| !a.is_empty());
    let d = edit_until_diagnostics(&mut ws, &report, bad, has_errors);
    let diags = d["diagnostics"].as_array().expect("diagnostics array");
    let cap = diags
        .iter()
        .find(|x| x["code"] == "PP-CAP-001")
        .unwrap_or_else(|| panic!("no PP-CAP-001: {d:#}"));
    assert_eq!(cap["capability"], "fs", "{d:#}");
    assert_eq!(cap["import_chain"][0], "app/orders/page.tsx", "{d:#}");
    // Graph diagnostics carry a position and frame (goal 138).
    assert_eq!(cap["file"], "app/orders/page.tsx", "{d:#}");
    assert_eq!(cap["line"], 1, "{d:#}");
    assert!(
        cap["frame"].as_str().is_some_and(|f| f.contains('^')),
        "{d:#}"
    );
    // The on-disk document is the same set.
    let on_disk = std::fs::read_to_string(dir.join(".pledge/build-diagnostics.json")).unwrap();
    assert!(on_disk.contains("PP-CAP-001"), "{on_disk}");

    // Fix: the replacement document is empty.
    let d = edit_until_diagnostics(&mut ws, &report, clean, |v| !has_errors(v));
    assert_eq!(d["diagnostics"], serde_json::json!([]), "{d:#}");
}
