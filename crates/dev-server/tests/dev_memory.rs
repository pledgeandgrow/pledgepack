//! ROADMAP-2 goal 144: dev memory stays flat over 1,000 edits.
//!
//! A dev server (in this process, which runs nothing else) serves a
//! 200-module project to an HMR client. One module is edited 1,000 times;
//! after each edit the test waits for the `update` message carrying the
//! new content, so every edit is a real rebuild. Resident memory is read
//! after the first 100 edits (caches warm) and after all 1,000: it may not
//! grow by more than `PLEDGE_DEV_MEMORY_GROWTH_MB` (default 48 MB).

use futures_util::StreamExt;
use pledgepack_core::BuildEngine;
use pledgepack_core::config::{BuildMode, Framework, PledgeConfig};
use std::sync::Arc;
use std::time::{Duration, Instant};
use tokio_tungstenite::tungstenite::Message;

/// Resident set size of this process, in bytes.
fn resident_bytes() -> u64 {
    #[cfg(windows)]
    {
        use windows_sys::Win32::System::ProcessStatus::{
            K32GetProcessMemoryInfo, PROCESS_MEMORY_COUNTERS,
        };
        use windows_sys::Win32::System::Threading::GetCurrentProcess;
        let mut c: PROCESS_MEMORY_COUNTERS = unsafe { std::mem::zeroed() };
        c.cb = std::mem::size_of::<PROCESS_MEMORY_COUNTERS>() as u32;
        let ok = unsafe { K32GetProcessMemoryInfo(GetCurrentProcess(), &mut c, c.cb) };
        assert!(ok != 0, "GetProcessMemoryInfo failed");
        c.WorkingSetSize as u64
    }
    #[cfg(not(windows))]
    {
        let out = std::process::Command::new("ps")
            .args(["-o", "rss=", "-p", &std::process::id().to_string()])
            .output()
            .expect("ps");
        String::from_utf8_lossy(&out.stdout)
            .trim()
            .parse::<u64>()
            .expect("rss")
            * 1024
    }
}

const MODULES: usize = 200;
const EDITS: usize = 1000;
const WARM: usize = 100;

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn dev_memory_stays_flat_over_1000_edits() {
    let _ = rustls::crypto::ring::default_provider().install_default();
    let tmp = tempfile::tempdir().unwrap();
    let src = tmp.path().join("src");
    std::fs::create_dir_all(&src).unwrap();
    let mut index = String::new();
    for i in 1..MODULES {
        std::fs::write(
            src.join(format!("m{i}.ts")),
            format!("export const v{i}: number = {i};\nexport function f{i}(x: number) {{ return x + v{i}; }}\n"),
        )
        .unwrap();
        index.push_str(&format!("import {{ f{i} }} from './m{i}';\n"));
    }
    index.push_str("export const total = 0;\n");
    std::fs::write(src.join("index.ts"), &index).unwrap();
    let edited = src.join("m1.ts");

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
    let engine = BuildEngine::new(Arc::new(cfg.clone()));
    let server = tokio::spawn(async move {
        let _ = pledgepack_dev_server::serve(engine, &cfg).await;
    });
    let client = reqwest::Client::new();
    let base = format!("http://127.0.0.1:{port}");
    let deadline = Instant::now() + Duration::from_secs(30);
    while client
        .get(format!("{base}/src/index.ts"))
        .send()
        .await
        .is_err()
    {
        assert!(Instant::now() < deadline, "dev server never answered");
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    // Load the whole graph once, as the page would.
    for i in 1..MODULES {
        let r = client
            .get(format!("{base}/src/m{i}.ts"))
            .send()
            .await
            .unwrap();
        assert!(r.status().is_success());
    }
    let (mut ws, _) =
        tokio_tungstenite::connect_async(format!("ws://127.0.0.1:{port}/__pledge_hmr"))
            .await
            .expect("ws connect");
    tokio::time::sleep(Duration::from_millis(500)).await; // let the watcher arm

    let mut warm = 0;
    let started = Instant::now();
    let mut n = 0;
    while n < EDITS {
        let marker = format!("edit_{n}_");
        std::fs::write(
            &edited,
            format!("export const v1: number = {n};\nexport function f1(x: number) {{ return x + v1; }}\nexport const {marker} = {n};\n"),
        )
        .unwrap();
        // Wait for the update carrying this edit; the very first may race
        // the watcher start-up, so it is retried once.
        let got = wait_for_update(&mut ws, &marker, Duration::from_secs(10)).await;
        if !got {
            assert!(n == 0, "edit {n}: no HMR update with the new content");
            continue;
        }
        n += 1;
        if n == WARM {
            warm = resident_bytes();
        }
    }
    let end = resident_bytes();
    server.abort();
    let limit_mb: u64 = std::env::var("PLEDGE_DEV_MEMORY_GROWTH_MB")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(48);
    let mb = |b: u64| b as f64 / 1_048_576.0;
    eprintln!(
        "dev memory: {:.1} MB after {WARM} edits, {:.1} MB after {EDITS} edits ({:.1} s; limit +{limit_mb} MB)",
        mb(warm),
        mb(end),
        started.elapsed().as_secs_f64()
    );
    assert!(
        end <= warm + limit_mb * 1_048_576,
        "dev memory grew {:.1} MB over {} edits (limit {limit_mb} MB)",
        mb(end.saturating_sub(warm)),
        EDITS - WARM
    );
}

async fn wait_for_update(
    ws: &mut (
             impl futures_util::Stream<Item = Result<Message, tokio_tungstenite::tungstenite::Error>>
             + Unpin
         ),
    marker: &str,
    within: Duration,
) -> bool {
    let deadline = Instant::now() + within;
    while let Some(left) = deadline.checked_duration_since(Instant::now()) {
        let Ok(Some(Ok(msg))) = tokio::time::timeout(left, ws.next()).await else {
            return false;
        };
        if let Message::Text(t) = msg
            && t.contains("\"update\"")
            && t.contains(marker)
        {
            return true;
        }
    }
    false
}
