//! SECURITY-100 goal 24: the dev server must drop a connection that never
//! finishes its HTTP/1 request head (slow-loris). Isolated in its own test
//! binary because the timeout knob is a process-global env var.
//!
//! Async sockets are required: `#[tokio::test]` runs a current-thread
//! runtime, and a blocking `std::net::TcpStream::read` would starve the
//! server task sharing it.

mod support;

use pledgepack_core::config::{BuildMode, Framework, PledgeConfig};
use std::path::Path;
use std::time::{Duration, Instant};
use tokio::io::{AsyncReadExt, AsyncWriteExt};

fn ensure_crypto_provider() {
    use std::sync::OnceLock;
    static PROVIDER: OnceLock<()> = OnceLock::new();
    PROVIDER.get_or_init(|| {
        let _ = rustls::crypto::ring::default_provider().install_default();
    });
}

async fn start(root: &Path) -> (u16, tokio::task::JoinHandle<()>) {
    ensure_crypto_provider();
    let cfg = PledgeConfig {
        root: root.to_path_buf(),
        framework: Framework::Pledge,
        mode: BuildMode::Development,
        dev_server: pledgepack_core::config::DevServerConfig {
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
    support::serve(cfg).await
}

#[tokio::test]
async fn stalled_request_head_is_dropped() {
    unsafe { std::env::set_var("PLEDGE_DEV_HEADER_READ_TIMEOUT_SECS", "1") };
    let tmp = tempfile::tempdir().unwrap();
    std::fs::create_dir_all(tmp.path().join("src")).unwrap();
    std::fs::write(tmp.path().join("src/index.tsx"), "export {};\n").unwrap();
    let (port, server) = start(tmp.path()).await;

    let mut conn = tokio::net::TcpStream::connect(("127.0.0.1", port))
        .await
        .unwrap();
    // Send an incomplete request head and then stall — never the blank line.
    conn.write_all(b"GET / HTTP/1.1\r\nHost: localhost\r\n")
        .await
        .unwrap();

    let t0 = Instant::now();
    let mut buf = [0u8; 64];
    // Either the socket is closed cleanly (Ok(0)) or reset (Err) — what must
    // NOT happen is the connection staying open past the header timeout.
    let res = tokio::time::timeout(Duration::from_secs(10), conn.read(&mut buf)).await;
    match res {
        Ok(Ok(0)) | Ok(Err(_)) => {}
        Ok(Ok(n)) => panic!("server answered a never-completed request with {n} bytes"),
        Err(_) => panic!("stalled connection not dropped within 10s"),
    }
    assert!(
        t0.elapsed() < Duration::from_secs(10),
        "stalled connection not dropped in time: {:?}",
        t0.elapsed()
    );
    server.abort();
}
