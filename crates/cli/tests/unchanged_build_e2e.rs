//! ROADMAP-3 goal 313: a build that would change nothing is skipped, and
//! never one that would. After every change here the plain build must give
//! byte for byte what a forced one gives.

use std::collections::BTreeMap;
use std::path::Path;
use std::process::{Command, Stdio};

fn write(root: &Path, rel: &str, body: &str) {
    let p = root.join(rel);
    std::fs::create_dir_all(p.parent().unwrap()).unwrap();
    std::fs::write(p, body).unwrap();
}

/// Runs a build that must work; was it skipped?
fn build(dir: &Path, args: &[&str], env: &[(&str, &str)]) -> bool {
    let out = Command::new(env!("CARGO_BIN_EXE_pledge"))
        .current_dir(dir)
        .args(args)
        .env_remove("PLEDGE_DIST_SIGN_KEY")
        .env_remove("RUST_LOG")
        .envs(env.iter().copied())
        .stdin(Stdio::null())
        .output()
        .expect("spawn pledge");
    let text = format!(
        "{}{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(out.status.success(), "{text}");
    text.contains("Nothing changed")
}

fn files(dir: &Path) -> BTreeMap<String, Vec<u8>> {
    fn walk(root: &Path, dir: &Path, out: &mut BTreeMap<String, Vec<u8>>) {
        for e in std::fs::read_dir(dir).unwrap().flatten() {
            let p = e.path();
            if p.is_dir() {
                walk(root, &p, out);
            } else {
                let rel = p.strip_prefix(root).unwrap().to_string_lossy().into_owned();
                out.insert(rel, std::fs::read(p).unwrap());
            }
        }
    }
    let mut out = BTreeMap::new();
    walk(dir, dir, &mut out);
    out
}

struct App {
    _keep: tempfile::TempDir,
    root: std::path::PathBuf,
}

impl App {
    fn new() -> Self {
        let keep = tempfile::tempdir().unwrap();
        let root = keep.path().join("shop/web");
        let app = App { _keep: keep, root };
        app.write(
            "pledge.json",
            r#"{ "entry": ["src/main.ts"], "outDir": "dist", "define": { "__WHO__": "\"one\"" } }"#,
        );
        app.write("tsconfig.json", r#"{ "extends": "../base/tsconfig.json" }"#);
        app.write(
            "../base/tsconfig.json",
            r#"{ "compilerOptions": { "baseUrl": "../web", "paths": { "@/*": ["./src/*"] } } }"#,
        );
        app.write(
            "src/main.ts",
            "import { a } from './a';\nimport { b } from '@/b';\nimport { dep } from 'dep';\nimport 'dep/style.css';\n\
             console.log(a, b, dep, __WHO__, import.meta.env.PLEDGE_NAME);\n\
             const pages = import.meta.glob('./pages/*.ts');\nconsole.log(Object.keys(pages));\n",
        );
        app.write("src/a.ts", "export const a = 'aaa';\n");
        app.write("src/b.ts", "export const b = 'bbb';\n");
        app.write("other/b.ts", "export const b = 'other';\n");
        app.write("src/pages/home.ts", "export const page = 'home';\n");
        app.write(
            "node_modules/dep/package.json",
            r#"{"name":"dep","version":"1.0.0","module":"index.js"}"#,
        );
        app.write(
            "node_modules/dep/index.js",
            "export { dep } from './part';\n",
        );
        app.write("node_modules/dep/part.js", "export const dep = 'dep1';\n");
        app.write(
            "node_modules/dep/style.css",
            "@font-face { font-family: X; src: url(./x.woff2); }\n.x { color: red }\n",
        );
        app.write("node_modules/dep/x.woff2", &"font one ".repeat(2000));
        app
    }

    fn write(&self, rel: &str, body: &str) {
        write(&self.root, rel, body);
    }

    fn build(&self) -> bool {
        build(&self.root, &["build"], &[])
    }

    fn out(&self) -> BTreeMap<String, Vec<u8>> {
        files(&self.root.join("dist"))
    }

    /// After a change: a build is made, it is what a forced one makes, and
    /// the one after it is skipped again.
    fn changed(&self, what: &str) {
        assert!(!self.build(), "{what}: the old build was kept");
        let plain = self.out();
        assert!(!build(&self.root, &["build", "--force"], &[]));
        assert!(plain == self.out(), "{what}: differs from a forced build");
        assert!(self.build(), "{what}: not skipped after it");
        assert!(plain == self.out(), "{what}: the skipped build differs");
    }
}

#[test]
fn a_build_that_would_change_nothing_is_skipped() {
    let app = App::new();
    assert!(!app.build(), "there is nothing to compare with");
    let first = app.out();
    assert!(app.build());
    assert!(first == app.out());

    // Saved again without a change.
    app.write("src/a.ts", "export const a = 'aaa';\n");
    assert!(app.build());
    // Asked for.
    assert!(!build(&app.root, &["build", "--force"], &[]));
    assert!(first == app.out());
    // Another folder is another build, and does not disturb this one.
    assert!(!build(&app.root, &["build", "--out-dir", "dist2"], &[]));
}

#[test]
fn every_change_of_the_project_is_built() {
    let app = App::new();
    app.build();

    app.write("src/a.ts", "export const a = 'AAA';\n");
    app.changed("a module");

    // Same length and the same time of change.
    let file = app.root.join("src/a.ts");
    let time = std::fs::metadata(&file).unwrap().modified().unwrap();
    app.write("src/a.ts", "export const a = 'zzz';\n");
    let open = std::fs::File::options().write(true).open(&file).unwrap();
    open.set_modified(time).unwrap();
    drop(open);
    app.changed("a module whose time was set back");
    assert!(
        app.out()
            .values()
            .any(|f| { String::from_utf8_lossy(f).contains("zzz") })
    );

    app.write("src/a.tsx", "export const a = 'from tsx';\n");
    app.changed("a new file that an import now means");

    app.write("src/pages/about.ts", "export const page = 'about';\n");
    app.changed("a new file of a glob");
    std::fs::remove_file(app.root.join("src/pages/home.ts")).unwrap();
    app.changed("a deleted file of a glob");

    app.write(
        "../base/tsconfig.json",
        r#"{ "compilerOptions": { "baseUrl": "../web", "paths": { "@/*": ["./other/*"] } } }"#,
    );
    app.changed("a tsconfig outside the project");

    app.write(
        "index.html",
        "<!doctype html><title>Hi</title><script type=module src=/src/main.ts></script>",
    );
    app.changed("a page");
    app.write("public/robots.txt", "User-agent: *\n");
    app.changed("a public file");
}

#[test]
fn every_change_of_packages_and_settings_is_built() {
    let app = App::new();
    app.build();

    app.write("node_modules/dep/part.js", "export const dep = 'dep2';\n");
    app.changed("a bundled file of a package");
    app.write("node_modules/dep/x.woff2", &"font two ".repeat(2000));
    app.changed("a font of a package");
    app.write(
        "node_modules/dep/part.ts",
        "export const dep: string = 'ts';\n",
    );
    app.changed("a new file in a package");
    app.write(
        "node_modules/dep/package.json",
        r#"{"name":"dep","version":"1.0.1","module":"other.js"}"#,
    );
    app.write("node_modules/dep/other.js", "export const dep = 'other';\n");
    app.changed("what a package's main file is");

    app.write(".env", "PLEDGE_NAME=ann\n");
    app.changed("a new .env");
    app.write(
        "pledge.json",
        r#"{ "entry": ["src/main.ts"], "outDir": "dist", "define": { "__WHO__": "\"two\"" } }"#,
    );
    app.changed("the config");

    // The environment, also a variable only an expansion names.
    let named = |name| build(&app.root, &["build"], &[("PLEDGE_NAME", name)]);
    assert!(!named("bob") && named("bob") && !named("eve"));
    app.write(".env", "PLEDGE_NAME=${SHOP_OWNER}\n");
    let owner = |name| build(&app.root, &["build"], &[("SHOP_OWNER", name)]);
    assert!(!owner("bob") && owner("bob") && !owner("eve"));
    // And flags.
    assert!(!build(&app.root, &["build", "--env", "staging"], &[]));
}

#[test]
fn an_output_that_is_not_what_was_written_is_built_again() {
    let app = App::new();
    app.build();
    let good = app.out();
    let script = good.keys().find(|f| f.ends_with(".js")).unwrap().clone();

    app.write(&format!("dist/{script}"), "alert('not ours')");
    app.changed("a script that was replaced");
    std::fs::remove_file(app.root.join("dist").join(&script)).unwrap();
    app.changed("a script that was deleted");
    app.write("dist/extra.js", "alert('not ours')");
    assert!(app.build(), "a file that was added");
    assert!(good == app.out());

    // The record is signed: neither damaged nor rewritten ones count.
    let records = app.root.join("node_modules/.pledge-cache/unchanged");
    let record = std::fs::read_dir(&records).unwrap().flatten().next();
    let record = record.expect("a record").path();
    let mut bytes = std::fs::read(&record).unwrap();
    *bytes.last_mut().unwrap() ^= 1;
    std::fs::write(&record, bytes).unwrap();
    app.changed("a damaged record");
    std::fs::write(&record, "{}").unwrap();
    app.changed("a record without a signature");
}

#[test]
fn a_build_with_a_warning_is_never_skipped() {
    let app = App::new();
    app.write(
        "pledge.json",
        r#"{ "entry": ["src/main.ts"], "outDir": "dist", "envPrefix": ["P"] }"#,
    );
    assert!(!app.build());
    assert!(!app.build(), "the warning would not be seen again");
}

#[test]
fn a_file_saved_while_the_build_runs_is_built_the_next_time() {
    use std::sync::atomic::{AtomicBool, Ordering};
    let app = App::new();
    for i in 0..150 {
        app.write(
            &format!("src/pages/p{i}.ts"),
            &format!("export const page = {i};\n"),
        );
    }
    app.build();
    let done = AtomicBool::new(false);
    std::thread::scope(|s| {
        s.spawn(|| {
            let mut n = 0u32;
            while !done.load(Ordering::Relaxed) {
                n += 1;
                app.write(
                    "src/a.ts",
                    &format!("export const a = 'n{:04}';\n", n % 10_000),
                );
                std::thread::sleep(std::time::Duration::from_millis(3));
            }
        });
        for _ in 0..3 {
            app.build();
        }
        done.store(true, Ordering::Relaxed);
    });
    app.build();
    let plain = app.out();
    build(&app.root, &["build", "--force"], &[]);
    assert!(plain == app.out());
}
