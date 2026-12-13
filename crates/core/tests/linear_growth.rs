//! ROADMAP-2 goal 153: no quadratic paths in chunk assembly or HTML
//! injection. Each is run on an input and on one ten times larger; the
//! larger run may take at most `LIMIT` times as long (linear growth is
//! ~10×, quadratic ~100×). Each size is timed `RUNS` times and the fastest
//! run counts, so a busy machine does not fail the check. Export-demand
//! analysis has the same check in the optimizer crate
//! (`export_demand_grows_linearly`).

use pledgepack_core::config::{BuildMode, Framework, PledgeConfig};
use pledgepack_core::engine::BuildEngine;
use std::path::Path;
use std::sync::Arc;
use std::time::{Duration, Instant};

const LIMIT: f64 = 25.0;
const RUNS: usize = 3;

fn fastest(mut f: impl FnMut() -> Duration) -> Duration {
    (0..RUNS).map(|_| f()).min().unwrap()
}

fn assert_linear(what: &str, small: Duration, large: Duration) {
    let ratio = large.as_secs_f64() / small.as_secs_f64().max(1e-6);
    eprintln!("{what}: {small:?} → {large:?} for 10× the input (×{ratio:.1}, limit ×{LIMIT})");
    assert!(
        ratio < LIMIT,
        "{what} grew ×{ratio:.1} for 10× the input (limit ×{LIMIT}): quadratic?"
    );
}

/// One entry reaching `n` modules (a chain with extra back edges).
fn write_app(root: &Path, n: usize) {
    let src = root.join("src");
    std::fs::create_dir_all(&src).unwrap();
    for i in 0..n {
        let mut s = String::new();
        if i > 0 {
            s.push_str(&format!("import {{ v{p} }} from './m{p}';\n", p = i - 1));
        }
        if i > 3 {
            s.push_str(&format!("import {{ v{p} }} from './m{p}';\n", p = i / 2));
        }
        s.push_str(&format!("export const v{i} = {i}"));
        if i > 0 {
            s.push_str(&format!(" + v{}", i - 1));
        }
        if i > 3 {
            s.push_str(&format!(" + v{}", i / 2));
        }
        s.push_str(";\nexport const unused");
        s.push_str(&format!("{i} = 'x';\n"));
        std::fs::write(src.join(format!("m{i}.ts")), s).unwrap();
    }
    std::fs::write(
        src.join("index.ts"),
        format!(
            "import {{ v{l} }} from './m{l}';\nconsole.log(v{l});\n",
            l = n - 1
        ),
    )
    .unwrap();
}

/// Time of the emit phase (chunk assembly and writing) for an `n`-module
/// build; the build itself is not timed.
fn emit_time(n: usize) -> Duration {
    let tmp = tempfile::tempdir().unwrap();
    write_app(tmp.path(), n);
    let cfg = PledgeConfig {
        root: tmp.path().to_path_buf(),
        entry: vec!["src/index.ts".into()],
        mode: BuildMode::Production,
        framework: Framework::Pledge,
        out_dir: tmp.path().join("dist"),
        cache: pledgepack_core::config::CacheConfig {
            enabled: false,
            ..Default::default()
        },
        ..Default::default()
    };
    let mut engine = BuildEngine::new(Arc::new(cfg));
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    let built = rt.block_on(engine.build()).expect("build");
    assert_eq!(built.modules_built + built.modules_cached, n + 1);
    fastest(|| {
        let t = Instant::now();
        engine.emit().expect("emit");
        t.elapsed()
    })
}

#[test]
fn chunk_assembly_grows_linearly() {
    let small = emit_time(150);
    let large = emit_time(1500);
    assert_linear("chunk assembly (emit)", small, large);
}

/// A page with `n` existing tags and `n` built files to link and hash.
fn html_time(n: usize) -> Duration {
    let tmp = tempfile::tempdir().unwrap();
    let out = tmp.path();
    let mut page = String::from("<!doctype html><html><head><title>t</title>\n");
    for i in 0..n {
        page.push_str(&format!("<meta name=\"m{i}\" content=\"{i}\">\n"));
    }
    page.push_str("</head><body>\n");
    for i in 0..n {
        page.push_str(&format!("<div id=\"d{i}\"><p>row {i}</p></div>\n"));
    }
    page.push_str("</body></html>\n");
    let mut links = String::new();
    let mut scripts = String::new();
    for i in 0..n {
        std::fs::write(out.join(format!("c{i}.js")), format!("console.log({i});")).unwrap();
        std::fs::write(out.join(format!("s{i}.css")), format!(".a{i}{{color:red}}")).unwrap();
        links.push_str(&format!("<link rel=\"stylesheet\" href=\"/s{i}.css\">\n<link rel=\"modulepreload\" href=\"/c{i}.js\">\n"));
        scripts.push_str(&format!(
            "<script type=\"module\" src=\"/c{i}.js\"></script>\n"
        ));
    }
    fastest(|| {
        let t = Instant::now();
        let html = pledgepack_core::html_doc::inject_head_end(&page, &links);
        let html = pledgepack_core::html_doc::inject_body_end(&html, &scripts);
        let html = pledgepack_core::security::inject_sri_into_html_with(&html, out, "sha384");
        assert_eq!(html.matches("integrity=").count(), 3 * n);
        t.elapsed()
    })
}

#[test]
fn html_injection_grows_linearly() {
    let small = html_time(300);
    let large = html_time(3000);
    assert_linear("HTML injection (links, scripts, SRI)", small, large);
}
