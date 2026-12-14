//! ROADMAP-2 goal 193: `--json` for every command, validated against the
//! schemas in `docs/cli-json/`.
//!
//! The validator below covers the JSON Schema keywords those files use
//! (`type`, `properties`, `required`, `additionalProperties`, `items`,
//! `enum`, `const`, `oneOf`, `minimum`); a schema using any other keyword
//! fails the test, so the files cannot drift past what is checked.

use serde_json::Value;
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};

fn schema_dir() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../../docs/cli-json")
}

fn schema(name: &str) -> Value {
    let p = schema_dir().join(format!("{}.schema.json", name.replace(' ', "-")));
    let t = std::fs::read_to_string(&p).unwrap_or_else(|e| panic!("{}: {e}", p.display()));
    serde_json::from_str(&t).unwrap()
}

const KNOWN: &[&str] = &[
    "$schema",
    "$id",
    "title",
    "description",
    "type",
    "properties",
    "required",
    "additionalProperties",
    "items",
    "enum",
    "const",
    "oneOf",
    "minimum",
];

fn type_ok(t: &str, v: &Value) -> bool {
    match t {
        "object" => v.is_object(),
        "array" => v.is_array(),
        "string" => v.is_string(),
        "boolean" => v.is_boolean(),
        "null" => v.is_null(),
        "integer" => v.is_i64() || v.is_u64(),
        "number" => v.is_number(),
        other => panic!("unknown type {other}"),
    }
}

/// Errors of `v` against `s`, with JSON-pointer-ish paths.
fn validate(s: &Value, v: &Value, path: &str, errs: &mut Vec<String>) {
    let Some(obj) = s.as_object() else {
        if s == &Value::Bool(false) {
            errs.push(format!("{path}: not allowed"));
        }
        return;
    };
    for k in obj.keys() {
        assert!(
            KNOWN.contains(&k.as_str()),
            "schema keyword {k} is not checked"
        );
    }
    if let Some(t) = obj.get("type") {
        let ok = match t {
            Value::String(t) => type_ok(t, v),
            Value::Array(ts) => ts.iter().any(|t| type_ok(t.as_str().unwrap(), v)),
            _ => panic!("bad type"),
        };
        if !ok {
            errs.push(format!("{path}: expected type {t}, got {v}"));
            return;
        }
    }
    if let Some(c) = obj.get("const")
        && c != v
    {
        errs.push(format!("{path}: expected {c}, got {v}"));
    }
    if let Some(Value::Array(e)) = obj.get("enum")
        && !e.contains(v)
    {
        errs.push(format!("{path}: {v} not in {e:?}"));
    }
    if let Some(m) = obj.get("minimum").and_then(|m| m.as_f64())
        && v.as_f64().is_some_and(|x| x < m)
    {
        errs.push(format!("{path}: {v} < {m}"));
    }
    if let Some(Value::Array(alts)) = obj.get("oneOf") {
        let matching = alts
            .iter()
            .filter(|a| {
                let mut e = Vec::new();
                validate(a, v, path, &mut e);
                e.is_empty()
            })
            .count();
        if matching != 1 {
            errs.push(format!("{path}: {matching} oneOf alternatives match"));
        }
    }
    if let (Some(items), Some(arr)) = (obj.get("items"), v.as_array()) {
        for (i, x) in arr.iter().enumerate() {
            validate(items, x, &format!("{path}/{i}"), errs);
        }
    }
    if let Some(o) = v.as_object() {
        if let Some(Value::Array(req)) = obj.get("required") {
            for r in req {
                if !o.contains_key(r.as_str().unwrap()) {
                    errs.push(format!("{path}: missing {r}"));
                }
            }
        }
        let props = obj.get("properties").and_then(|p| p.as_object());
        for (k, x) in o {
            match props.and_then(|p| p.get(k)) {
                Some(ps) => validate(ps, x, &format!("{path}/{k}"), errs),
                None => match obj.get("additionalProperties") {
                    Some(Value::Bool(false)) => errs.push(format!("{path}: unexpected {k}")),
                    Some(extra @ Value::Object(_)) => {
                        validate(extra, x, &format!("{path}/{k}"), errs)
                    }
                    _ => {}
                },
            }
        }
    }
}

fn pledge(dir: &Path, args: &[&str]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_pledge"))
        .current_dir(dir)
        .args(args)
        .env_remove("PLEDGE_DIST_SIGN_KEY")
        .env("NO_COLOR", "1")
        .env("RUST_LOG", "warn")
        .env("PLEDGE_OFFLINE", "1")
        .stdin(Stdio::null())
        .output()
        .expect("spawn pledge")
}

/// Run `args` with `--json`, check stdout is exactly one envelope that
/// validates (and its `data` against the command's schema when ok), and
/// return it.
fn run_json(dir: &Path, args: &[&str], command: &str, expect_ok: bool) -> Value {
    let mut all = vec!["--json"];
    all.extend_from_slice(args);
    let out = pledge(dir, &all);
    let stdout = String::from_utf8_lossy(&out.stdout);
    let stderr = String::from_utf8_lossy(&out.stderr);
    let doc: Value = serde_json::from_str(&stdout).unwrap_or_else(|e| {
        panic!("{args:?}: stdout is not one JSON document ({e}):\n{stdout}\n--- stderr\n{stderr}")
    });
    let mut errs = Vec::new();
    validate(&schema("envelope"), &doc, "", &mut errs);
    assert!(errs.is_empty(), "{args:?} envelope: {errs:?}\n{doc:#}");
    assert_eq!(doc["command"], command, "{doc:#}");
    assert_eq!(
        doc["exit_code"].as_i64(),
        Some(out.status.code().unwrap_or(-1) as i64),
        "{args:?}: exit code"
    );
    assert_eq!(
        doc["ok"], expect_ok,
        "{args:?}: {doc:#}\n--- stderr\n{stderr}"
    );
    if expect_ok {
        let mut errs = Vec::new();
        validate(&schema(command), &doc["data"], "data", &mut errs);
        assert!(errs.is_empty(), "{args:?} data: {errs:?}\n{doc:#}");
    }
    doc
}

fn write(root: &Path, rel: &str, body: &str) {
    let p = root.join(rel);
    std::fs::create_dir_all(p.parent().unwrap()).unwrap();
    std::fs::write(p, body).unwrap();
}

fn v3_app(dir: &Path) {
    write(
        dir,
        "app/orders/page.tsx",
        "import { fmt } from '../../lib/fmt';\nexport default function Orders() { return 'orders:' + fmt(1); }\n",
    );
    write(
        dir,
        "app/api/orders/route.ts",
        "export function GET() { return new Response('[]'); }\n",
    );
    write(
        dir,
        "lib/fmt.ts",
        "export const fmt = (n: number) => 'n=' + n;\n",
    );
    write(
        dir,
        ".pledge/gen/client/routes/orders.tsx",
        "import Orders from '../../../../app/orders/page';\n(globalThis as any).__x = Orders();\n",
    );
    write(
        dir,
        ".pledge/build-policy.json",
        r#"{
  "schema_version": 2,
  "mode": "strict",
  "framework": "pledgestack",
  "entries": [
    { "id": "route:/orders", "kind": "route", "file": ".pledge/gen/client/routes/orders.tsx", "routes": ["/orders"] }
  ],
  "server": { "entries": [
    { "id": "server:route:/orders", "file": "app/orders/page.tsx" },
    { "id": "server:api:/api/orders", "file": "app/api/orders/route.ts" }
  ] },
  "sri": "sha384",
  "reproducible": true
}"#,
    );
}

/// Every command, on its success path where it can run offline in a temp
/// directory, and on its error path (a missing `--root`) everywhere.
#[test]
fn cli_json_output_validates_against_the_documented_schemas() {
    let t = tempfile::tempdir().unwrap();
    let dir = t.path();
    write(dir, "package.json", r#"{"name":"app","version":"1.0.0"}"#);
    write(
        dir,
        "src/index.ts",
        "export const x = 1;\nconsole.log(x);\n",
    );
    write(dir, "pledge.json", r#"{"entry":["src/index.ts"]}"#);

    // ── success paths ─────────────────────────────────────────────
    let b = run_json(dir, &["build"], "build", true);
    assert!(b["data"]["modules"].as_u64().unwrap() >= 1, "{b:#}");
    assert!(b["data"]["manifest_schema_version"].is_null());
    let dist = b["data"]["out_dir"].as_str().unwrap().to_string();
    let dist = dist.as_str();
    run_json(dir, &["config"], "config", true);
    let d = run_json(dir, &["doctor"], "doctor", true);
    assert!(!d["data"]["checks"].as_array().unwrap().is_empty());
    run_json(dir, &["cache", "stats"], "cache stats", true);
    run_json(dir, &["generate-env-types"], "generate-env-types", true);
    let c = run_json(dir, &["completions", "bash"], "completions", true);
    assert!(c["data"]["script"].as_str().unwrap().contains("pledgepack"));
    let m = run_json(dir, &["manpages", "--output", "man"], "manpages", true);
    assert!(!m["data"]["files"].as_array().unwrap().is_empty());
    let s = run_json(dir, &["schema"], "schema", true);
    assert!(s["data"]["schema"].is_object());
    run_json(dir, &["schema", "--output", "schema.json"], "schema", true);
    run_json(dir, &["verify-dist", dist], "verify-dist", true);
    let same = run_json(
        dir,
        &["verify-dist", dist, "--against", dist],
        "verify-dist",
        true,
    );
    assert_eq!(same["data"]["identical"], true);
    run_json(dir, &["env", "example"], "env example", true);
    run_json(dir, &["env", "audit"], "env audit", true);
    run_json(dir, &["plugin", "list"], "plugin list", true);
    run_json(dir, &["cache", "clear"], "cache clear", true);
    run_json(dir, &["clean"], "clean", true);

    // A failing command keeps stdout to the envelope and names the error.
    write(dir, "other/a.txt", "different");
    write(dir, "dist2/a.txt", "x");
    let diff = run_json(
        dir,
        &["verify-dist", "dist2", "--against", "other"],
        "verify-dist",
        false,
    );
    assert_eq!(diff["exit_code"], 1);
    assert_eq!(diff["data"]["identical"], false);

    // CONTRACT-V3 build: manifest v3, server report (goal 122), explain,
    // analyze --manifest, and a policy failure (exit 3, kind "policy").
    let v = tempfile::tempdir().unwrap();
    let vdir = v.path();
    v3_app(vdir);
    let policy = ["--policy", ".pledge/build-policy.json"];
    let mut args: Vec<&str> = policy.to_vec();
    args.extend(["build", "--out-dir", ".pledge"]);
    let b = run_json(vdir, &args, "build", true);
    assert_eq!(b["data"]["manifest_schema_version"], 3);
    let server = &b["data"]["server"]["entries"];
    for id in ["server:route:/orders", "server:api:/api/orders"] {
        assert!(server[id]["bytes"].as_u64().unwrap() > 0, "{b:#}");
    }
    let mut args: Vec<&str> = policy.to_vec();
    args.extend(["explain", "lib/fmt.ts"]);
    let x = run_json(vdir, &args, "explain", true);
    assert_eq!(x["data"]["module"], "lib/fmt.ts");
    let a = run_json(
        vdir,
        &["analyze", "--manifest", ".pledge/__pledge_ps_manifest.json"],
        "analyze",
        true,
    );
    assert!(a["data"]["totals"]["raw"].as_u64().unwrap() > 0);
    // PP-ENT-001: a policy entry whose file is gone.
    std::fs::remove_file(vdir.join(".pledge/gen/client/routes/orders.tsx")).unwrap();
    let mut args: Vec<&str> = policy.to_vec();
    args.extend(["build", "--out-dir", ".pledge"]);
    let p = run_json(vdir, &args, "build", false);
    assert_eq!(p["exit_code"], 3, "{p:#}");
    assert_eq!(p["error"]["kind"], "policy");
    assert!(!p["error"]["diagnostics"].as_array().unwrap().is_empty());

    // ── error path of every command ───────────────────────────────
    let missing = dir.join("no-such-root");
    let missing = missing.to_str().unwrap();
    let cases: &[(&str, &[&str])] = &[
        ("dev", &["dev"]),
        ("build", &["build"]),
        ("preview", &["preview"]),
        ("serve", &["serve"]),
        ("create", &["create", "vanilla", "x"]),
        ("init", &["init"]),
        ("doctor", &["doctor"]),
        ("migrate", &["migrate"]),
        ("config", &["config"]),
        ("analyze", &["analyze"]),
        ("test", &["test"]),
        ("cache clear", &["cache", "clear"]),
        ("cache stats", &["cache", "stats"]),
        ("cache rotate-key", &["cache", "rotate-key"]),
        ("bench", &["bench"]),
        ("dashboard", &["dashboard"]),
        ("generate-env-types", &["generate-env-types"]),
        ("completions", &["completions", "bash"]),
        ("manpages", &["manpages"]),
        ("schema", &["schema"]),
        ("playground", &["playground"]),
        ("plugin search", &["plugin", "search"]),
        ("plugin install", &["plugin", "install", "x"]),
        ("plugin list", &["plugin", "list"]),
        ("plugin lock", &["plugin", "lock"]),
        ("plugin create", &["plugin", "create", "x"]),
        ("plugin docs", &["plugin", "docs", "x.js"]),
        (
            "plugin sign",
            &["plugin", "sign", "x.js", "--identity", "me"],
        ),
        ("plugin keygen", &["plugin", "keygen"]),
        ("plugin revoke", &["plugin", "revoke", "--public-key", "00"]),
        ("why", &["why", "x"]),
        ("clean", &["clean"]),
        ("update", &["update"]),
        ("explain", &["explain", "x.ts"]),
        ("verify-dist", &["verify-dist"]),
        ("env audit", &["env", "audit"]),
        ("env example", &["env", "example"]),
        ("hooks install", &["hooks", "install"]),
        ("hooks run", &["hooks", "run"]),
    ];
    let mut seen = std::collections::BTreeSet::new();
    for (command, args) in cases {
        let mut all = vec!["--root", missing];
        all.extend_from_slice(args);
        let doc = run_json(dir, &all, command, false);
        assert_eq!(doc["error"]["kind"], "error", "{doc:#}");
        assert!(doc["data"].is_null());
        seen.insert(*command);
    }
    // Every command the envelope schema names was run.
    let envelope = schema("envelope");
    let names: std::collections::BTreeSet<&str> = envelope["properties"]["command"]["enum"]
        .as_array()
        .unwrap()
        .iter()
        .map(|v| v.as_str().unwrap())
        .collect();

    assert_eq!(seen, names);
}

/// Without `--json` nothing changes: no envelope on stdout.
#[test]
fn without_json_stdout_has_no_envelope() {
    let t = tempfile::tempdir().unwrap();
    let out = pledge(t.path(), &["completions", "bash"]);
    assert!(out.status.success());
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(!stdout.contains("\"schema_version\""));
    assert!(stdout.contains("pledgepack"));
}
