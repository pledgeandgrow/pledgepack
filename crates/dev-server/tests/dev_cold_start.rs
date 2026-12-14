//! ROADMAP-2 goal 137: dev cold start under 1 s for 1,000 modules.
//!
//! A 1,000-module project (an import tree, ten imports per module) is
//! served from a cold start: the clock runs from the `serve` call until
//! the page and every module have been fetched, wave by wave along the
//! import tree as a browser does (each wave over six connections, the
//! next wave only after the previous one arrived). The persistent transform cache
//! is off, so every module is transformed.
//!
//! The server's global rate limit (`DEV_SERVER_RATE_LIMIT_PER_SEC`,
//! default 500 requests/s) alone needs ~1 s to admit 1,000 module
//! requests; the CI gate runs with it at 5,000 (release: ~0.7 s).
//!
//! The 1 s limit holds for release builds (`cargo test --release`, the
//! CI `dev-cold-start` job). Debug builds are several times slower, so
//! they assert a looser `PLEDGE_DEV_COLD_START_MS` limit (default
//! 10,000 ms) and print the measurement.

use pledgepack_core::BuildEngine;
use pledgepack_core::config::{BuildMode, Framework, PledgeConfig};
use std::path::Path;
use std::sync::Arc;
use std::time::{Duration, Instant};

const MODULES: usize = 1000;
const FANOUT: usize = 10;

/// Module `i` imports `i*FANOUT+1 ..= i*FANOUT+FANOUT` (those below
/// MODULES): a complete 10-ary tree rooted at module 0.
fn children(i: usize) -> impl Iterator<Item = usize> {
    (i * FANOUT + 1..=i * FANOUT + FANOUT).filter(|c| *c < MODULES)
}

fn write_project(root: &Path) {
    let src = root.join("src");
    std::fs::create_dir_all(&src).unwrap();
    for i in 0..MODULES {
        let mut code = String::new();
        for c in children(i) {
            code.push_str(&format!("import {{ v{c} }} from './m{c}';\n"));
        }
        code.push_str(&format!(
            "interface Box{i} {{ n: number; label: string }}\n\
             const box: Box{i} = {{ n: {i}, label: `module {i}` }};\n\
             export function f{i}(x: number): number {{ return x * {i} + box.n; }}\n\
             export const v{i}: number = f{i}(1)"
        ));
        for c in children(i) {
            code.push_str(&format!(" + v{c}"));
        }
        code.push_str(";\n");
        std::fs::write(src.join(format!("m{i}.ts")), code).unwrap();
    }
    std::fs::write(
        root.join("index.html"),
        "<!doctype html><html><body><script type=\"module\" src=\"/src/m0.ts\"></script></body></html>",
    )
    .unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn dev_cold_start_for_1000_modules_is_under_the_threshold() {
    let _ = rustls::crypto::ring::default_provider().install_default();
    let tmp = tempfile::tempdir().unwrap();
    write_project(tmp.path());
    let port = std::net::TcpListener::bind("127.0.0.1:0")
        .unwrap()
        .local_addr()
        .unwrap()
        .port();
    let cfg = PledgeConfig {
        root: tmp.path().to_path_buf(),
        framework: Framework::Pledge,
        mode: BuildMode::Development,
        dev_server: pledgepack_core::config::DevServerConfig {
            port,
            host: "127.0.0.1".into(),
            hmr: true,
            ..Default::default()
        },
        cache: pledgepack_core::config::CacheConfig {
            enabled: false,
            ..Default::default()
        },
        ..Default::default()
    };

    let started = Instant::now();
    let engine = BuildEngine::new(Arc::new(cfg.clone()));
    let server = tokio::spawn(async move {
        let _ = pledgepack_dev_server::serve(engine, &cfg).await;
    });
    let client = reqwest::Client::new();
    let base = format!("http://127.0.0.1:{port}");
    // Wait until the port listens. Each probe gives up after 20 ms: on
    // Windows a connect sent before the listen is retried by the OS only
    // 500 ms later, which would be counted as server time.
    let deadline = Instant::now() + Duration::from_secs(30);
    while !matches!(
        tokio::time::timeout(
            Duration::from_millis(20),
            tokio::net::TcpStream::connect(("127.0.0.1", port))
        )
        .await,
        Ok(Ok(_))
    ) {
        assert!(Instant::now() < deadline, "dev server never listened");
    }
    // The page, as soon as the server answers.
    let page = loop {
        if let Ok(r) = client.get(format!("{base}/")).send().await {
            break r;
        }
        assert!(Instant::now() < deadline, "dev server never answered");
        tokio::time::sleep(Duration::from_millis(5)).await;
    };
    assert!(page.status().is_success(), "page: {}", page.status());
    let html = page.text().await.unwrap();
    assert!(
        html.contains("/src/m0.ts"),
        "page does not load the entry: {html}"
    );
    let ready = started.elapsed();

    // Then the module graph, one wave of the tree at a time.
    let mut wave = vec![0usize];
    let mut fetched = 0;
    // At most six requests in flight, on kept-alive connections: what a
    // browser uses per origin over HTTP/1.1.
    let slots = Arc::new(tokio::sync::Semaphore::new(6));
    while !wave.is_empty() {
        let mut tasks = Vec::new();
        for i in &wave {
            let url = format!("{base}/src/m{i}.ts");
            let client = client.clone();
            let slots = slots.clone();
            tasks.push(tokio::spawn(async move {
                let _slot = slots.acquire_owned().await.unwrap();
                let r = client.get(&url).send().await.unwrap();
                let status = r.status();
                (url, status, r.text().await.unwrap())
            }));
        }
        for t in tasks {
            let (url, status, body) = t.await.unwrap();
            assert!(status.is_success(), "{url}: {status}");
            assert!(!body.contains("interface Box"), "{url} was not transformed");
            fetched += 1;
        }
        wave = wave.iter().flat_map(|i| children(*i)).collect();
    }
    let total = started.elapsed();
    server.abort();
    assert_eq!(fetched, MODULES);

    let limit_ms: u128 = if cfg!(debug_assertions) {
        std::env::var("PLEDGE_DEV_COLD_START_MS")
            .ok()
            .and_then(|v| v.parse().ok())
            .unwrap_or(10_000)
    } else {
        1_000
    };
    eprintln!(
        "dev cold start: server answered in {} ms, {MODULES} modules served in {} ms (limit {limit_ms} ms, {} build)",
        ready.as_millis(),
        total.as_millis(),
        if cfg!(debug_assertions) {
            "debug"
        } else {
            "release"
        }
    );
    assert!(
        total.as_millis() < limit_ms,
        "dev cold start took {} ms for {MODULES} modules (limit {limit_ms} ms)",
        total.as_millis()
    );
}
