//! End-to-end regression tests for bugs found by running the real CLI:
//! migrate hang, init, test runner (tests/ dir + relative imports), config
//! unknown-key detection, clean parse errors, missing-export errors,
//! `--root` fail-fast and positional `completions`.

use std::path::Path;
use std::process::{Command, Output, Stdio};
use std::time::{Duration, Instant};

fn write(root: &Path, rel: &str, body: &str) {
    let p = root.join(rel);
    std::fs::create_dir_all(p.parent().unwrap()).unwrap();
    std::fs::write(p, body).unwrap();
}

/// Run `pledge <args>` in `dir` with stdin closed and a hard timeout (a hang
/// fails the test instead of blocking CI).
fn pledge(dir: &Path, args: &[&str]) -> Output {
    let mut child = Command::new(env!("CARGO_BIN_EXE_pledge"))
        .current_dir(dir)
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn pledge");
    // Drain the pipes on reader threads while polling — a child whose output
    // exceeds the OS pipe buffer blocks on write and never exits, deadlocking
    // the try_wait loop (`pledge completions bash` emits a >64KB script).
    let mut out_pipe = child.stdout.take().unwrap();
    let mut err_pipe = child.stderr.take().unwrap();
    let out_t = std::thread::spawn(move || {
        let mut v = Vec::new();
        let _ = std::io::Read::read_to_end(&mut out_pipe, &mut v);
        v
    });
    let err_t = std::thread::spawn(move || {
        let mut v = Vec::new();
        let _ = std::io::Read::read_to_end(&mut err_pipe, &mut v);
        v
    });
    let deadline = Instant::now() + Duration::from_secs(90);
    let status = loop {
        if let Some(s) = child.try_wait().unwrap() {
            break s;
        }
        if Instant::now() > deadline {
            let _ = child.kill();
            panic!("`pledge {}` hung (>90s)", args.join(" "));
        }
        std::thread::sleep(Duration::from_millis(50));
    };
    Output {
        status,
        stdout: out_t.join().unwrap(),
        stderr: err_t.join().unwrap(),
    }
}

fn text(o: &Output) -> String {
    format!(
        "{}{}",
        String::from_utf8_lossy(&o.stdout),
        String::from_utf8_lossy(&o.stderr)
    )
}

const VITE: &str = r#"import { defineConfig } from 'vite'
import react from '@vitejs/plugin-react'
export default defineConfig({
  plugins: [react()],
  server: { port: 5199, open: true },
  resolve: { alias: { '@': '/src' } },
  build: { outDir: 'build', sourcemap: true, target: 'es2020' },
  define: { __APP__: '"x"' },
})
"#;

fn vite_project() -> tempfile::TempDir {
    let t = tempfile::tempdir().unwrap();
    let r = t.path();
    write(r, "vite.config.ts", VITE);
    write(
        r,
        "package.json",
        r#"{"name":"p","dependencies":{"react":"18"}}"#,
    );
    write(
        r,
        "index.html",
        "<html><body><div id=root></div><script type=\"module\" src=\"/src/main.tsx\"></script></body></html>",
    );
    write(r, "src/main.tsx", "export const x: number = 1;\n");
    t
}

#[test]
fn migrate_does_not_hang_and_maps_vite_settings() {
    let p = vite_project();
    let dry = pledge(p.path(), &["migrate", "--dry-run"]);
    let out = text(&dry);
    assert!(dry.status.success(), "{out}");
    assert!(out.contains("port: 5199"), "{out}");
    assert!(out.contains("outDir: 'build'"), "{out}");
    assert!(
        !p.path().join("pledge.config.ts").exists(),
        "dry run wrote a file"
    );

    let real = pledge(p.path(), &["migrate"]);
    assert!(real.status.success(), "{}", text(&real));
    let cfg = std::fs::read_to_string(p.path().join("pledge.config.ts")).unwrap();
    for needle in [
        "5199",
        "'build'",
        "es2020",
        "__APP__",
        "resolveAlias",
        "sourceMaps: true",
    ] {
        assert!(cfg.contains(needle), "missing {needle}:\n{cfg}");
    }
}

#[test]
fn init_carries_settings_adds_scripts_and_detects_typescript() {
    let p = vite_project();
    let o = pledge(p.path(), &["init"]);
    let out = text(&o);
    assert!(o.status.success(), "{out}");
    assert!(out.contains("TypeScript:     yes"), "{out}");
    let cfg = std::fs::read_to_string(p.path().join("pledge.config.ts")).unwrap();
    assert!(cfg.contains("5199") && cfg.contains("'build'"), "{cfg}");
    assert!(p.path().join("tsconfig.json").exists());
    let pkg: serde_json::Value =
        serde_json::from_str(&std::fs::read_to_string(p.path().join("package.json")).unwrap())
            .unwrap();
    assert_eq!(pkg["scripts"]["dev"], "pledgepack dev");
    assert_eq!(pkg["scripts"]["build"], "pledgepack build");
}

#[cfg(feature = "extras")]
fn test_project() -> tempfile::TempDir {
    let t = tempfile::tempdir().unwrap();
    let r = t.path();
    write(
        r,
        "pledge.json",
        r#"{"entry":["src/index.ts"],"cache":{"enabled":false}}"#,
    );
    write(r, "src/index.ts", "export {};\n");
    write(
        r,
        "src/utils.ts",
        "export function greet(n: string): string { return 'hi ' + n; }\nexport default 7;\n",
    );
    write(
        r,
        "tests/utils.test.ts",
        "import { describe, it, expect } from 'vitest';\nimport def, { greet } from '../src/utils';\ndescribe('greet', () => {\n  it('greets', () => { expect(greet('bob')).toBe('hi bob'); expect(def).toBe(7); });\n});\n",
    );
    write(
        r,
        "src/x.test.ts",
        "import { greet } from './utils';\nit('works', () => { expect(greet('a')).toBe('hi a'); });\n",
    );
    t
}

#[test]
#[cfg(feature = "extras")]
fn test_runner_finds_tests_dir_and_bundles_relative_imports() {
    let p = test_project();
    let o = pledge(p.path(), &["test"]);
    let out = text(&o);
    assert!(o.status.success(), "{out}");
    assert!(out.contains("Found 2 test file(s)"), "{out}");
    assert!(out.contains("2 passed"), "{out}");
    assert!(!out.contains("not defined"), "{out}");
}

#[test]
fn unknown_config_keys_warn_with_suggestion_and_fail_under_strict() {
    let t = tempfile::tempdir().unwrap();
    let r = t.path();
    write(
        r,
        "pledge.config.ts",
        "export default { entri: ['a'], bogusField: 1 };\n",
    );
    let o = pledge(r, &["config"]);
    let out = text(&o);
    assert!(
        out.contains("entri") && out.contains("Did you mean 'entry'"),
        "{out}"
    );
    assert!(out.contains("bogusField"), "{out}");
    assert!(!out.contains("no issues found"), "{out}");
    let s = pledge(r, &["--strict", "config"]);
    assert!(!s.status.success(), "{}", text(&s));
}

#[test]
fn build_parse_error_is_clean_and_fails() {
    let t = tempfile::tempdir().unwrap();
    let r = t.path();
    write(
        r,
        "pledge.json",
        r#"{"entry":["src/index.tsx"],"cache":{"enabled":false},"outDir":"dist"}"#,
    );
    write(r, "src/index.tsx", "export const a = 1;\nconst b = ;\n");
    let o = pledge(r, &["build"]);
    let out = text(&o);
    assert!(!o.status.success(), "{out}");
    assert!(out.contains("error: "), "{out}");
    assert!(out.contains("--> src/index.tsx:2:"), "{out}");
    assert!(out.contains("const b = ;"), "{out}");
    for noise in ["OxcDiagnostic", "LabeledSpan", "Task computation failed"] {
        assert!(!out.contains(noise), "{noise} leaked:\n{out}");
    }
}

#[test]
fn build_reports_every_module_with_a_syntax_error() {
    // ROADMAP-2 goal 165: three broken modules give three diagnostics and
    // a count, not only the first, and no panic.
    let t = tempfile::tempdir().unwrap();
    let r = t.path();
    write(
        r,
        "pledge.json",
        r#"{"entry":["src/index.ts"],"cache":{"enabled":false},"outDir":"dist"}"#,
    );
    write(
        r,
        "src/index.ts",
        "import { a } from './a';\nimport { b } from './b';\nimport { c } from './c';\nconsole.log(a, b, c);\n",
    );
    write(r, "src/a.ts", "export const a = ;\n");
    write(r, "src/b.ts", "export const b = 1;\nfunction (\n");
    write(r, "src/c.ts", "export const c = {;\n");
    let o = pledge(r, &["build"]);
    let out = text(&o);
    assert!(!o.status.success(), "{out}");
    for f in ["src/a.ts:1:", "src/b.ts:2:", "src/c.ts:1:"] {
        assert!(out.contains(&format!("--> {f}")), "missing {f}:\n{out}");
    }
    assert!(out.contains("3 modules failed to build"), "{out}");
    assert!(!out.contains("panicked"), "{out}");
}

#[test]
fn build_rejects_import_of_missing_export() {
    let t = tempfile::tempdir().unwrap();
    let r = t.path();
    write(
        r,
        "pledge.json",
        r#"{"entry":["src/index.ts"],"cache":{"enabled":false},"outDir":"dist"}"#,
    );
    write(
        r,
        "src/index.ts",
        "import { zzz } from './utils';\nconsole.log(zzz);\n",
    );
    write(r, "src/utils.ts", "export const aaa = 1;\n");
    let o = pledge(r, &["build"]);
    let out = text(&o);
    assert!(!o.status.success(), "{out}");
    assert!(
        out.contains("\"zzz\" is not exported by \"src/utils.ts\""),
        "{out}"
    );
}

#[test]
fn nonexistent_root_fails_fast_and_completions_accepts_positional_shell() {
    let t = tempfile::tempdir().unwrap();
    let missing = t.path().join("nope");
    let o = pledge(t.path(), &["--root", missing.to_str().unwrap(), "build"]);
    assert!(!o.status.success());
    assert!(
        text(&o).contains("Project root does not exist"),
        "{}",
        text(&o)
    );
    assert!(!missing.exists());

    let c = pledge(t.path(), &["completions", "bash"]);
    assert!(c.status.success(), "{}", text(&c));
    assert!(String::from_utf8_lossy(&c.stdout).contains("_pledge"));
    let c2 = pledge(t.path(), &["completions", "-s", "bash"]);
    assert!(c2.status.success());
}

fn http_get(port: u16, path: &str, accept_encoding: &str) -> String {
    use std::io::{Read, Write};
    let mut s = std::net::TcpStream::connect(("127.0.0.1", port)).unwrap();
    s.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
    write!(
        s,
        "GET {path} HTTP/1.1\r\nHost: x\r\nAccept: */*\r\nAccept-Encoding: {accept_encoding}\r\nConnection: close\r\n\r\n"
    )
    .unwrap();
    let mut buf = Vec::new();
    let _ = s.read_to_end(&mut buf);
    String::from_utf8_lossy(&buf).to_string()
}

#[test]
#[allow(clippy::zombie_processes)]
fn preview_spa_fallback_headers_and_asset_404s() {
    let t = tempfile::tempdir().unwrap();
    let r = t.path();
    write(r, "dist/index.html", "<html>INDEX</html>");
    write(r, "dist/app.js", "console.log(1)");
    write(r, "dist/app.js.map", "{}");
    write(r, "dist/.env", "SECRET=1");
    let port = std::net::TcpListener::bind("127.0.0.1:0")
        .unwrap()
        .local_addr()
        .unwrap()
        .port();
    let mut child = Command::new(env!("CARGO_BIN_EXE_pledge"))
        .current_dir(r)
        .args(["preview", "--out-dir", "dist", "--port", &port.to_string()])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    let deadline = Instant::now() + Duration::from_secs(30);
    while std::net::TcpStream::connect(("127.0.0.1", port)).is_err() {
        if Instant::now() >= deadline {
            let _ = child.kill();
            let _ = child.wait();
            panic!("preview did not start");
        }
        std::thread::sleep(Duration::from_millis(100));
    }
    let route = http_get(port, "/about", "gzip");
    let missing = http_get(port, "/missing.js", "gzip");
    let map = http_get(port, "/app.js.map", "gzip").to_lowercase();
    let env = http_get(port, "/.env", "gzip");
    let js = http_get(port, "/app.js", "gzip").to_lowercase();
    let _ = child.kill();
    assert!(
        route.starts_with("HTTP/1.1 200") && route.contains("INDEX"),
        "{route}"
    );
    assert!(missing.starts_with("HTTP/1.1 404"), "{missing}");
    assert!(
        env.starts_with("HTTP/1.1 404") && !env.contains("SECRET"),
        "{env}"
    );
    assert!(map.contains("content-type: application/json"), "{map}");
    assert!(js.contains("vary: accept-encoding"), "{js}");
    assert!(js.contains("x-content-type-options: nosniff"), "{js}");
    assert!(js.contains("referrer-policy:"), "{js}");
}

/// ROADMAP goal 60 / SECURITY-100 #60: a cache directory holding a pre-MAC
/// pack fails the build with an error naming the fix, instead of being
/// silently skipped; `pledge cache clear` makes the build pass again.
#[test]
fn pre_mac_cache_pack_fails_the_build_until_cleared() {
    let t = tempfile::tempdir().unwrap();
    let r = t.path();
    write(
        r,
        "pledge.json",
        r#"{"entry":["src/index.ts"],"outDir":"dist"}"#,
    );
    write(r, "src/index.ts", "export const a: number = 1;\n");
    write(r, "node_modules/.pledge-cache/pack-0-1.dat", "x");
    write(r, "node_modules/.pledge-cache/pack-0-1.idx", "legacy rows");
    let o = pledge(r, &["build"]);
    let out = text(&o);
    assert!(!o.status.success(), "{out}");
    assert!(out.contains("below the cache format floor"), "{out}");
    assert!(out.contains("pledge cache clear"), "{out}");
    let o = pledge(r, &["cache", "clear"]);
    assert!(o.status.success(), "{}", text(&o));
    let o = pledge(r, &["build"]);
    assert!(o.status.success(), "{}", text(&o));
}

/// ROADMAP goal 59 / SECURITY-100 #55: `pledge cache rotate-key` removes the
/// files signed with the old key and the next build repopulates the cache.
#[test]
fn cache_rotate_key_invalidates_and_the_next_build_passes() {
    if std::env::var_os("PLEDGE_LOCAL_CACHE_KEY").is_some() {
        return;
    }
    let t = tempfile::tempdir().unwrap();
    let r = t.path();
    write(
        r,
        "pledge.json",
        r#"{"entry":["src/index.ts"],"outDir":"dist"}"#,
    );
    write(r, "src/index.ts", "export const a: number = 1;\n");
    let o = pledge(r, &["build"]);
    assert!(o.status.success(), "{}", text(&o));
    // Only the legacy engine keeps a graph file: put one there.
    let graph = r.join("node_modules/.pledge-cache/module_graph.bin");
    assert!(!graph.exists(), "the default engine never reads it");
    std::fs::write(&graph, b"signed with the old key").unwrap();
    let o = pledge(r, &["cache", "rotate-key"]);
    let out = text(&o);
    assert!(o.status.success(), "{out}");
    assert!(out.contains("Invalidated"), "{out}");
    assert!(
        !r.join("node_modules/.pledge-cache/module_graph.bin")
            .exists()
    );
    let o = pledge(r, &["build"]);
    assert!(o.status.success(), "{}", text(&o));
}

/// ROADMAP goals 26, 197: a config that still sets a removed key fails with
/// a pointer to `migrate`; `pledge migrate` removes it and the build passes.
#[test]
fn removed_config_keys_fail_until_migrate_removes_them() {
    let t = tempfile::tempdir().unwrap();
    let r = t.path();
    write(
        r,
        "pledge.json",
        r#"{"entry":["src/index.ts"],"outDir":"dist","federation":{"name":"host"}}"#,
    );
    write(r, "src/index.ts", "export const a = 1;\n");
    let o = pledge(r, &["build"]);
    let out = text(&o);
    assert!(!o.status.success(), "{out}");
    assert!(
        out.contains("`federation` was removed") && out.contains("pledge migrate"),
        "{out}"
    );
    let o = pledge(r, &["migrate"]);
    let out = text(&o);
    assert!(o.status.success(), "{out}");
    assert!(out.contains("removed `federation`"), "{out}");
    let o = pledge(r, &["build"]);
    assert!(o.status.success(), "{}", text(&o));
    // `--codegen` is gone with GraphQL type generation: refused with a
    // pointer to `migrate`, which removes it from package.json scripts
    // (ROADMAP-2 goal 197).
    let o = pledge(r, &["build", "--codegen"]);
    assert_eq!(o.status.code(), Some(2), "{}", text(&o));
    assert!(text(&o).contains("pledge migrate"), "{}", text(&o));
    write(
        r,
        "package.json",
        "{\"name\":\"a\",\"scripts\":{\"build\":\"pledge build --codegen\"}}\n",
    );
    let o = pledge(r, &["migrate"]);
    assert!(o.status.success(), "{}", text(&o));
    assert!(
        text(&o).contains("`pledge build --codegen` → `pledge build`"),
        "{}",
        text(&o)
    );
    let pkg = std::fs::read_to_string(r.join("package.json")).unwrap();
    assert_eq!(
        pkg,
        "{\"name\":\"a\",\"scripts\":{\"build\":\"pledge build\"}}\n"
    );
}

/// ROADMAP-2 goal 195: a forced panic writes a crash report with no
/// absolute paths, env values or source text, and says where it is.
#[test]
fn forced_panic_writes_a_redacted_crash_report() {
    let project = tempfile::tempdir().unwrap();
    let reports = tempfile::tempdir().unwrap();
    let secret = "sk-live-0123456789abcdef";
    let out = Command::new(env!("CARGO_BIN_EXE_pledge"))
        .current_dir(project.path())
        .arg("build")
        .env("PLEDGE_DEBUG_FORCE_PANIC", "1")
        .env("PLEDGE_DEBUG_FORCE_PANIC_VALUE", secret)
        .env("PLEDGE_CRASH_DIR", reports.path())
        .env_remove("RUST_BACKTRACE")
        .output()
        .unwrap();
    assert!(!out.status.success());
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(stderr.contains("crash report"), "{stderr}");
    assert!(!stderr.contains(secret), "{stderr}");
    let files: Vec<_> = std::fs::read_dir(reports.path())
        .unwrap()
        .flatten()
        .map(|e| e.path())
        .collect();
    assert_eq!(files.len(), 1, "{files:?}");
    let report = std::fs::read_to_string(&files[0]).unwrap();
    let project_dir = project.path().to_string_lossy().to_string();
    let user_dir = std::env::var("USERPROFILE")
        .or_else(|_| std::env::var("HOME"))
        .unwrap_or_default();
    for leak in [secret, "apiKey", "app.tsx\" at", project_dir.as_str()] {
        assert!(!report.contains(leak), "{leak:?} leaked:\n{report}");
    }
    if !user_dir.is_empty() {
        assert!(!report.contains(&user_dir), "home dir leaked:\n{report}");
    }
    assert!(report.contains("command: build"), "{report}");
    assert!(
        report.contains("location: crates/cli/src/crash.rs:"),
        "{report}"
    );
    assert!(
        report.contains("<path>") && report.contains("<text>"),
        "{report}"
    );
}

/// ROADMAP-2 goal 184: `pledge plugin lock` pins the configured plugins;
/// a plugin modified afterwards fails the build until it is re-locked.
#[test]
#[cfg(feature = "js-plugins")]
fn modified_plugin_fails_the_build_against_the_lockfile() {
    let t = tempfile::tempdir().unwrap();
    let r = t.path();
    write(
        r,
        "pledge.config.json",
        r#"{"entry":["src/main.ts"],"plugins":["plugins/banner.js"],"pluginSecurity":{"requireSigned":false}}"#,
    );
    write(
        r,
        "index.html",
        "<html><body><script type=\"module\" src=\"/src/main.ts\"></script></body></html>",
    );
    write(r, "src/main.ts", "export const x: number = 1;\n");
    write(
        r,
        "plugins/banner.js",
        "export default { name: 'banner', transform(code) { return null; } };\n",
    );
    let out = pledge(r, &["build"]);
    assert!(out.status.success(), "unlocked build: {}", text(&out));

    let out = pledge(r, &["plugin", "lock"]);
    assert!(out.status.success(), "{}", text(&out));
    let lock = std::fs::read_to_string(r.join("pledge-plugins.lock")).unwrap();
    assert!(lock.contains("plugins/banner.js"), "{lock}");
    let out = pledge(r, &["build"]);
    assert!(out.status.success(), "locked build: {}", text(&out));
    assert!(
        text(&out).contains("match pledge-plugins.lock"),
        "{}",
        text(&out)
    );

    write(
        r,
        "plugins/banner.js",
        "export default { name: 'banner', transform(code) { return code + '/*x*/'; } };\n",
    );
    let out = pledge(r, &["build"]);
    assert!(
        !out.status.success(),
        "a modified plugin must fail the build"
    );
    assert!(
        text(&out).contains("plugins/banner.js: file changed"),
        "{}",
        text(&out)
    );

    let out = pledge(r, &["plugin", "lock"]);
    assert!(out.status.success(), "{}", text(&out));
    let out = pledge(r, &["build"]);
    assert!(out.status.success(), "re-locked build: {}", text(&out));
}

/// ROADMAP-2 goal 160: import attributes. `type: 'json'` builds the JSON
/// module, `type: 'css'` becomes a constructed `CSSStyleSheet` (its CSS is
/// not added to the page stylesheet), and an unknown type fails the build.
#[test]
fn import_attributes_build_json_css_and_refuse_unknown_types() {
    let t = tempfile::tempdir().unwrap();
    let r = t.path();
    write(
        r,
        "pledge.config.json",
        r#"{"entry":["src/main.ts"],"outDir":"dist"}"#,
    );
    write(
        r,
        "index.html",
        "<html><body><script type=\"module\" src=\"/src/main.ts\"></script></body></html>",
    );
    write(r, "src/d.json", r#"{"answer":42}"#);
    write(r, "src/sheet.css", ".only-in-sheet{color:red}\n");
    write(
        r,
        "src/main.ts",
        "import d from './d.json' with { type: 'json' };\n\
         import sheet from './sheet.css' with { type: 'css' };\n\
         (globalThis as any).out = [d.answer, sheet];\n",
    );
    let out = pledge(r, &["build"]);
    assert!(out.status.success(), "{}", text(&out));
    let mut js = String::new();
    let mut css = String::new();
    for e in std::fs::read_dir(r.join("dist")).unwrap().flatten() {
        let p = e.path();
        match p.extension().and_then(|x| x.to_str()) {
            Some("js") => js.push_str(&std::fs::read_to_string(&p).unwrap()),
            Some("css") => css.push_str(&std::fs::read_to_string(&p).unwrap()),
            _ => {}
        }
    }
    assert!(js.contains("42"), "JSON module bundled: {js}");
    assert!(js.contains("new CSSStyleSheet"), "{js}");
    assert!(js.contains(".only-in-sheet{color:red}"), "{js}");
    assert!(
        !css.contains("only-in-sheet"),
        "CSS module script leaked into page CSS: {css}"
    );

    // The sheet's CSS is an input of the importing module: editing it must
    // reach the next (cached) build.
    write(r, "src/sheet.css", ".edited-sheet{color:blue}\n");
    let out = pledge(r, &["build"]);
    assert!(out.status.success(), "{}", text(&out));
    let rebuilt: String = std::fs::read_dir(r.join("dist"))
        .unwrap()
        .flatten()
        .map(|e| e.path())
        .filter(|p| p.extension().is_some_and(|x| x == "js"))
        .map(|p| std::fs::read_to_string(p).unwrap())
        .collect();
    assert!(
        rebuilt.contains(".edited-sheet{color:blue}"),
        "stale sheet: {rebuilt}"
    );

    write(
        r,
        "src/main.ts",
        "import w from './d.json' with { type: 'webassembly' };\nconsole.log(w);\n",
    );
    let out = pledge(r, &["build"]);
    assert!(!out.status.success(), "unknown attribute type must fail");
    assert!(
        text(&out).contains("unsupported import attribute type 'webassembly'"),
        "{}",
        text(&out)
    );
}

/// A local TCP listener that counts connections and answers each with 404.
fn counting_listener() -> (u16, std::sync::Arc<std::sync::atomic::AtomicUsize>) {
    use std::io::{Read, Write};
    let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let port = l.local_addr().unwrap().port();
    let hits = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let h = hits.clone();
    std::thread::spawn(move || {
        for mut s in l.incoming().flatten() {
            h.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            let _ = s.set_read_timeout(Some(std::time::Duration::from_millis(500)));
            let mut buf = [0u8; 4096];
            let _ = s.read(&mut buf);
            let _ = s.write_all(
                b"HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
            );
        }
    });
    (port, hits)
}

#[test]
fn offline_build_makes_no_network_request() {
    // ROADMAP goal 40: the build's only network inputs are declared in
    // config (remote cache, webhooks) and named in the output; `--offline`
    // turns them off. A local listener plays both endpoints.
    let (port, hits) = counting_listener();
    let t = tempfile::tempdir().unwrap();
    let r = t.path();
    write(
        r,
        "pledge.json",
        &format!(
            r#"{{"entry":["src/main.ts"],"outDir":"dist",
  "cache":{{"enabled":true,"remote":{{"enabled":true,"backend":"http","endpoint":"http://127.0.0.1:{port}","allowInsecureHttp":true,"allowUnsigned":true}}}},
  "webhooks":{{"enabled":true,"onBuild":"http://127.0.0.1:{port}/hook"}}}}"#
        ),
    );
    write(r, "src/main.ts", "console.log('offline');\n");

    let o = pledge(r, &["build", "--offline"]);
    let out = text(&o);
    assert!(o.status.success(), "{out}");
    assert!(out.contains("offline: no network requests"), "{out}");
    std::thread::sleep(std::time::Duration::from_millis(300));
    assert_eq!(
        hits.load(std::sync::atomic::Ordering::SeqCst),
        0,
        "offline build connected:\n{out}"
    );

    // Control: the same build online names its network inputs and does
    // contact them, so the zero above is meaningful.
    std::fs::remove_dir_all(r.join("node_modules")).ok();
    let o = pledge(r, &["build"]);
    let out = text(&o);
    assert!(o.status.success(), "{out}");
    assert!(
        out.contains(&format!(
            "network input: remote cache http://127.0.0.1:{port}"
        )),
        "{out}"
    );
    assert!(
        out.contains(&format!(
            "network input: webhook http://127.0.0.1:{port}/hook"
        )),
        "{out}"
    );
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
    while hits.load(std::sync::atomic::Ordering::SeqCst) == 0
        && std::time::Instant::now() < deadline
    {
        std::thread::sleep(std::time::Duration::from_millis(50));
    }
    assert!(
        hits.load(std::sync::atomic::Ordering::SeqCst) > 0,
        "online build never connected:\n{out}"
    );
}

#[test]
#[cfg(not(feature = "extras"))]
fn side_features_are_not_in_the_default_binary() {
    // ROADMAP goal 25: the playground, visual regression, test
    // runner and i18n are built only with `--features extras`; the default
    // binary names the feature instead of half-working.
    let t = tempfile::tempdir().unwrap();
    let r = t.path();
    write(
        r,
        "pledge.json",
        r#"{"entry":["src/main.ts"],"outDir":"dist"}"#,
    );
    write(r, "src/main.ts", "console.log(1);\n");
    for args in [&["test"][..], &["playground"], &["test", "--visual"]] {
        let o = pledge(r, args);
        let out = text(&o);
        assert!(!o.status.success(), "{args:?}: {out}");
        assert!(out.contains("--features extras"), "{args:?}: {out}");
    }
    write(
        r,
        "pledge.json",
        r#"{"entry":["src/main.ts"],"outDir":"dist","i18n":{"enabled":true,"locales":["en"],"defaultLocale":"en"}}"#,
    );
    let o = pledge(r, &["build"]);
    let out = text(&o);
    assert!(!o.status.success(), "{out}");
    assert!(
        out.contains("i18n is not built into this pledgepack binary"),
        "{out}"
    );
}

/// ROADMAP-2 goal 148: a build without an optional feature refuses the
/// project that needs it and names the feature, instead of building
/// something different from what was asked.
#[test]
#[cfg(not(feature = "sass"))]
fn slim_build_names_the_sass_feature() {
    let t = tempfile::tempdir().unwrap();
    let r = t.path();
    write(
        r,
        "pledge.json",
        r#"{"entry":["src/main.ts"],"outDir":"dist"}"#,
    );
    write(r, "src/main.ts", "import './a.scss';\n");
    write(r, "src/a.scss", "$c: red;\nbody { color: $c; }\n");
    let o = pledge(r, &["build"]);
    let out = text(&o);
    assert!(!o.status.success(), "{out}");
    assert!(
        out.contains("Sass is not built into") && out.contains("--features sass"),
        "{out}"
    );
}

#[test]
#[cfg(not(feature = "images"))]
fn slim_build_names_the_images_feature() {
    let t = tempfile::tempdir().unwrap();
    let r = t.path();
    write(
        r,
        "pledge.json",
        r#"{"entry":["src/main.ts"],"outDir":"dist","image":{"enabled":true}}"#,
    );
    write(r, "src/main.ts", "console.log(1);\n");
    let o = pledge(r, &["build"]);
    let out = text(&o);
    assert!(!o.status.success(), "{out}");
    assert!(
        out.contains("image optimization is not built") && out.contains("--features images"),
        "{out}"
    );
}

#[test]
#[cfg(not(feature = "js-plugins"))]
fn slim_build_names_the_js_plugins_feature() {
    let t = tempfile::tempdir().unwrap();
    let r = t.path();
    write(
        r,
        "pledge.json",
        r#"{"entry":["src/main.ts"],"outDir":"dist","plugins":["plugins/p.js"]}"#,
    );
    write(r, "src/main.ts", "console.log(1);\n");
    write(r, "plugins/p.js", "export default { name: 'p' };\n");
    let o = pledge(r, &["build"]);
    let out = text(&o);
    assert!(!o.status.success(), "{out}");
    assert!(
        out.contains("JS plugins are not built") && out.contains("--features js-plugins"),
        "{out}"
    );
}

/// The remote cache only speeds builds up, so a slim build warns and
/// builds without it.
#[test]
#[cfg(not(feature = "remote-cache"))]
fn slim_build_warns_about_the_remote_cache_and_builds() {
    let t = tempfile::tempdir().unwrap();
    let r = t.path();
    write(
        r,
        "pledge.json",
        r#"{"entry":["src/main.ts"],"outDir":"dist","cache":{"remote":{"enabled":true,"backend":"http","endpoint":"https://cache.invalid","allowUnsigned":true}}}"#,
    );
    write(r, "src/main.ts", "console.log(1);\n");
    let o = pledge(r, &["build"]);
    let out = text(&o);
    assert!(o.status.success(), "{out}");
    assert!(out.contains("--features remote-cache"), "{out}");
}

/// The build telemetry dashboard was removed in 0.5.0: the command names
/// the release instead of the parser's generic "unrecognized subcommand".
#[test]
fn removed_dashboard_command_says_so() {
    let t = tempfile::tempdir().unwrap();
    let o = pledge(t.path(), &["dashboard"]);
    let out = text(&o);
    assert_eq!(o.status.code(), Some(2), "{out}");
    assert!(
        out.contains("`pledge dashboard`") && out.contains("removed in 0.5.0"),
        "{out}"
    );
}

/// Every emitted `.js` file under `dir`, concatenated.
fn all_js(dir: &Path) -> String {
    let mut out = String::new();
    let mut stack = vec![dir.to_path_buf()];
    while let Some(d) = stack.pop() {
        for e in std::fs::read_dir(&d).into_iter().flatten().flatten() {
            let p = e.path();
            if p.is_dir() {
                stack.push(p);
            } else if p.extension().is_some_and(|x| x == "js") {
                out.push_str(&std::fs::read_to_string(&p).unwrap_or_default());
            }
        }
    }
    out
}

#[test]
fn disabled_env_feature_modules_are_absent_from_the_build() {
    // ROADMAP-2 goal 130: `import.meta.env` and `process.env` reads fold to
    // their values before the minifier runs, so a feature switched off in
    // `.env` loses its branch — and its lazily imported and required
    // modules never reach the graph or the output.
    let build = |flag: &str| {
        let t = tempfile::tempdir().unwrap();
        let r = t.path();
        write(
            r,
            "pledge.json",
            r#"{"entry":["src/index.ts"],"cache":{"enabled":false},"outDir":"dist"}"#,
        );
        write(r, ".env", &format!("PLEDGE_FEATURE_BETA={flag}\n"));
        write(
            r,
            "src/index.ts",
            "if (import.meta.env.PLEDGE_FEATURE_BETA === 'true') {\n  import('./beta/panel').then((m) => m.mount());\n}\nif (import.meta.env.DEV) {\n  require('./beta/devtools');\n}\nconsole.log('APP_CORE_MARKER');\n",
        );
        write(
            r,
            "src/beta/panel.ts",
            "import { heavy } from './heavy';\nexport function mount() { console.log('BETA_PANEL_MARKER', heavy()); }\n",
        );
        write(
            r,
            "src/beta/heavy.ts",
            "export const heavy = () => 'BETA_HEAVY_MARKER';\n",
        );
        write(
            r,
            "src/beta/devtools.ts",
            "console.log('DEVTOOLS_MARKER');\n",
        );
        let o = pledge(r, &["build"]);
        assert!(o.status.success(), "{}", text(&o));
        let js = all_js(&r.join("dist"));
        (t, js)
    };
    let (_off_dir, off) = build("false");
    assert!(off.contains("APP_CORE_MARKER"), "{off}");
    for m in [
        "BETA_PANEL_MARKER",
        "BETA_HEAVY_MARKER",
        "DEVTOOLS_MARKER",
        "PLEDGE_FEATURE_BETA",
    ] {
        assert!(!off.contains(m), "{m} shipped with the feature off");
    }
    let (_on_dir, on) = build("true");
    for m in ["BETA_PANEL_MARKER", "BETA_HEAVY_MARKER"] {
        assert!(on.contains(m), "{m} missing with the feature on");
    }
    assert!(
        !on.contains("DEVTOOLS_MARKER"),
        "dev-only module shipped in production"
    );
}

/// Every emitted `.css` file under `dir`, concatenated.
fn all_css(dir: &Path) -> String {
    let mut out = String::new();
    let mut stack = vec![dir.to_path_buf()];
    while let Some(d) = stack.pop() {
        for e in std::fs::read_dir(&d).into_iter().flatten().flatten() {
            let p = e.path();
            if p.is_dir() {
                stack.push(p);
            } else if p.extension().is_some_and(|x| x == "css") {
                out.push_str(&std::fs::read_to_string(&p).unwrap_or_default());
            }
        }
    }
    out
}

#[test]
fn css_is_deduped_across_chunks_and_unused_removal_is_opt_in() {
    // ROADMAP-2 goal 129: a stylesheet reached from two lazy routes ships
    // once; a rule repeated through `@import` ships once; selectors for
    // classes no script or page names are kept by default and dropped only
    // with `css.removeUnusedSelectors`.
    let build = |extra: &str| {
        let t = tempfile::tempdir().unwrap();
        let r = t.path();
        write(
            r,
            "pledge.json",
            &format!(
                r#"{{"entry":["src/index.ts"],"cache":{{"enabled":false}},"outDir":"dist"{extra}}}"#
            ),
        );
        write(
            r,
            "src/index.ts",
            "import './base.css';\nimport('./a').then((m) => m.a());\nimport('./b').then((m) => m.b());\n",
        );
        write(
            r,
            "src/base.css",
            "@import './reset.css';\n@import './reset.css';\n.card { color: rebeccapurple }\n.ghost { color: hotpink }\n",
        );
        write(r, "src/reset.css", ".resetmark { margin: 0 }\n");
        write(r, "src/shared.css", ".sharedmark { padding: 3px }\n");
        write(
            r,
            "src/a.ts",
            "import './shared.css';\nexport function a() { document.body.className = 'card sharedmark resetmark'; }\n",
        );
        write(
            r,
            "src/b.ts",
            "import './shared.css';\nexport function b() { console.log('b'); }\n",
        );
        let o = pledge(r, &["build"]);
        assert!(o.status.success(), "{}", text(&o));
        let css = all_css(&r.join("dist"));
        (t, css)
    };
    let (_d, css) = build("");
    assert_eq!(
        css.matches(".sharedmark").count(),
        1,
        "shared stylesheet duplicated across chunks:\n{css}"
    );
    assert_eq!(
        css.matches(".resetmark").count(),
        1,
        "@import-ed rule duplicated:\n{css}"
    );
    assert!(
        css.contains(".ghost"),
        "unused-selector removal must be off by default:\n{css}"
    );
    let (_d2, pruned) = build(r#","css":{"removeUnusedSelectors":true}"#);
    assert!(!pruned.contains(".ghost"), "{pruned}");
    for keep in [".card", ".sharedmark", ".resetmark"] {
        assert!(
            pruned.contains(keep),
            "{keep} was used but removed:\n{pruned}"
        );
    }
}

/// `GET path` against a local `pledge dev`; returns (status, body).
fn dev_get(port: u16, path: &str) -> (u16, String) {
    use std::io::{Read, Write};
    let mut s = std::net::TcpStream::connect(("127.0.0.1", port)).unwrap();
    s.set_read_timeout(Some(Duration::from_secs(30))).unwrap();
    write!(
        s,
        "GET {path} HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nAccept: */*\r\nConnection: close\r\n\r\n"
    )
    .unwrap();
    let mut buf = Vec::new();
    let _ = s.read_to_end(&mut buf);
    let raw = String::from_utf8_lossy(&buf).to_string();
    let status = raw
        .split_whitespace()
        .nth(1)
        .and_then(|c| c.parse().ok())
        .unwrap_or(0);
    let body = raw
        .split_once("\r\n\r\n")
        .map(|x| x.1.to_string())
        .unwrap_or_default();
    (status, body)
}

/// Run `pledge dev` in `root` until the returned guard drops.
fn start_dev(root: &Path) -> (u16, impl Drop) {
    let port = std::net::TcpListener::bind("127.0.0.1:0")
        .unwrap()
        .local_addr()
        .unwrap()
        .port();
    let child = Command::new(env!("CARGO_BIN_EXE_pledge"))
        .arg("--root")
        .arg(root)
        .args(["dev", "--port", &port.to_string(), "--host", "127.0.0.1"])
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
    let guard = Kill(child);
    let deadline = Instant::now() + Duration::from_secs(60);
    while std::net::TcpStream::connect(("127.0.0.1", port)).is_err() {
        assert!(Instant::now() < deadline, "pledge dev did not start");
        std::thread::sleep(Duration::from_millis(100));
    }
    (port, guard)
}

#[test]
fn dev_server_restart_reuses_persistent_transforms_with_identical_output() {
    // ROADMAP-2 goal 136: a restarted `pledge dev` serves transforms from
    // the persistent cache (hits counted) with byte-identical output, and an
    // edit or a `.env` change is a miss, never a stale hit.
    let t = tempfile::tempdir().unwrap();
    let r = t.path();
    write(
        r,
        "pledge.json",
        r#"{"entry":["src/index.ts"],"cache":{"enabled":true,"dir":".cache"}}"#,
    );
    write(
        r,
        "index.html",
        "<!doctype html><script type=\"module\" src=\"/src/index.ts\"></script>\n",
    );
    write(r, ".env", "PLEDGE_GREETING=hello\n");
    write(
        r,
        "src/index.ts",
        "import { two } from './two';\nconst n: number = two();\nconsole.log(n, import.meta.env.PLEDGE_GREETING);\n",
    );
    write(
        r,
        "src/two.tsx",
        "export const two = (): number => 2;\nexport const View = () => <b>two</b>;\n",
    );
    let stats = |port| {
        let (s, b) = dev_get(port, "/__pledge_dev_cache");
        assert_eq!(s, 200, "{b}");
        let v: serde_json::Value = serde_json::from_str(&b).unwrap();
        (v["hits"].as_u64().unwrap(), v["writes"].as_u64().unwrap())
    };
    let cold = {
        let (port, _g) = start_dev(r);
        let a = dev_get(port, "/src/index.ts");
        let b = dev_get(port, "/src/two.tsx");
        assert_eq!((a.0, b.0), (200, 200), "{a:?} {b:?}");
        assert!(!a.1.contains(": number"), "served TypeScript: {}", a.1);
        assert_eq!(stats(port), (0, 2));
        (a.1, b.1)
    };
    let warm = {
        let (port, _g) = start_dev(r);
        let a = dev_get(port, "/src/index.ts");
        let b = dev_get(port, "/src/two.tsx");
        assert_eq!(stats(port), (2, 0), "restart did not reuse transforms");
        (a.1, b.1)
    };
    assert_eq!(cold, warm, "warm restart output differs from cold");

    // An edit and an env change are misses, and serve the new output.
    write(
        r,
        "src/two.tsx",
        "export const two = (): number => 22;\nexport const View = () => <b>two</b>;\n",
    );
    write(r, ".env", "PLEDGE_GREETING=bonjour\n");
    let (port, _g) = start_dev(r);
    let a = dev_get(port, "/src/index.ts");
    let b = dev_get(port, "/src/two.tsx");
    assert_eq!(
        stats(port),
        (0, 2),
        "a changed input was served from the cache"
    );
    assert!(b.1.contains("22"), "{}", b.1);
    assert!(a.1.contains("bonjour"), "{}", a.1);
}

#[test]
fn a_finished_stylesheet_is_what_builds_and_dev_use_and_a_new_one_is_noticed() {
    // `css.precompiledDir`: a framework ran the real Tailwind compiler. The
    // source never changes below, only the finished stylesheet does (a class
    // was added in some component), so every cache must look at the latter.
    let t = tempfile::tempdir().unwrap();
    let r = t.path();
    write(
        r,
        "pledge.json",
        r#"{"entry":["src/index.ts"],"outDir":"dist","css":{"precompiledDir":".finished"},"cache":{"enabled":true,"dir":".cache"}}"#,
    );
    write(
        r,
        "index.html",
        "<!doctype html><script type=\"module\" src=\"/src/index.ts\"></script>\n",
    );
    write(
        r,
        "src/index.ts",
        "import './globals.css';\nimport './plain.css';\nconsole.log(1);\n",
    );
    write(r, "src/globals.css", "@import \"tailwindcss\";\n");
    write(r, "src/plain.css", ".plain { color: green }\n");
    let finished = |class: &str| {
        write(
            r,
            ".finished/src/globals.css",
            &format!(".{class} {{ display: flex }}\n"),
        );
    };
    let build = || {
        let o = pledge(r, &["build"]);
        assert!(o.status.success(), "{}", text(&o));
        all_css(&r.join("dist"))
    };

    finished("one");
    let css = build();
    assert!(css.contains(".one") && css.contains(".plain"), "{css}");
    assert!(!css.contains("tailwindcss"), "{css}");
    finished("two");
    let css = build();
    assert!(css.contains(".two") && !css.contains(".one"), "{css}");

    let (port, _g) = start_dev(r);
    for class in ["two", "three"] {
        finished(class);
        let (status, body) = dev_get(port, "/src/globals.css");
        assert_eq!(status, 200, "{body}");
        assert!(body.contains(class), "expected .{class}: {body}");
        assert!(!body.contains("tailwindcss"), "{body}");
    }
}

/// What a terminal shows in colour is plain text in a file or a pipe, and the
/// build says what it wrote without `INFO` lines around it.
#[test]
fn build_output_is_plain_text_with_the_files_it_wrote() {
    let tmp = tempfile::tempdir().unwrap();
    let r = tmp.path();
    write(r, "pledge.json", r#"{"entry":["src/main.ts"]}"#);
    write(r, "src/main.ts", "console.log('hello');\n");
    let run = |color: Option<&str>| {
        let mut c = Command::new(env!("CARGO_BIN_EXE_pledge"));
        c.current_dir(r).arg("build").env_remove("RUST_LOG");
        c.env_remove("NO_COLOR").env_remove("FORCE_COLOR");
        if let Some(v) = color {
            c.env("FORCE_COLOR", v);
        }
        let o = c.output().unwrap();
        assert!(o.status.success());
        (
            String::from_utf8_lossy(&o.stdout).into_owned(),
            String::from_utf8_lossy(&o.stderr).into_owned(),
        )
    };
    let (out, err) = run(None);
    assert!(!out.contains('\x1b') && !err.contains('\x1b'), "{out}{err}");
    assert!(!err.contains("INFO"), "{err}");
    let line = out
        .lines()
        .find(|l| l.contains(".pledge/entry-0."))
        .unwrap_or_else(|| panic!("{out}"));
    assert!(line.contains("kB") && line.contains("gzip"), "{line}");
    assert!(run(Some("1")).0.contains("\x1b[32m"));
}

/// Mistakes on the command line are named, before any work is done.
#[test]
fn mistakes_are_named_before_the_work_starts() {
    let tmp = tempfile::tempdir().unwrap();
    let r = tmp.path();
    write(r, "pledge.json", r#"{"entry":["src/main.ts"]}"#);
    write(r, "src/main.ts", "import './button';\n");
    write(r, "src/button.ts", "console.log(1);\n");
    let run = |args: &[&str]| {
        let o = Command::new(env!("CARGO_BIN_EXE_pledge"))
            .current_dir(r)
            .args(args)
            .output()
            .unwrap();
        (
            o.status.success(),
            String::from_utf8_lossy(&o.stdout).into_owned() + &String::from_utf8_lossy(&o.stderr),
        )
    };
    let (ok, out) = run(&["--config", "nope.json", "build"]);
    assert!(
        !ok && out.contains("Config file not found: nope.json"),
        "{out}"
    );
    let (ok, out) = run(&["build", "--out-dir", "."]);
    assert!(!ok && out.contains("project root"), "{out}");
    assert!(!out.contains("building"), "{out}");
    // `why` answers with the project's own paths, and fails when it cannot.
    let (ok, out) = run(&["why", "button"]);
    assert!(ok, "{out}");
    assert!(out.lines().any(|l| l.trim() == "→ src/main.ts"), "{out}");
    assert!(out.lines().any(|l| l.trim() == "→ src/button.ts"), "{out}");
    let (ok, out) = run(&["why", "buton"]);
    assert!(!ok && out.contains("Did you mean src/button.ts?"), "{out}");
    // `verify-dist` looks where the build writes.
    assert!(run(&["build"]).0);
    let (ok, out) = run(&["verify-dist"]);
    assert!(ok, "{out}");
}

/// `clean` works on the project it is told, and never on sources or on a
/// `dist` some other tool made.
#[test]
fn clean_removes_only_what_builds_wrote() {
    let tmp = tempfile::tempdir().unwrap();
    let (here, app) = (tmp.path().join("here"), tmp.path().join("app"));
    write(&here, "dist/keep.txt", "mine");
    write(&here, ".pledge/keep.txt", "mine");
    write(
        &app,
        "pledge.json",
        r#"{"entry":["src/main.ts"],"outDir":"out"}"#,
    );
    write(&app, "src/main.ts", "console.log(1);\n");
    write(&app, "dist/keep.txt", "not a build");
    let run = |args: &[&str]| {
        let o = Command::new(env!("CARGO_BIN_EXE_pledge"))
            .current_dir(&here)
            .args(["--root", app.to_str().unwrap()])
            .args(args)
            .output()
            .unwrap();
        assert!(o.status.success(), "{}", String::from_utf8_lossy(&o.stderr));
    };
    run(&["build"]);
    assert!(app.join("out/index.html").exists());
    run(&["clean"]);
    assert!(!app.join("out").exists());
    assert!(here.join("dist/keep.txt").exists() && here.join(".pledge/keep.txt").exists());
    assert!(app.join("dist/keep.txt").exists());
    write(
        &app,
        "pledge.json",
        r#"{"entry":["src/main.ts"],"outDir":"src"}"#,
    );
    run(&["clean"]);
    assert!(app.join("src/main.ts").exists());
}

/// `optimize` is obeyed: readable CSS and JS, unused code kept, one file.
#[test]
fn optimize_switches_do_what_they_say() {
    let tmp = tempfile::tempdir().unwrap();
    let r = tmp.path();
    write(
        r,
        "src/main.ts",
        "import { used } from './lib';\nimport 'pkg';\nimport './a.css';\nused();\nimport('./lazy');\n",
    );
    write(
        r,
        "src/lib.ts",
        "/* a note */\n/** @param none */\nexport function used() { console.log('used'); }\n/*! licence */\nconsole.log(2);\nexport function unused() { console.log('UNUSED'); }\n",
    );
    write(r, "src/lazy.ts", "console.log('LAZY');\n");
    write(r, "src/a.css", "a {\n  color: red;\n}\n");
    write(
        r,
        "node_modules/pkg/package.json",
        r#"{"name":"pkg","main":"i.js"}"#,
    );
    write(r, "node_modules/pkg/i.js", "console.log('PKG');\n");
    let run = |optimize: &str| {
        write(
            r,
            "pledge.json",
            &format!(r#"{{"entry":["src/main.ts"],"optimize":{optimize}}}"#),
        );
        let o = Command::new(env!("CARGO_BIN_EXE_pledge"))
            .current_dir(r)
            .arg("build")
            .output()
            .unwrap();
        assert!(o.status.success(), "{}", String::from_utf8_lossy(&o.stderr));
        let read = |ext: &str| -> Vec<String> {
            std::fs::read_dir(r.join(".pledge"))
                .unwrap()
                .flatten()
                .filter(|e| {
                    let n = e.file_name().to_string_lossy().into_owned();
                    n.ends_with(ext) && !n.starts_with("__pp")
                })
                .map(|e| std::fs::read_to_string(e.path()).unwrap())
                .collect()
        };
        (read(".js"), read(".css").concat())
    };
    let (js, css) = run("{}");
    assert_eq!(js.len(), 3, "entry, vendor, lazy");
    assert!(!js.concat().contains("UNUSED") && css.contains("a{color:"));
    let all = js.concat();
    assert!(!all.contains("a note") && !all.contains("@param"), "{all}");
    assert!(all.contains("/*! licence */"), "{all}");
    let (js, _) = run(r#"{"treeShake":false}"#);
    assert!(js.concat().contains("UNUSED"));
    let (js, _) = run(r#"{"splitChunks":false}"#);
    assert_eq!(js.len(), 1);
    assert!(js[0].contains("PKG") && js[0].contains("LAZY"));
    let (js, css) = run(r#"{"minify":false}"#);
    assert!(js.concat().contains("function used()"), "{js:?}");
    assert!(css.contains("a {\n  color: red;\n}"), "{css}");
}

/// Budgets measure the files browsers download, not the sources.
#[test]
fn budgets_measure_the_written_files() {
    let tmp = tempfile::tempdir().unwrap();
    let r = tmp.path();
    write(
        r,
        "pledge.json",
        r#"{"entry":["src/main.ts"],"budgets":{"enabled":true,"entryBudgets":{"entry-0":4000}}}"#,
    );
    write(
        r,
        "src/main.ts",
        &format!("/* {} */\nconsole.log(1);\n", "a long comment ".repeat(600)),
    );
    let run = || {
        Command::new(env!("CARGO_BIN_EXE_pledge"))
            .current_dir(r)
            .arg("build")
            .output()
            .unwrap()
    };
    let o = run();
    assert!(o.status.success(), "{}", String::from_utf8_lossy(&o.stderr));
    write(
        r,
        "src/main.ts",
        &format!("console.log('{}');\n", "text ".repeat(1200)),
    );
    assert!(!run().status.success());
}

/// `preview --port 0` says which port it got, and serves a build made for a
/// folder of a site under that folder.
#[test]
fn preview_prints_the_port_it_listens_on() {
    use std::io::BufRead;
    let tmp = tempfile::tempdir().unwrap();
    let r = tmp.path();
    write(
        r,
        "pledge.json",
        r#"{"entry":["src/main.ts"],"base":"/shop/"}"#,
    );
    write(r, ".pledge/index.html", "<p>built</p>");
    write(r, ".pledge/entry.js", "1");
    let mut child = Command::new(env!("CARGO_BIN_EXE_pledge"))
        .current_dir(r)
        .args(["preview", "--port", "0"])
        .stdout(std::process::Stdio::piped())
        .spawn()
        .unwrap();
    let line = std::io::BufReader::new(child.stdout.take().unwrap())
        .lines()
        .map_while(Result::ok)
        .find(|l| l.contains("http://"))
        .unwrap_or_default();
    let port: u16 = line
        .rsplit(':')
        .next()
        .and_then(|p| p.trim().trim_end_matches('/').parse().ok())
        .unwrap_or(0);
    let get = |path: &str| {
        let mut s = std::net::TcpStream::connect(("127.0.0.1", port)).unwrap();
        let ask = format!("GET {path} HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n");
        std::io::Write::write_all(&mut s, ask.as_bytes()).unwrap();
        let mut answer = String::new();
        let _ = std::io::Read::read_to_string(&mut s, &mut answer);
        answer
    };
    let answers = (port != 0).then(|| [get("/shop/entry.js"), get("/shop/"), get("/entry.js")]);
    let _ = child.kill();
    let _ = child.wait();
    let answers = answers.unwrap_or_else(|| panic!("{line}"));
    assert!(answers.iter().all(|a| a.contains(" 200 ")), "{answers:?}");
}

/// A config file may be written the way people write them, and one that
/// cannot be used says which setting and why.
#[test]
fn config_files_are_read_as_people_write_them() {
    let tmp = tempfile::tempdir().unwrap();
    let r = tmp.path();
    write(r, "src/main.ts", "console.log(VERSION);\n");
    let build = |name: &str, body: &str| {
        for f in ["pledge.json", "pledge.config.ts"] {
            let _ = std::fs::remove_file(r.join(f));
        }
        write(r, name, body);
        let o = pledge(r, &["build"]);
        (o.status.success(), text(&o))
    };
    let (ok, out) = build(
        "pledge.json",
        "{\n  // the page\n  \"entry\": \"src/main.ts\",\n  \"define\": { \"VERSION\": \"1\" },\n}\n",
    );
    assert!(ok, "{out}");
    let (ok, out) = build(
        "pledge.config.ts",
        "import { defineConfig } from 'pledgepack';\nconst port = 3000 + 1;\nconst define = { VERSION: JSON.stringify('9.8') };\nexport default defineConfig({ entry: ['src/main.ts'], devServer: { port }, define });\n",
    );
    assert!(ok, "{out}");
    let js = std::fs::read_dir(r.join(".pledge"))
        .unwrap()
        .flatten()
        .find(|e| e.file_name().to_string_lossy().starts_with("entry-0."))
        .unwrap();
    assert!(std::fs::read_to_string(js.path()).unwrap().contains("9.8"));

    let (ok, out) = build("pledge.json", r#"{"devServer":{"port":99999}}"#);
    assert!(
        !ok && out.contains("`devServer.port`") && out.contains("99999"),
        "{out}"
    );
    let (ok, out) = build(
        "pledge.config.ts",
        "export default { devServer: { port: Number(process.env.PORT) } };\n",
    );
    assert!(
        !ok && out.contains("`devServer.port` is `Number(…)`"),
        "{out}"
    );
    let (ok, out) = build("pledge.config.ts", "export default {\n  entry: [,\n};\n");
    assert!(!ok && out.contains("pledge.config.ts:3"), "{out}");
}

/// `analyze` in a script prints its answer and ends.
#[test]
fn analyze_ends_when_nobody_can_open_a_page() {
    let tmp = tempfile::tempdir().unwrap();
    let r = tmp.path();
    write(r, "pledge.json", r#"{"entry":["src/main.ts"]}"#);
    write(r, "src/main.ts", "console.log(1);\n");
    let o = pledge(r, &["analyze"]);
    assert!(
        o.status.success() && text(&o).contains("  src/main.ts"),
        "{}",
        text(&o)
    );
    let o = pledge(r, &["analyze", "--out", "report.html"]);
    assert!(o.status.success(), "{}", text(&o));
    assert!(
        std::fs::read_to_string(r.join("report.html"))
            .unwrap()
            .contains("src/main.ts")
    );
}

/// Two projects can run at once: a port nobody chose moves on to the next
/// free one, a chosen one that is taken is an error that says so.
#[test]
fn dev_server_and_a_taken_port() {
    use std::io::BufRead;
    let tmp = tempfile::tempdir().unwrap();
    let r = tmp.path();
    write(r, "pledge.json", r#"{"entry":["src/main.ts"]}"#);
    write(r, "src/main.ts", "console.log(1);\n");
    // Whatever holds 3000 — this test or another program — it is taken now.
    let _holder = std::net::TcpListener::bind(("127.0.0.1", 3000));
    let mut child = Command::new(env!("CARGO_BIN_EXE_pledge"))
        .current_dir(r)
        .arg("dev")
        .env_remove("FORCE_COLOR")
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    let mut seen = String::new();
    for line in std::io::BufReader::new(child.stdout.take().unwrap())
        .lines()
        .map_while(Result::ok)
    {
        seen += &(line.clone() + "\n");
        if line.contains("http://") {
            break;
        }
    }
    let _ = child.kill();
    let _ = child.wait();
    assert!(seen.contains("Port 3000 is in use, trying 30"), "{seen}");
    assert!(seen.contains("→ http://localhost:30"), "{seen}");
    assert!(
        !seen.contains("http://localhost:3000") && !seen.contains('\x1b'),
        "{seen}"
    );

    let o = pledge(r, &["dev", "--port", "3000"]);
    assert!(!o.status.success());
    assert!(
        text(&o).contains("Port 3000 is already in use"),
        "{}",
        text(&o)
    );
}

/// The table of lazy parts is only written, and only requested, when there
/// are lazy parts.
#[test]
fn a_page_without_lazy_parts_loads_one_script() {
    let tmp = tempfile::tempdir().unwrap();
    let r = tmp.path();
    write(r, "pledge.json", r#"{"entry":["src/main.ts"]}"#);
    write(r, "src/main.ts", "console.log(1);\n");
    write(r, "src/lazy.ts", "console.log(2);\n");
    let scripts = || {
        let o = pledge(r, &["build"]);
        assert!(o.status.success(), "{}", text(&o));
        let html = std::fs::read_to_string(r.join(".pledge/index.html")).unwrap();
        html.matches("<script").count()
    };
    assert_eq!(scripts(), 1);
    assert!(!r.join(".pledge/__pp_manifest.js").exists());
    write(r, "src/main.ts", "import('./lazy');\n");
    assert_eq!(scripts(), 2);
    assert!(r.join(".pledge/__pp_manifest.js").exists());
}

/// A mistyped package name is not answered with "install it".
#[test]
fn a_mistyped_package_gets_the_name_it_resembles() {
    let tmp = tempfile::tempdir().unwrap();
    let r = tmp.path();
    write(r, "package.json", r#"{"dependencies":{"react-dom":"19"}}"#);
    write(r, "pledge.json", r#"{"entry":["src/main.ts"]}"#);
    write(r, "src/main.ts", "import 'react-domm';\nimport 'lodash';\n");
    let seen = text(&pledge(r, &["build"]));
    assert!(
        seen.contains("react-domm is not installed. Did you mean react-dom?"),
        "{seen}"
    );
    assert!(
        seen.contains("lodash is not installed: run `npm install lodash`"),
        "{seen}"
    );
}

/// Settings are read once: a change to them says so instead of doing nothing.
#[test]
fn a_changed_setting_asks_for_a_restart() {
    use std::io::BufRead;
    let tmp = tempfile::tempdir().unwrap();
    let r = tmp.path();
    write(r, "pledge.json", r#"{"entry":["src/main.ts"]}"#);
    write(r, ".env", "PLEDGE_A=1\n");
    write(r, "src/main.ts", "console.log(1);\n");
    let mut child = Command::new(env!("CARGO_BIN_EXE_pledge"))
        .current_dir(r)
        .arg("dev")
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    let (send, lines) = std::sync::mpsc::channel();
    let out = child.stdout.take().unwrap();
    std::thread::spawn(move || {
        for line in std::io::BufReader::new(out).lines().map_while(Result::ok) {
            let _ = send.send(line);
        }
    });
    let mut seen = String::new();
    let mut wait_for = |what: &str, edit: bool| {
        for i in 0..60 {
            if edit {
                write(r, ".env", &format!("PLEDGE_A={i}\n"));
            }
            while let Ok(line) = lines.recv_timeout(std::time::Duration::from_secs(1)) {
                seen += &(line.clone() + "\n");
                if line.contains(what) {
                    return true;
                }
            }
        }
        false
    };
    let ok = wait_for("http://", false) && wait_for(".env changed. Restart the dev server", true);
    let _ = child.kill();
    let _ = child.wait();
    assert!(ok, "{seen}");
}

/// The crates are not on crates.io: the advice for an optional feature has
/// to name a place that has them.
#[test]
fn advice_to_install_a_feature_can_be_followed() {
    let crates = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("..");
    let mut wrong = Vec::new();
    let mut dirs = vec![crates];
    while let Some(dir) = dirs.pop() {
        for e in std::fs::read_dir(dir).unwrap().flatten() {
            let path = e.path();
            if path.is_dir() {
                if e.file_name() != "tests" {
                    dirs.push(path);
                }
            } else if path.extension().is_some_and(|x| x == "rs") {
                let code = std::fs::read_to_string(&path).unwrap();
                if code.contains("cargo install pledgepack") {
                    wrong.push(path);
                }
            }
        }
    }
    assert!(wrong.is_empty(), "{wrong:?}");
}

/// `sourcemap: false` was an unknown setting that switched the maps on.
#[test]
fn source_maps_are_written_only_when_asked_for() {
    let tmp = tempfile::tempdir().unwrap();
    let r = tmp.path();
    write(r, "src/main.ts", "console.log(1 as number);\n");
    for (setting, maps, named) in [
        ("", false, false),
        (r#", "sourcemap": false"#, false, false),
        (r#", "sourceMaps": false"#, false, false),
        (r#", "sourcemap": true"#, true, true),
        (r#", "sourceMaps": true"#, true, true),
        (r#", "sourcemap": "hidden""#, true, false),
        (r#", "sourceMaps": "hidden""#, true, false),
    ] {
        write(
            r,
            "pledge.json",
            &format!(r#"{{"entry":["src/main.ts"]{setting}}}"#),
        );
        let o = pledge(r, &["build"]);
        assert!(o.status.success(), "{setting}: {}", text(&o));
        assert!(!text(&o).contains("Unknown config"), "{}", text(&o));
        let files: Vec<_> = std::fs::read_dir(r.join(".pledge"))
            .unwrap()
            .flatten()
            .map(|e| e.path())
            .collect();
        let ends = |e: &str| files.iter().find(|p| p.to_string_lossy().ends_with(e));
        assert_eq!(ends(".js.map").is_some(), maps, "{setting}");
        let js = std::fs::read_to_string(ends(".js").unwrap()).unwrap();
        assert_eq!(js.contains("sourceMappingURL"), named, "{setting}");
    }
}
