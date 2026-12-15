//! ROADMAP-2 goals 146, 151 and 152: build time, peak memory and core
//! scaling on a generated large app.
//!
//! The fixture is a dashboard with 1,000 routes and 10,000 modules: each
//! route entry imports eight feature modules, and each feature imports one
//! of 1,000 shared modules. `pledge build` builds it with every route as
//! an entry.
//!
//! The full-size run, and its thresholds, need a release build and
//! `PLEDGE_SCALE_BENCH=1` (CI job `perf-gates`); without them a 100-route
//! smoke run checks the harness and prints its numbers. Thresholds can be
//! tuned with `PLEDGE_BENCH_MAX_BUILD_MS` (default 60 s) and
//! `PLEDGE_BENCH_MAX_MB_PER_10K` (default 3,072 MB). Measured 2026-12-13
//! (release, Windows, 16 cores): 24.3 s and 2,200 MB per 10k modules.
//!
//! `graph_build_scales_with_cores` builds the same app with
//! `build.parallel` = 1, 2, 4 and 8 and writes the table to
//! `docs/benchmarks/scaling-<os>.md` (committed).

use std::path::Path;
use std::process::Command;
use std::time::{Duration, Instant};

const PER_ROUTE: usize = 8;

fn full() -> bool {
    !cfg!(debug_assertions) && std::env::var_os("PLEDGE_SCALE_BENCH").is_some()
}

fn routes() -> usize {
    if full() { 1000 } else { 100 }
}

fn env_or(name: &str, default: u64) -> u64 {
    std::env::var(name)
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(default)
}

/// Write the dashboard fixture; returns its module count.
fn write_app(root: &Path, routes: usize, parallel: Option<usize>) -> usize {
    let shared = routes;
    for d in ["src/routes", "src/features", "src/shared"] {
        std::fs::create_dir_all(root.join(d)).unwrap();
    }
    for j in 0..shared {
        std::fs::write(
            root.join(format!("src/shared/s{j}.ts")),
            format!("export function s{j}(x: number): number {{ return x * {j} + 1; }}\nexport const unused{j} = 'dead {j}';\n"),
        )
        .unwrap();
    }
    let mut entries = Vec::new();
    for i in 0..routes {
        let mut body = String::new();
        let mut calls = Vec::new();
        for k in 0..PER_ROUTE {
            let a = (i * 7 + k * 13) % shared;
            std::fs::write(
                root.join(format!("src/features/f{i}_{k}.ts")),
                format!(
                    "import {{ s{a} }} from '../shared/s{a}';\nexport interface P{i}_{k} {{ id: number }}\nexport const f{i}_{k} = (p: P{i}_{k}) => s{a}(p.id) + {k};\n"
                ),
            )
            .unwrap();
            body.push_str(&format!(
                "import {{ f{i}_{k} }} from '../features/f{i}_{k}';\n"
            ));
            calls.push(format!("f{i}_{k}({{ id: {i} }})"));
        }
        body.push_str(&format!(
            "export default function Route{i}() {{ return [{}]; }}\nconsole.log(Route{i}());\n",
            calls.join(", ")
        ));
        std::fs::write(root.join(format!("src/routes/r{i}.ts")), body).unwrap();
        entries.push(format!("src/routes/r{i}.ts"));
    }
    let mut cfg = serde_json::json!({ "entry": entries, "outDir": "dist" });
    if let Some(p) = parallel {
        cfg["build"] = serde_json::json!({ "parallel": p });
    }
    std::fs::write(root.join("pledge.json"), cfg.to_string()).unwrap();
    std::fs::write(
        root.join("package.json"),
        r#"{"name":"scale","private":true,"type":"module"}"#,
    )
    .unwrap();
    routes + routes * PER_ROUTE + shared
}

/// Peak resident memory of an exited child, in bytes.
#[cfg(windows)]
fn peak_bytes(child: &std::process::Child) -> u64 {
    use std::os::windows::io::AsRawHandle;
    use windows_sys::Win32::System::ProcessStatus::{
        K32GetProcessMemoryInfo, PROCESS_MEMORY_COUNTERS,
    };
    let mut c: PROCESS_MEMORY_COUNTERS = unsafe { std::mem::zeroed() };
    c.cb = std::mem::size_of::<PROCESS_MEMORY_COUNTERS>() as u32;
    let ok = unsafe { K32GetProcessMemoryInfo(child.as_raw_handle() as _, &mut c, c.cb) };
    assert!(ok != 0, "GetProcessMemoryInfo failed");
    c.PeakWorkingSetSize as u64
}

/// Peak resident memory of the largest child waited for so far, in bytes
/// (the build is the largest this test runs).
#[cfg(unix)]
fn peak_bytes(_child: &std::process::Child) -> u64 {
    let mut ru: libc::rusage = unsafe { std::mem::zeroed() };
    assert_eq!(
        unsafe { libc::getrusage(libc::RUSAGE_CHILDREN, &mut ru) },
        0
    );
    let kb_or_b = ru.ru_maxrss as u64;
    if cfg!(target_os = "macos") {
        kb_or_b
    } else {
        kb_or_b * 1024
    }
}

/// Build the app in `root`: (wall time, peak memory, modules built).
fn build(root: &Path) -> (Duration, u64, usize) {
    let t = Instant::now();
    let mut child = Command::new(env!("CARGO_BIN_EXE_pledge"))
        .arg("build")
        .current_dir(root)
        .env("NO_COLOR", "1")
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .spawn()
        .unwrap();
    let mut stdout = String::new();
    let stderr;
    {
        use std::io::Read;
        let mut so = child.stdout.take().unwrap();
        let mut se = child.stderr.take().unwrap();
        let h = std::thread::spawn(move || {
            let mut s = String::new();
            se.read_to_string(&mut s).ok();
            s
        });
        so.read_to_string(&mut stdout).ok();
        stderr = h.join().unwrap();
    }
    let status = child.wait().unwrap();
    let wall = t.elapsed();
    assert!(status.success(), "build failed:\n{stdout}\n{stderr}");
    let peak = peak_bytes(&child);
    let built = stdout
        .lines()
        .find_map(|l| {
            l.split("Built ")
                .nth(1)?
                .split_whitespace()
                .next()?
                .parse()
                .ok()
        })
        .unwrap_or_else(|| panic!("no summary line:\n{stdout}"));
    (wall, peak, built)
}

#[test]
fn large_app_build_time_and_memory_per_10k_modules() {
    let tmp = tempfile::tempdir().unwrap();
    let modules = write_app(tmp.path(), routes(), None);
    let (wall, peak, built) = build(tmp.path());
    assert_eq!(built, modules, "every module is built");
    let mb = peak as f64 / 1_048_576.0;
    let mb_per_10k = mb * 10_000.0 / modules as f64;
    eprintln!(
        "large app: {} routes, {modules} modules in {} ms, peak {mb:.0} MB ({mb_per_10k:.0} MB per 10k modules){}",
        routes(),
        wall.as_millis(),
        if full() {
            ""
        } else {
            " — smoke run, no thresholds"
        }
    );
    if full() {
        let max_ms = env_or("PLEDGE_BENCH_MAX_BUILD_MS", 60_000);
        let max_mb = env_or("PLEDGE_BENCH_MAX_MB_PER_10K", 3_072);
        assert!(
            wall.as_millis() < max_ms as u128,
            "large-app build took {} ms (limit {max_ms} ms)",
            wall.as_millis()
        );
        assert!(
            mb_per_10k < max_mb as f64,
            "peak memory {mb_per_10k:.0} MB per 10k modules (limit {max_mb} MB)"
        );
    }
}

#[test]
fn graph_build_scales_with_cores() {
    let cores = std::thread::available_parallelism()
        .map(|n| n.get())
        .unwrap_or(1);
    let mut rows = Vec::new();
    let mut base = None;
    for threads in [1usize, 2, 4, 8] {
        let tmp = tempfile::tempdir().unwrap();
        let modules = write_app(tmp.path(), routes(), Some(threads));
        let (wall, _, built) = build(tmp.path());
        assert_eq!(built, modules);
        let base_ms = *base.get_or_insert(wall.as_secs_f64());
        let speedup = base_ms / wall.as_secs_f64();
        eprintln!(
            "parallel={threads}: {} ms (×{speedup:.2})",
            wall.as_millis()
        );
        rows.push((threads, wall.as_millis(), speedup));
    }
    if full() {
        let mut md = format!(
            "# Build scaling ({os}, {cores} logical cores)\n\n\
             Generated by `PLEDGE_SCALE_BENCH=1 cargo test --release -p pledgepack-cli --test scale_bench graph_build_scales_with_cores`\n\
             (ROADMAP-2 goal 152): the 1,000-route, {n}-module fixture built with `build.parallel` = N.\n\n\
             | build.parallel | wall time (ms) | speedup |\n|---:|---:|---:|\n",
            os = std::env::consts::OS,
            n = routes() * (PER_ROUTE + 2),
        );
        for (t, ms, s) in &rows {
            md.push_str(&format!("| {t} | {ms} | {s:.2}× |\n"));
        }
        let dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../docs/benchmarks");
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join(format!("scaling-{}.md", std::env::consts::OS)), md).unwrap();
        // A regression guard, not the goal: on 2026-12-13 the graph walk
        // (dependency scans and resolution) still runs on one thread, and 8
        // threads gave ×1.64 (Windows, 16 cores).
        if cores >= 8 {
            let at8 = rows.last().unwrap().2;
            assert!(at8 >= 1.4, "8 threads gave only ×{at8:.2} over 1 thread");
        }
    }
}

/// Every output file under `dir`, by path relative to it.
fn output_files(dir: &Path) -> std::collections::BTreeMap<String, Vec<u8>> {
    fn walk(base: &Path, dir: &Path, out: &mut std::collections::BTreeMap<String, Vec<u8>>) {
        for e in std::fs::read_dir(dir).unwrap().flatten() {
            let p = e.path();
            if p.is_dir() {
                walk(base, &p, out);
            } else {
                let rel = p
                    .strip_prefix(base)
                    .unwrap()
                    .to_string_lossy()
                    .replace('\\', "/");
                out.insert(rel, std::fs::read(&p).unwrap());
            }
        }
    }
    let mut out = std::collections::BTreeMap::new();
    walk(dir, dir, &mut out);
    out
}

#[test]
fn graph_walk_output_is_identical_across_thread_counts() {
    // ROADMAP-2 goal 152: the walk scans, resolves and hashes in parallel,
    // but merges in the serial order, so the output does not depend on the
    // thread count. Two identical copies of one package (a nested npm copy)
    // exercise the order-sensitive first-copy-wins de-duplication.
    let routes = routes().min(100);
    let mut outputs = Vec::new();
    for threads in [1usize, 8] {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        write_app(root, routes, Some(threads));
        for dir in ["node_modules/dup", "node_modules/wrap/node_modules/dup"] {
            std::fs::create_dir_all(root.join(dir)).unwrap();
            std::fs::write(
                root.join(dir).join("package.json"),
                r#"{"name":"dup","version":"1.0.0","type":"module","main":"index.js"}"#,
            )
            .unwrap();
            std::fs::write(root.join(dir).join("index.js"), "export default 'dup';\n").unwrap();
        }
        std::fs::write(
            root.join("node_modules/wrap/package.json"),
            r#"{"name":"wrap","version":"1.0.0","type":"module","main":"index.js"}"#,
        )
        .unwrap();
        std::fs::write(
            root.join("node_modules/wrap/index.js"),
            "import d from 'dup';\nexport default 'wrap:' + d;\n",
        )
        .unwrap();
        for i in 0..routes {
            let route = root.join(format!("src/routes/r{i}.ts"));
            let body = std::fs::read_to_string(&route).unwrap();
            std::fs::write(
                &route,
                format!("import dup from 'dup';\nimport wrap from 'wrap';\nconsole.log(dup, wrap);\n{body}"),
            )
            .unwrap();
        }
        build(root);
        // pledge.json differs (`build.parallel`), so the signed manifest's
        // config hash does too; every emitted file is compared.
        let mut files = output_files(&root.join("dist"));
        files.remove(".pledge-manifest.json");
        outputs.push(files);
    }
    let (one, eight) = (&outputs[0], &outputs[1]);
    assert!(one.len() > routes, "{} output files", one.len());
    assert_eq!(
        one.keys().collect::<Vec<_>>(),
        eight.keys().collect::<Vec<_>>(),
        "same output files"
    );
    for (name, bytes) in one {
        assert!(
            eight[name] == *bytes,
            "{name} differs between 1 and 8 threads"
        );
    }
}
