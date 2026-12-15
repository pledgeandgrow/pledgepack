//! Source-map accuracy (ROADMAP-2 goal 132): every sample position in a
//! minified, mangled production build maps back to its exact original
//! line and column in TSX, TS and JS sources.

use std::collections::BTreeMap;
use std::path::Path;
use std::process::{Command, Stdio};

fn write(root: &Path, rel: &str, body: &str) {
    let p = root.join(rel);
    std::fs::create_dir_all(p.parent().unwrap()).unwrap();
    std::fs::write(p, body).unwrap();
}

fn b64(c: u8) -> i64 {
    match c {
        b'A'..=b'Z' => (c - b'A') as i64,
        b'a'..=b'z' => (c - b'a') as i64 + 26,
        b'0'..=b'9' => (c - b'0') as i64 + 52,
        b'+' => 62,
        b'/' => 63,
        _ => panic!("bad base64 char {c}"),
    }
}

fn vlq(seg: &str) -> Vec<i64> {
    let (mut out, mut val, mut shift) = (Vec::new(), 0i64, 0);
    for c in seg.bytes() {
        let d = b64(c);
        val += (d & 31) << shift;
        if d & 32 != 0 {
            shift += 5;
        } else {
            let neg = val & 1 == 1;
            val >>= 1;
            out.push(if neg { -val } else { val });
            val = 0;
            shift = 0;
        }
    }
    out
}

/// Generated (line, col) → (source index, original line, original col).
type Mapping = BTreeMap<(usize, usize), (usize, usize, usize)>;

fn decode(mappings: &str) -> Mapping {
    let mut m = Mapping::new();
    let (mut src, mut ol, mut oc) = (0i64, 0i64, 0i64);
    for (line, l) in mappings.split(';').enumerate() {
        let mut col = 0i64;
        for seg in l.split(',').filter(|s| !s.is_empty()) {
            let v = vlq(seg);
            col += v[0];
            if v.len() >= 4 {
                src += v[1];
                ol += v[2];
                oc += v[3];
                m.insert(
                    (line, col as usize),
                    (src as usize, ol as usize, oc as usize),
                );
            }
        }
    }
    m
}

/// UTF-16 column of byte offset `byte` in `line` (source maps count UTF-16).
fn utf16_col(line: &str, byte: usize) -> usize {
    line[..byte].encode_utf16().count()
}

const SAMPLES: &[(&str, &str)] = &[
    (
        "src/main.ts",
        "import { View } from './view';\nimport { compute } from './math';\n\ninterface Opts { label: string; times: number }\nconst opts: Opts = { label: 'SM_TS_LABEL', times: 3 };\n\nfunction run(o: Opts): string {\n  const parts: string[] = [];\n  for (let i = 0; i < o.times; i++) {\n    parts.push(compute(i) + 'SM_TS_LOOP');\n  }\n  return parts.join(o.label);\n}\nconsole.log(run(opts), View({ name: 'SM_TS_PROP' }));\n",
    ),
    (
        "src/view.tsx",
        "type Props = { name: string };\n\nexport function View(props: Props) {\n  return (\n    <section class=\"card\">\n      <h1>{props.name.length ? 'SM_TSX_TITLE' : 'none'}</h1>\n      <p>{props.name + 'SM_TSX_BODY'}</p>\n    </section>\n  );\n}\n",
    ),
    (
        "src/math.js",
        "// plain JS, with unicode before the marker: é ü 日本\nconst factor = 7;\n\nexport function compute(n) {\n  if (n < 0) {\n    throw new Error('SM_JS_ERROR');\n  }\n  return n * factor + /* é ü 日本 😀 */ 'SM_JS_UNICODE';\n}\n",
    ),
];

#[test]
fn source_maps_point_to_the_original_line_and_column() {
    check_accuracy(false);
}

/// Goal 61: folded modules keep accurate positions.
#[test]
fn source_maps_stay_accurate_with_scope_hoisting() {
    let plain = check_accuracy(false);
    let hoisted = check_accuracy(true);
    // `./view` and `./math` fold into the entry's record.
    assert!(hoisted + 2 <= plain, "{hoisted} records hoisted vs {plain}");
}

/// `__pp.def(` records in `dist`.
fn records(dist: &Path) -> usize {
    std::fs::read_dir(dist)
        .unwrap()
        .flatten()
        .filter(|e| e.path().extension().is_some_and(|x| x == "js"))
        .map(|e| {
            std::fs::read_to_string(e.path())
                .unwrap()
                .matches("__pp.def(")
                .count()
        })
        .sum()
}

/// Build the samples, check every marker's mapping; returns the number of
/// module records in the output.
fn check_accuracy(hoist: bool) -> usize {
    let t = tempfile::tempdir().unwrap();
    let r = t.path();
    write(
        r,
        "pledge.json",
        &format!(
            r#"{{"entry":["src/main.ts"],"outDir":"dist","cache":{{"enabled":false}},"sourceMaps":true,"build":{{"scopeHoist":{hoist}}},"jsx":{{"runtime":"automatic","importSource":"preact"}}}}"#
        ),
    );
    write(
        r,
        "node_modules/preact/package.json",
        r#"{"name":"preact","version":"10.0.0","main":"index.js","exports":{".":"./index.js","./jsx-runtime":"./jsx-runtime.js"}}"#,
    );
    write(
        r,
        "node_modules/preact/index.js",
        "export const h = () => null;\n",
    );
    write(
        r,
        "node_modules/preact/jsx-runtime.js",
        "export const jsx = (t, p) => ({ t, p }); export const jsxs = jsx; export const Fragment = 'F';\n",
    );
    for (p, body) in SAMPLES {
        write(r, p, body);
    }
    let o = Command::new(env!("CARGO_BIN_EXE_pledge"))
        .current_dir(r)
        .arg("build")
        .stdin(Stdio::null())
        .output()
        .unwrap();
    assert!(
        o.status.success(),
        "{}{}",
        String::from_utf8_lossy(&o.stdout),
        String::from_utf8_lossy(&o.stderr)
    );

    // Every marker in the samples, with its original position.
    let mut expected: BTreeMap<String, (String, usize, usize)> = BTreeMap::new();
    for (p, body) in SAMPLES {
        for (ln, line) in body.lines().enumerate() {
            let mut from = 0;
            while let Some(i) = line[from..].find("SM_") {
                let at = from + i;
                let end = at
                    + line[at..]
                        .find(|c: char| !(c.is_ascii_alphanumeric() || c == '_'))
                        .unwrap_or(line.len() - at);
                // The literal starts at the quote before the marker.
                let q = line[..at].rfind(['\'', '"']).unwrap();
                expected.insert(
                    line[at..end].to_string(),
                    (p.to_string(), ln, utf16_col(line, q)),
                );
                from = end;
            }
        }
    }
    assert!(expected.len() >= 7, "{expected:?}");

    let mut checked = BTreeMap::new();
    let mut failures = Vec::new();
    for e in std::fs::read_dir(r.join("dist")).unwrap().flatten() {
        let path = e.path();
        if path.extension().is_none_or(|x| x != "js") {
            continue;
        }
        let Ok(map) = std::fs::read_to_string(format!("{}.map", path.display())) else {
            continue;
        };
        let map: serde_json::Value = serde_json::from_str(&map).unwrap();
        // A plain map, or an index map: flatten its sections, offsetting
        // each section's generated positions (spec §"Index map").
        let mut decoded: BTreeMap<(usize, usize), (String, usize, usize)> = BTreeMap::new();
        let mut add = |m: &serde_json::Value, (dl, dc): (usize, usize)| {
            let sources: Vec<String> = m["sources"]
                .as_array()
                .unwrap()
                .iter()
                .map(|s| s.as_str().unwrap_or_default().replace('\\', "/"))
                .collect();
            for (&(gl, gc), &(si, ol, oc)) in &decode(m["mappings"].as_str().unwrap()) {
                let at = (gl + dl, if gl == 0 { gc + dc } else { gc });
                decoded.insert(at, (sources.get(si).cloned().unwrap_or_default(), ol, oc));
            }
        };
        match map.get("sections").and_then(|s| s.as_array()) {
            Some(sections) => {
                for sec in sections {
                    let off = (
                        sec["offset"]["line"].as_u64().unwrap() as usize,
                        sec["offset"]["column"].as_u64().unwrap() as usize,
                    );
                    add(&sec["map"], off);
                }
            }
            None => add(&map, (0, 0)),
        }
        let code = std::fs::read_to_string(&path).unwrap();
        for (gl, line) in code.lines().enumerate() {
            let mut from = 0;
            while let Some(i) = line[from..].find("SM_") {
                let at = from + i;
                let end = at
                    + line[at..]
                        .find(|c: char| !(c.is_ascii_alphanumeric() || c == '_'))
                        .unwrap_or(line.len() - at);
                let marker = &line[at..end];
                from = end;
                let Some(want) = expected.get(marker) else {
                    continue;
                };
                // The literal's quote in the generated line.
                let q = line[..at].rfind(['\'', '"', '`']).unwrap();
                let gcol = utf16_col(line, q);
                // The segment that covers the literal.
                let seg = decoded.range((gl, 0)..=(gl, gcol)).next_back();
                let got = seg.map(|(_, (s, ol, oc))| (s.clone(), *ol, *oc));
                let ok = got.as_ref().is_some_and(|(s, ol, oc)| {
                    s.ends_with(&want.0) && *ol == want.1 && *oc == want.2
                });
                if !ok {
                    failures.push(format!("{marker}: want {want:?}, got {got:?}"));
                }
                checked.insert(marker.to_string(), ok);
            }
        }
    }
    let missing: Vec<_> = expected
        .keys()
        .filter(|k| !checked.contains_key(*k))
        .collect();
    assert!(
        missing.is_empty(),
        "markers not found in any mapped output: {missing:?}"
    );
    let accurate = checked.values().filter(|v| **v).count();
    assert!(
        failures.is_empty(),
        "source-map accuracy {accurate}/{}:\n{}",
        checked.len(),
        failures.join("\n")
    );
    records(&r.join("dist"))
}
