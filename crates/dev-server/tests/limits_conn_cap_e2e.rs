//! SECURITY-100 goal 24: the dev server caps concurrent connections —
//! excess accepts are closed immediately rather than queued, so a flood of
//! held-open sockets can't starve real clients. Isolated in its own test
//! binary because the cap is a process-global env var.
//!
//! Async sockets are required: `#[tokio::test]` runs a current-thread
//! runtime, and a blocking `std::net::TcpStream::read` would starve the
//! server task sharing it.

use pledgepack_core::BuildEngine;
use pledgepack_core::config::{BuildMode, Framework, PledgeConfig};
use std::path::Path;
use std::sync::Arc;
use std::time::{Duration, Instant};
use tokio::io::{AsyncReadExt, AsyncWriteExt};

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

#[tokio::test]
async fn connections_beyond_the_cap_are_dropped() {
    // Generous header timeout so the held connections below stay occupied
    // for the whole test; cap = 3 held sockets.
    unsafe {
        std::env::set_var("PLEDGE_DEV_HEADER_READ_TIMEOUT_SECS", "120");
        std::env::set_var("PLEDGE_DEV_MAX_CONNECTIONS", "3");
    }
    let tmp = tempfile::tempdir().unwrap();
    std::fs::create_dir_all(tmp.path().join("src")).unwrap();
    std::fs::write(tmp.path().join("src/index.tsx"), "export {};\n").unwrap();
    let (port, server) = start(tmp.path()).await;

    // Occupy every permit with a stalled (never-completed) request head.
    let mut held = Vec::new();
    for _ in 0..3 {
        let mut c = tokio::net::TcpStream::connect(("127.0.0.1", port))
            .await
            .unwrap();
        c.write_all(b"GET / HTTP/1.1\r\nHost: x\r\n").await.unwrap();
        held.push(c);
    }

    // The next connection is accepted by the kernel but must be closed
    // without ever serving a response.
    let mut extra = tokio::net::TcpStream::connect(("127.0.0.1", port))
        .await
        .unwrap();
    extra
        .write_all(b"GET / HTTP/1.1\r\nHost: x\r\n\r\n")
        .await
        .unwrap();
    let mut buf = [0u8; 512];
    let res = tokio::time::timeout(Duration::from_secs(10), extra.read(&mut buf)).await;
    match res {
        Ok(Ok(0)) => {}  // closed cleanly
        Ok(Err(_)) => {} // reset — still refused
        Ok(Ok(n)) => panic!("over-cap connection was served {n} bytes"),
        Err(_) => panic!("over-cap connection still open after 10s"),
    }

    drop(held);
    server.abort();
}
