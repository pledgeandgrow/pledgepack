//! Semantics conformance against Node (ROADMAP-2 goals 131, 156, 157).
//!
//! Every case is a small program whose output is fixed by the language or
//! by Node: Node runs the original sources (the oracle), then the same
//! program is built by pledge — minified and mangled, and with
//! `optimize.minify: false` (neither) — and run under Node through the
//! chunk harness.
//! All three outputs must match.

#[macro_use]
#[path = "support/skip.rs"]
mod skip;

use std::path::Path;
use std::process::{Command, Output, Stdio};
use std::time::{Duration, Instant};

fn write(root: &Path, rel: &str, body: &str) {
    let p = root.join(rel);
    std::fs::create_dir_all(p.parent().unwrap()).unwrap();
    std::fs::write(p, body).unwrap();
}

fn text(o: &Output) -> String {
    format!(
        "{}{}",
        String::from_utf8_lossy(&o.stdout),
        String::from_utf8_lossy(&o.stderr)
    )
}

fn run(cmd: &mut Command, what: &str) -> Output {
    let mut child = cmd
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap_or_else(|e| panic!("spawn {what}: {e}"));
    let deadline = Instant::now() + Duration::from_secs(120);
    loop {
        if child.try_wait().unwrap().is_some() {
            return child.wait_with_output().unwrap();
        }
        if Instant::now() > deadline {
            let _ = child.kill();
            panic!("{what} hung");
        }
        std::thread::sleep(Duration::from_millis(30));
    }
}

fn node_available() -> bool {
    Command::new("node")
        .arg("--version")
        .output()
        .map(|o| o.status.success())
        .unwrap_or(false)
}

/// Loads a build like the page would: the manifest, every static chunk,
/// then the entry; lazy chunks through `import()`. Prints only what the
/// program prints.
const HARNESS: &str = r#"
import { readFileSync, readdirSync } from 'node:fs';
import { join } from 'node:path';
const dir = process.argv[2];
const html = readFileSync(join(dir, 'index.html'), 'utf8');
try { (0, eval)(readFileSync(join(dir, '__pp_manifest.js'), 'utf8')); } catch {}
if (globalThis.__pp && __pp.chunks) {
  for (const k of Object.keys(__pp.chunks)) {
    __pp.chunks[k] = [].concat(__pp.chunks[k]).map(u => './' + u.split('/').pop());
  }
}
const order = [...html.matchAll(/<script[^>]*src="([^"]+)"/g)]
  .map(m => m[1].split('/').pop())
  .filter(f => !f.startsWith('__pp_manifest'));
for (const f of order) {
  const code = readFileSync(join(dir, f), 'utf8');
  // Module chunks may use top-level await; run them as modules.
  if (/^\s*import |\bawait\b/m.test(code) && code.includes('export')) {
    await import('./' + f);
  } else {
    (0, eval)(code);
  }
}
await new Promise(r => setTimeout(r, 300));
"#;

/// The program's output when Node runs the sources directly.
fn node_reference(dir: &Path, entry: &str) -> String {
    let o = run(
        Command::new("node").arg(entry).current_dir(dir),
        "node (reference)",
    );
    assert!(o.status.success(), "reference run failed:\n{}", text(&o));
    String::from_utf8_lossy(&o.stdout).replace("\r\n", "\n")
}

/// Build `dir` and run the output under Node. `mode` is `production`
/// (minified and mangled) or `unminified` (production with
/// `optimize.minify: false`: no compression, no renaming).
fn built_output(dir: &Path, mode: &str) -> String {
    let out = dir.join(format!("dist-{mode}"));
    let _ = std::fs::remove_dir_all(&out);
    let cfg = dir.join(format!("pledge.{mode}.json"));
    let minify = !mode.ends_with("unminified");
    let keep_names = mode == "keepnames";
    // Goal 61: `hoisted` / `hoisted-unminified` turn on scope hoisting.
    let hoist = mode.starts_with("hoisted");
    std::fs::write(
        &cfg,
        format!(
            r#"{{"entry":["src/main.js"],"outDir":"dist-{mode}","optimize":{{"minify":{minify},"keepNames":{keep_names}}},"build":{{"scopeHoist":{hoist}}},"cache":{{"enabled":false}},"security":{{"sri":false}}}}"#
        ),
    )
    .unwrap();
    let b = run(
        Command::new(env!("CARGO_BIN_EXE_pledge"))
            .current_dir(dir)
            .args(["build", "--config"])
            .arg(&cfg)
            .env("NO_COLOR", "1"),
        "pledge build",
    );
    assert!(b.status.success(), "build ({mode}) failed:\n{}", text(&b));
    std::fs::write(out.join("_run.mjs"), HARNESS).unwrap();
    let o = run(
        Command::new("node")
            .arg(out.join("_run.mjs"))
            .arg(&out)
            .current_dir(&out),
        "node (built)",
    );
    assert!(
        o.status.success(),
        "built ({mode}) program failed:\n{}",
        text(&o)
    );
    String::from_utf8_lossy(&o.stdout).replace("\r\n", "\n")
}

/// Write a case: `files` relative to the project root, entry `src/main.js`.
fn case(files: &[(&str, &str)]) -> tempfile::TempDir {
    let t = tempfile::tempdir().unwrap();
    let r = t.path();
    write(
        r,
        "package.json",
        r#"{"name":"case","private":true,"type":"module"}"#,
    );
    write(
        r,
        "index.html",
        "<!doctype html><html><body><script type=\"module\" src=\"/src/main.js\"></script></body></html>\n",
    );
    for (p, body) in files {
        write(r, p, body);
    }
    t
}

/// Node output == production build output == development build output.
fn assert_conforms(name: &str, files: &[(&str, &str)]) {
    assert_conforms_in(
        name,
        files,
        &["production", "unminified", "hoisted", "hoisted-unminified"],
    );
}

/// [`assert_conforms`] in the given build modes (`production`,
/// `unminified`, or `keepnames`: production with `optimize.keepNames`).
fn assert_conforms_in(name: &str, files: &[(&str, &str)], modes: &[&str]) {
    let t = case(files);
    let want = node_reference(t.path(), "src/main.js");
    assert!(
        !want.trim().is_empty(),
        "{name}: the reference printed nothing"
    );
    for &mode in modes {
        let got = built_output(t.path(), mode);
        assert_eq!(got, want, "{name}: {mode} build differs from Node");
    }
}

// ── Goal 157: cycles and top-level await ─────────────────────────────────

#[test]
fn esm_cycles_and_top_level_await_match_node_order() {
    if !node_available() {
        skip_e2e!("node not on PATH — skipping");
        return;
    }
    // Cycle: evaluation is post-order from the entry; b sees a's binding
    // live once a has run.
    assert_conforms(
        "cycle",
        &[
            (
                "src/main.js",
                "import { a, readB } from './a.js';\nconsole.log('main', a, readB());\n",
            ),
            (
                "src/a.js",
                "import { b, readA } from './b.js';\nconsole.log('a eval', b);\nexport const a = 'A';\nexport const readB = () => b + readA();\n",
            ),
            (
                "src/b.js",
                "import { a } from './a.js';\nconsole.log('b eval');\nexport const b = 'B';\nexport function readA() { return a; }\n",
            ),
        ],
    );
    // Hoisted function declarations are callable across the cycle before
    // the other module has evaluated.
    assert_conforms(
        "cycle-hoisting",
        &[
            ("src/main.js", "import './x.js';\nconsole.log('main');\n"),
            (
                "src/x.js",
                "import { y } from './y.js';\nexport function x() { return 'x()'; }\nconsole.log('x eval', y());\n",
            ),
            (
                "src/y.js",
                "import { x } from './x.js';\nexport function y() { return 'y()'; }\nconsole.log('y eval', x());\n",
            ),
        ],
    );
    // Top-level await: a sibling that does not depend on the awaiting
    // module runs while it is suspended; the importer waits for both.
    assert_conforms(
        "tla-siblings",
        &[
            (
                "src/main.js",
                "import { v } from './slow.js';\nimport './fast.js';\nconsole.log('main', v);\n",
            ),
            (
                "src/slow.js",
                "console.log('slow start');\nawait Promise.resolve();\nconsole.log('slow end');\nexport const v = 42;\n",
            ),
            ("src/fast.js", "console.log('fast');\n"),
        ],
    );
    // A dependency of a TLA module finishes before it; the importer sees
    // the awaited value.
    assert_conforms(
        "tla-chain",
        &[
            (
                "src/main.js",
                "import { total } from './sum.js';\nconsole.log('main', total);\n",
            ),
            (
                "src/sum.js",
                "import { base } from './base.js';\nconst more = await new Promise((r) => setTimeout(() => r(2), 5));\nexport const total = base + more;\nconsole.log('sum', total);\n",
            ),
            (
                "src/base.js",
                "console.log('base');\nexport const base = 40;\n",
            ),
        ],
    );
}

// ── Goal 156: CommonJS interop ───────────────────────────────────────────

#[test]
fn commonjs_interop_matches_node() {
    if !node_available() {
        skip_e2e!("node not on PATH — skipping");
        return;
    }
    assert_conforms(
        "cjs-interop",
        &[
            (
                "src/main.js",
                r#"import fn from './fn.cjs';
import obj, { a, b } from './named.cjs';
import * as ns from './named.cjs';
import esm, * as esmNs from './esmodule.cjs';
import again from './reassigned.cjs';
console.log('fn', typeof fn, fn());
console.log('default is module.exports', obj === ns.default, a, b, ns.a);
console.log('__esModule default', typeof esm, esm.default, esm.x, esmNs.x);
console.log('reassigned', again.kind, again.n);
"#,
            ),
            (
                "src/fn.cjs",
                "module.exports = function () { return 'called'; };\n",
            ),
            ("src/named.cjs", "exports.a = 1;\nexports.b = 'two';\n"),
            (
                "src/esmodule.cjs",
                "Object.defineProperty(exports, '__esModule', { value: true });\nexports.default = 'D';\nexports.x = 'X';\n",
            ),
            (
                "src/reassigned.cjs",
                "exports.kind = 'lost';\nmodule.exports = { kind: 'replaced', n: 3 };\n",
            ),
        ],
    );
}

// ── Goal 131: mangling safety corpus ─────────────────────────────────────

/// Programs that stress what renaming can break: shadowing, closures,
/// classes and private fields, destructuring defaults, labels, `arguments`,
/// getters, computed keys, `Function.prototype.name`, `with`-free `eval`
/// avoidance, and exported names read through a namespace.
const MANGLE_CORPUS: &[(&str, &str)] = &[
    (
        "scopes",
        "let x = 'outer';\nfunction f(x) { { let x = 'block'; console.log(x); } return x; }\nconsole.log(f('param'), x);\nconst counters = [];\nfor (let i = 0; i < 3; i++) counters.push(() => i);\nconsole.log(counters.map((c) => c()).join(','));\n",
    ),
    (
        "classes",
        "class Account { #balance = 0; static count = 0; constructor(n) { this.name = n; Account.count++; }\n  deposit(v) { this.#balance += v; return this; } get balance() { return this.#balance; }\n  static #secret() { return 's'; } static reveal() { return Account.#secret(); } }\nconst a = new Account('ann').deposit(5).deposit(7);\nconsole.log(a.name, a.balance, Account.count, Account.reveal(), a instanceof Account);\n",
    ),
    (
        "destructuring",
        "const { a = 1, b: { c = 2 } = {}, ...rest } = { b: {}, d: 4, e: 5 };\nconst [p, , q = 'q', ...more] = [1, 2, undefined, 4, 5];\nfunction g({ k = 'k', ...o } = {}, ...args) { return [k, Object.keys(o).join(''), args.length, arguments.length]; }\nconsole.log(a, c, JSON.stringify(rest), p, q, more.join(), g({ z: 1 }, 2, 3).join());\n",
    ),
    (
        "labels-and-switch",
        "let out = [];\nouter: for (let i = 0; i < 3; i++) { for (let j = 0; j < 3; j++) { if (j === 1) continue outer; if (i === 2) break outer; out.push(i + ':' + j); } }\nswitch (out.length) { case 2: { const t = 'two'; out.push(t); break; } default: out.push('other'); }\nconsole.log(out.join(' '));\n",
    ),
    (
        "objects",
        "const key = 'dyn';\nconst o = { [key + 'amic']: 1, get g() { return this.v * 2; }, v: 21, method() { return this.v; }, ['quoted-key']: true };\nconst { dynamic, g } = o;\nconsole.log(dynamic, g, o.method(), o['quoted-key'], Object.keys(o).join());\n",
    ),
    (
        "closures-and-generators",
        "function* gen(n) { let i = 0; while (i < n) yield i++; return 'done'; }\nconst it = gen(3);\nconst seen = [...it];\nconst memo = (() => { const cache = new Map(); return (n) => cache.has(n) ? 'hit' : (cache.set(n, n), 'miss'); })();\nasync function later(v) { await null; return v * 2; }\nlater(21).then((v) => console.log(seen.join(), memo(1), memo(1), v));\n",
    ),
    (
        "modules",
        "import * as lib from './lib.js';\nimport { helper as h, VALUE } from './lib.js';\nconsole.log(Object.keys(lib).sort().join(), h(VALUE), lib.default());\n",
    ),
];

/// Programs that read `Function.prototype.name` / a class's `name`. They
/// behave like the sources with `optimize.keepNames` (as with esbuild's
/// `keepNames`); default mangling renames them, which is documented.
const NAME_CORPUS: &[(&str, &str)] = &[
    (
        "class-names",
        "class Account { constructor(n) { this.n = n; } }\nclass Savings extends Account {}\nconst a = new Savings('ann');\nconst registry = { [Account.name]: 1, [Savings.name]: 2 };\nconsole.log(Account.name, a.constructor.name, Object.getPrototypeOf(a.constructor).name, Object.keys(registry).join());\n",
    ),
    (
        "function-names",
        "function named() {}\nconst anon = function () {};\nconst arrow = () => {};\nconst obj = { method() {}, ['comp' + 'uted']: () => {} };\nconsole.log(named.name, anon.name, arrow.name, obj.method.name, obj.computed.name, (function inner() { return inner.name; })());\n",
    ),
];

#[test]
fn mangled_output_behaves_like_unmangled_on_the_corpus() {
    if !node_available() {
        skip_e2e!("node not on PATH — skipping");
        return;
    }
    for (name, main) in MANGLE_CORPUS {
        assert_conforms(
            name,
            &[
                ("src/main.js", main),
                (
                    "src/lib.js",
                    "export const VALUE = 20;\nexport function helper(v) { return v + 1; }\nexport default function namedDefault() { return typeof namedDefault; }\n",
                ),
            ],
        );
    }
    for (name, main) in NAME_CORPUS {
        assert_conforms_in(name, &[("src/main.js", main)], &["keepnames", "unminified"]);
    }
}

// ── Goal 164: dead-`require` pruning never drops a live dependency ───────

/// One statement of a generated CommonJS module that may require module
/// `target`.
#[derive(Debug, Clone)]
enum Req {
    Plain,
    DeadInProduction,
    LiveInProduction,
    Ternary,
    RuntimeFlag,
    TryCatch,
    Lazy,
    MentionOnly,
}

fn req_stmt(kind: &Req, target: usize) -> String {
    let spec = format!("'./m{target}.cjs'");
    match kind {
        Req::Plain => format!("require({spec});\n"),
        Req::DeadInProduction => {
            format!("if (process.env.NODE_ENV !== 'production') {{ require({spec}); }}\n")
        }
        Req::LiveInProduction => {
            format!("if (process.env.NODE_ENV === 'production') {{ require({spec}); }}\n")
        }
        Req::Ternary => format!(
            "exports.t{target} = process.env.NODE_ENV === 'production' ? require({spec}).id : 'dev';\n"
        ),
        Req::RuntimeFlag => format!("if (globalThis.__flag) {{ require({spec}); }}\n"),
        Req::TryCatch => {
            format!("try {{ require({spec}); }} catch (e) {{ console.log('missing', {spec}); }}\n")
        }
        Req::Lazy => format!("exports.lazy{target} = () => require({spec}).id;\n"),
        Req::MentionOnly => format!("exports.name{target} = {spec};\n"),
    }
}

fn arb_req() -> impl proptest::strategy::Strategy<Value = Req> {
    use proptest::prelude::*;
    prop_oneof![
        Just(Req::Plain),
        Just(Req::DeadInProduction),
        Just(Req::LiveInProduction),
        Just(Req::Ternary),
        Just(Req::RuntimeFlag),
        Just(Req::TryCatch),
        Just(Req::Lazy),
        Just(Req::MentionOnly),
    ]
}

#[test]
fn require_pruning_never_drops_a_live_dependency() {
    use proptest::prelude::*;
    if !node_available() {
        skip_e2e!("node not on PATH — skipping");
        return;
    }
    // Modules form a DAG (m_i only requires m_j with j > i). Each logs when
    // it runs; the entry calls every lazy getter. The production build must
    // print exactly what Node prints for the sources with
    // NODE_ENV=production — a pruned live require shows up as
    // "cannot find module" or a missing line.
    let cases = std::env::var("PLEDGE_PROPTEST_CASES")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(16);
    let mut runner = proptest::test_runner::TestRunner::new(ProptestConfig {
        cases,
        failure_persistence: None,
        ..ProptestConfig::default()
    });
    let graph = prop::collection::vec(prop::collection::vec((arb_req(), 1usize..6), 0..4), 2..7);
    let result = runner.run(&graph, |modules| {
        let n = modules.len();
        let mut files: Vec<(String, String)> = Vec::new();
        for (i, stmts) in modules.iter().enumerate() {
            let mut body = format!("console.log('m{i}');\nexports.id = 'id{i}';\n");
            for (kind, off) in stmts {
                let target = i + off;
                if target < n {
                    body.push_str(&req_stmt(kind, target));
                }
            }
            files.push((format!("src/m{i}.cjs"), body));
        }
        let mut main = String::from("import m0 from './m0.cjs';\n");
        main.push_str("for (const [k, v] of Object.entries(m0).sort()) console.log(k, typeof v === 'function' ? v() : v);\n");
        files.push(("src/main.js".into(), main));
        let refs: Vec<(&str, &str)> = files.iter().map(|(a, b)| (a.as_str(), b.as_str())).collect();
        let t = case(&refs);
        let want = {
            let o = run(
                Command::new("node").arg("src/main.js").current_dir(t.path()).env("NODE_ENV", "production"),
                "node (reference)",
            );
            prop_assert!(o.status.success(), "reference failed: {}", text(&o));
            String::from_utf8_lossy(&o.stdout).replace("\r\n", "\n")
        };
        let got = built_output(t.path(), "production");
        prop_assert!(!got.contains("cannot find module"), "{got}");
        prop_assert_eq!(got, want, "program: {:#?}", files);
        Ok(())
    });
    if let Err(e) = result {
        panic!("{e}");
    }
}

// ── Goal 61: scope hoisting ──────────────────────────────────────────────

/// `__pp.def(` records in a build's chunks.
fn records_in(out: &Path) -> usize {
    std::fs::read_dir(out)
        .unwrap()
        .filter_map(Result::ok)
        .filter(|e| e.path().extension().is_some_and(|x| x == "js"))
        .map(|e| {
            std::fs::read_to_string(e.path())
                .unwrap()
                .matches("__pp.def(")
                .count()
        })
        .sum()
}

#[test]
fn scope_hoisting_matches_node_and_folds_modules() {
    if !node_available() {
        skip_e2e!("node not on PATH — skipping");
        return;
    }
    let files: &[(&str, &str)] = &[
        (
            "src/main.js",
            r#"import { total, bump, count, Shape } from './math.js';
import greet, { NAME as who } from './greet.js';
import { tag } from './tags.js';
import * as ns from './ns.js';
import './side.js';
console.log('main', total([1, 2, 3]), greet(who), tag`a${1}b`);
bump(); bump();
console.log('live binding', count, new Shape(2).area(), Shape.unit().area());
const { x, y = 'dflt' } = { x: 'X' };
console.log('shorthand', JSON.stringify({ x, y, who }), ns.kind, Object.keys(ns).join());
console.log('globals', typeof document, typeof window === 'undefined');
"#,
        ),
        (
            "src/math.js",
            r#"import { sum as add } from './util.js';
export { scale } from './util.js';
const local = 'math-local';
export let count = 0;
export function bump() { count += 1; }
export const total = (xs) => xs.reduce((a, b) => add(a, b), 0);
export class Shape { constructor(s) { this.s = s; } area() { return this.s * this.s; } static unit() { return new Shape(1); } }
console.log('math eval', local);
"#,
        ),
        (
            "src/util.js",
            "console.log('util eval');\nexport function sum(a, b) { return a + b; }\nexport const scale = 2;\nconst local = 'util-local';\nexport { local as utilLocal };\n",
        ),
        (
            "src/greet.js",
            "import { scale } from './math.js';\nexport const NAME = 'world';\nexport default function (n) { return 'hello ' + n + ' x' + scale; }\nconsole.log('greet eval');\n",
        ),
        (
            "src/tags.js",
            "export const tag = (s, ...v) => s.raw.join('|') + v.join(',');\n",
        ),
        (
            "src/ns.js",
            "export const kind = 'namespace';\nexport const other = 1;\n",
        ),
        (
            "src/side.js",
            "import { shared } from './shared.js';\nconsole.log('side', shared);\n",
        ),
        (
            "src/shared.js",
            "console.log('shared eval');\nexport const shared = 'S';\n",
        ),
    ];
    assert_conforms("hoist-corpus", files);

    // The hoisted build folds most modules into the entry's record.
    let t = case(files);
    built_output(t.path(), "production");
    built_output(t.path(), "hoisted");
    let plain = records_in(&t.path().join("dist-production"));
    let hoisted = records_in(&t.path().join("dist-hoisted"));
    assert!(
        hoisted + 4 <= plain,
        "scope hoisting folded too little: {hoisted} records vs {plain}"
    );
}

#[test]
fn scope_hoisting_folds_shared_modules_in_esm_order() {
    if !node_available() {
        skip_e2e!("node not on PATH — skipping");
        return;
    }
    // Modules several members of one tree import (run once, at their first
    // import), a live binding read through two of them, a CommonJS module
    // the tree imports first (it stays a record; `hoist-limits` covers one
    // between folded bodies) and a barrel whose unused exports are dropped.
    let files: &[(&str, &str)] = &[
        (
            "src/main.js",
            r#"import legacy from './legacy.cjs';
import { a } from './a.js';
import { b, bumpB } from './b.js';
import { c } from './c.js';
import { used } from './barrel.js';
console.log('main', a, b, c, legacy.v, used());
bumpB();
import { counter } from './shared.js';
console.log('after bump', counter);
"#,
        ),
        (
            "src/a.js",
            "import { counter, label } from './shared.js';\nconsole.log('a eval', counter, label);\nexport const a = 'A' + counter;\n",
        ),
        (
            "src/b.js",
            "import { counter, bump } from './shared.js';\nimport { deep } from './deep.js';\nconsole.log('b eval', counter, deep);\nexport const b = 'B' + counter;\nexport function bumpB() { bump(); bump(); }\n",
        ),
        (
            "src/c.js",
            "import { deep } from './deep.js';\nconsole.log('c eval', deep);\nexport const c = 'C' + deep;\n",
        ),
        (
            "src/shared.js",
            "console.log('shared eval');\nexport let counter = 0;\nexport function bump() { counter += 1; }\nexport const label = 'shared';\n",
        ),
        (
            "src/deep.js",
            "console.log('deep eval');\nexport const deep = 'D';\n",
        ),
        (
            "src/legacy.cjs",
            "console.log('legacy eval');\nmodule.exports = { v: 'L' };\n",
        ),
        (
            "src/barrel.js",
            "export { used, unused } from './impl.js';\nexport { other } from './other.js';\n",
        ),
        (
            "src/impl.js",
            "export function used() { return 'used'; }\nexport function unused() { return '__UNUSED_MARKER__'; }\n",
        ),
        ("src/other.js", "export const other = '__OTHER_MARKER__';\n"),
    ];
    assert_conforms("hoist-shared", files);

    let t = case(files);
    built_output(t.path(), "production");
    built_output(t.path(), "hoisted");
    let plain = records_in(&t.path().join("dist-production"));
    let hoisted = records_in(&t.path().join("dist-hoisted"));
    assert!(
        hoisted + 4 <= plain,
        "shared modules were not folded: {hoisted} records vs {plain}"
    );
    let out = std::fs::read_dir(t.path().join("dist-hoisted"))
        .unwrap()
        .flatten()
        .filter(|e| e.path().extension().is_some_and(|x| x == "js"))
        .map(|e| std::fs::read_to_string(e.path()).unwrap())
        .collect::<String>();
    assert!(!out.contains("__UNUSED_MARKER__"), "dead export kept");
    assert!(!out.contains("__OTHER_MARKER__"), "dead module kept");
}

#[test]
fn scope_hoisting_keeps_records_where_semantics_need_them() {
    if !node_available() {
        skip_e2e!("node not on PATH — skipping");
        return;
    }
    // Shared modules, namespace imports, `export *`, dynamic import,
    // CommonJS, top-level await and evaluation order around imports that
    // cannot be folded.
    assert_conforms(
        "hoist-limits",
        &[
            (
                "src/main.js",
                r#"import { a } from './a.js';
import { b } from './b.js';
import * as star from './star.js';
import cjs from './c.cjs';
import { late } from './order.js';
console.log('main', a, b, star.s1, star.s2, cjs.v, late);
const lazy = await import('./lazy.js');
console.log('lazy', lazy.value);
"#,
            ),
            (
                "src/a.js",
                "import { common } from './common.js';\nexport const a = 'a+' + common;\n",
            ),
            (
                "src/b.js",
                "import { common } from './common.js';\nexport const b = 'b+' + common;\n",
            ),
            (
                "src/common.js",
                "console.log('common eval');\nexport const common = 'C';\n",
            ),
            (
                "src/star.js",
                "export * from './s1.js';\nexport const s2 = 's2';\n",
            ),
            ("src/s1.js", "export const s1 = 's1';\n"),
            ("src/c.cjs", "exports.v = 'cjs';\n"),
            (
                "src/order.js",
                "import './first.js';\nimport { ext } from './ext.cjs';\nconsole.log('order eval', ext);\nexport const late = 'late';\n",
            ),
            ("src/first.js", "console.log('first eval');\n"),
            (
                "src/ext.cjs",
                "console.log('ext eval');\nexports.ext = 'E';\n",
            ),
            (
                "src/lazy.js",
                "import { common } from './common.js';\nexport const value = 'lazy+' + common;\n",
            ),
        ],
    );
}
