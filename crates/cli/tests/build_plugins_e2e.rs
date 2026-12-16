//! End-to-end: `pledge build` driving a real JS plugin's per-module hooks
//! (resolveId / load / transform / renderChunk / transformIndexHtml), run as
//! a subprocess with `--root` pointing at a project that is NOT the working
//! directory (which also covers the `--root` output-anchoring fix).

// Needs a binary built with JS plugins (`--features js-plugins`): the
// default binary refuses JS plugins since 0.5.0.
#![cfg(feature = "js-plugins")]

use std::path::{Path, PathBuf};
use std::process::{Command, Output};

fn write(root: &Path, rel: &str, body: &str) {
    let p = root.join(rel);
    std::fs::create_dir_all(p.parent().unwrap()).unwrap();
    std::fs::write(p, body).unwrap();
}

fn project(plugin_src: &str, index_src: &str) -> tempfile::TempDir {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    write(
        root,
        "pledge.json",
        r#"{
            "entry": ["src/index.ts"],
            "outDir": "dist",
            "plugins": ["plugins/e2e-plugin.js"],
            "pluginSecurity": { "requireSigned": false },
            "cache": { "enabled": false },
            "sourceMaps": false
        }"#,
    );
    write(root, "plugins/e2e-plugin.js", plugin_src);
    write(root, "src/index.ts", index_src);
    tmp
}

/// Run `pledge --root <root> build` from a *different* working directory.
fn pledge_build(root: &Path) -> (Output, tempfile::TempDir) {
    let cwd = tempfile::tempdir().unwrap();
    let out = Command::new(env!("CARGO_BIN_EXE_pledge"))
        .current_dir(cwd.path())
        .arg("--root")
        .arg(root)
        .arg("build")
        .output()
        .expect("failed to run pledge");
    (out, cwd)
}

fn find_js(dist: &Path) -> Vec<PathBuf> {
    std::fs::read_dir(dist)
        .unwrap()
        .flatten()
        .map(|e| e.path())
        .filter(|p| p.extension().is_some_and(|e| e == "js"))
        // __pp_manifest.js is runtime plumbing written directly by the
        // emitter — not a renderChunk chunk, so plugin hooks don't apply.
        .filter(|p| p.file_name().is_some_and(|n| n != "__pp_manifest.js"))
        .collect()
}

const PLUGIN: &str = r#"
export default {
  name: 'e2e-plugin',
  resolveId(source, importer) {
    if (source === 'virtual:version') return 'virtual:version';
    if (source === 'https-cdn') return { id: 'https-cdn', external: true };
    return null;
  },
  load(id) {
    if (id === 'virtual:version') return "export const version = '1.2.3';";
    return null;
  },
  transform(code, id) {
    if (id.endsWith('index.ts')) return code.replace('__BUILD__', '"plugin-transformed"');
    return null;
  },
  renderChunk(code, filename, type) {
    return '/* rendered-by-plugin ' + filename + ' ' + type + ' */\n' + code;
  },
  transformIndexHtml(html) {
    return [{ tag: 'meta', attrs: { name: 'plugin-meta', content: 'yes' }, injectTo: 'head' }];
  },
};
"#;

#[test]
fn js_plugin_hooks_shape_the_production_build() {
    let tmp = project(
        PLUGIN,
        "import { version } from 'virtual:version';\nimport 'https-cdn';\nexport const build = __BUILD__;\nconsole.log(version, build);\n",
    );
    let (out, _cwd) = pledge_build(tmp.path());
    assert!(
        out.status.success(),
        "build failed:\nstdout: {}\nstderr: {}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );

    // `--root` was honoured: output landed under the project, not the cwd.
    let dist = tmp.path().join("dist");
    assert!(dist.join("index.html").exists(), "dist not under --root");

    let js = find_js(&dist);
    assert!(!js.is_empty(), "no chunk emitted");
    let all: String = js
        .iter()
        .map(|p| std::fs::read_to_string(p).unwrap())
        .collect::<Vec<_>>()
        .join("\n");
    // resolveId + load: the virtual module's code is in the bundle.
    assert!(all.contains("1.2.3"), "virtual module missing:\n{all}");
    // transform: source rewritten before compilation.
    assert!(
        all.contains("plugin-transformed"),
        "transform not applied:\n{all}"
    );
    // renderChunk: every chunk got the banner, with real filename + type.
    for p in &js {
        let c = std::fs::read_to_string(p).unwrap();
        assert!(
            c.starts_with("/* rendered-by-plugin "),
            "{}: {c}",
            p.display()
        );
    }
    assert!(
        all.contains(" entry */"),
        "entry chunk type not passed:\n{all}"
    );

    // transformIndexHtml: tag injected, and the HTML still references the
    // hashed chunk (hash computed after renderChunk).
    let html = std::fs::read_to_string(dist.join("index.html")).unwrap();
    assert!(
        html.contains(r#"name="plugin-meta""#) && html.contains(r#"content="yes""#),
        "{html}"
    );
    let entry_name = js
        .iter()
        .map(|p| p.file_name().unwrap().to_string_lossy().to_string())
        .find(|n| html.contains(n.as_str()))
        .expect("html references no emitted chunk");
    assert!(entry_name.ends_with(".js"));
}

#[test]
fn plugin_error_aborts_the_build_with_plugin_name_and_file() {
    let tmp = project(
        "export default { name: 'explosive-plugin', transform(code, id) { throw new Error('kaboom in ' + id); } };",
        "export const x = 1;\n",
    );
    let (out, _cwd) = pledge_build(tmp.path());
    assert!(
        !out.status.success(),
        "build must fail when a plugin throws"
    );
    let stderr = String::from_utf8_lossy(&out.stderr);
    let stdout = String::from_utf8_lossy(&out.stdout);
    let all = format!("{stdout}\n{stderr}");
    assert!(all.contains("explosive-plugin"), "{all}");
    assert!(all.contains("kaboom"), "{all}");
    assert!(all.contains("index.ts"), "{all}");
}

/// A pre plugin that must see TypeScript and a post plugin that must see
/// compiled JavaScript (ROADMAP goal 68). Each throws when it sees the wrong
/// stage, so a wrong order fails the build or the dev request.
const PRE_PLUGIN: &str = r#"
export default {
  name: 'pre-plugin',
  resolveId(source) { return source === 'virtual:version' ? 'virtual:version' : null; },
  load(id) { return id === 'virtual:version' ? "export const version = '1.2.3';" : null; },
  transform(code, id) {
    if (!id.endsWith('index.ts')) return null;
    if (!code.includes(': number')) throw new Error('pre plugin saw compiled code');
    return code.replace('__BUILD__', '"plugin-transformed"');
  },
};
"#;

const POST_PLUGIN: &str = r#"
export default {
  name: 'post-plugin',
  enforce: 'post',
  transform(code, id) {
    if (!id.endsWith('index.ts')) return null;
    if (code.includes(': number')) throw new Error('post plugin saw TypeScript');
    return code.replace('__POST__', '"post-ran"');
  },
};
"#;

const TWO_PLUGIN_INDEX: &str = "import { version } from 'virtual:version';\nconst n: number = 2;\nconsole.log(version, __BUILD__, __POST__, n);\n";

fn two_plugin_project() -> tempfile::TempDir {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    write(
        root,
        "pledge.json",
        r#"{
            "entry": ["src/index.ts"],
            "outDir": "dist",
            "plugins": ["plugins/pre.js", "plugins/post.js"],
            "pluginSecurity": { "requireSigned": false },
            "cache": { "enabled": false },
            "sourceMaps": false
        }"#,
    );
    write(root, "plugins/pre.js", PRE_PLUGIN);
    write(root, "plugins/post.js", POST_PLUGIN);
    write(root, "src/index.ts", TWO_PLUGIN_INDEX);
    write(
        root,
        "index.html",
        "<!doctype html><html><head></head><body><script type=\"module\" src=\"/src/index.ts\"></script></body></html>\n",
    );
    tmp
}

#[test]
fn enforce_post_transform_runs_after_the_builtin_transform() {
    let tmp = two_plugin_project();
    let (out, _cwd) = pledge_build(tmp.path());
    assert!(
        out.status.success(),
        "build failed:\n{}{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    let all: String = find_js(&tmp.path().join("dist"))
        .iter()
        .map(|p| std::fs::read_to_string(p).unwrap())
        .collect();
    assert!(all.contains("plugin-transformed"), "{all}");
    assert!(all.contains("post-ran"), "{all}");
    assert!(all.contains("1.2.3"), "{all}");
}

/// HTTP GET over a raw socket (no client dependency).
fn http_get(port: u16, path: &str) -> (u16, String) {
    use std::io::{Read, Write};
    let mut s = std::net::TcpStream::connect(("127.0.0.1", port)).unwrap();
    s.set_read_timeout(Some(std::time::Duration::from_secs(30)))
        .unwrap();
    write!(
        s,
        "GET {path} HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nConnection: close\r\n\r\n"
    )
    .unwrap();
    let mut buf = Vec::new();
    let _ = s.read_to_end(&mut buf);
    let text = String::from_utf8_lossy(&buf).into_owned();
    let status = text
        .split_whitespace()
        .nth(1)
        .and_then(|c| c.parse().ok())
        .unwrap_or(0);
    (status, text)
}

#[test]
fn js_plugin_hooks_run_per_module_in_pledge_dev() {
    // ROADMAP goals 67 / 135: the same real JS plugins drive `pledge dev`:
    // resolveId + load serve the virtual module, the pre transform runs on
    // the source and the post transform on the compiled module.
    let tmp = two_plugin_project();
    let port = std::net::TcpListener::bind("127.0.0.1:0")
        .unwrap()
        .local_addr()
        .unwrap()
        .port();
    let mut child = Command::new(env!("CARGO_BIN_EXE_pledge"))
        .arg("--root")
        .arg(tmp.path())
        .args(["dev", "--port", &port.to_string(), "--host", "127.0.0.1"])
        .env("NO_COLOR", "1")
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .spawn()
        .expect("spawn pledge dev");
    struct Kill<'a>(&'a mut std::process::Child);
    impl Drop for Kill<'_> {
        fn drop(&mut self) {
            let _ = self.0.kill();
            let _ = self.0.wait();
        }
    }
    let _guard = Kill(&mut child);
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(60);
    while std::net::TcpStream::connect(("127.0.0.1", port)).is_err() {
        assert!(
            std::time::Instant::now() < deadline,
            "pledge dev did not start"
        );
        std::thread::sleep(std::time::Duration::from_millis(100));
    }

    // The port accepts before the first request is always answered (seen
    // once on a macOS runner): retry while there is no response at all.
    let (status, body) = loop {
        let (status, body) = http_get(port, "/src/index.ts");
        if status != 0 || std::time::Instant::now() >= deadline {
            break (status, body);
        }
        std::thread::sleep(std::time::Duration::from_millis(250));
    };
    assert_eq!(status, 200, "{body}");
    assert!(
        body.contains("plugin-transformed"),
        "pre transform missing:\n{body}"
    );
    assert!(body.contains("post-ran"), "post transform missing:\n{body}");
    assert!(!body.contains(": number"), "served TypeScript:\n{body}");

    let (status, body) = http_get(port, "/@id/virtual:version");
    assert_eq!(status, 200, "{body}");
    assert!(body.contains("1.2.3"), "virtual module missing:\n{body}");
}
