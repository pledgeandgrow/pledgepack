//! Bundle analyzer built from manifest v3 (ROADMAP-2 goal 192).
//!
//! [`report_from_manifest`] reads `__pledge_ps_manifest.json` and the chunk
//! files next to it and returns [`BundleReport`]: every emitted client file
//! with its raw and brotli size, which entries and routes load it, and each
//! route's total. [`render_html`] turns the report into one self-contained
//! HTML page with a treemap (routes → files, area = bytes) and a raw/brotli
//! switch. The page embeds no external script or style, so it opens from
//! disk and under a strict CSP.

use anyhow::{Context, Result, bail};
use serde::Serialize;
use serde_json::Value;
use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;

/// Report format version, bumped when the shape changes.
pub const REPORT_SCHEMA_VERSION: u32 = 1;

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize)]
pub struct Sizes {
    pub raw: u64,
    pub brotli: u64,
}

/// One emitted client file.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct ReportFile {
    pub file: String,
    /// `entry`, `shared`, `lazy` or `style`.
    pub kind: String,
    pub raw: u64,
    pub brotli: u64,
    /// Entry ids whose chunk closure contains this file.
    pub entries: Vec<String>,
    /// Routes that load this file.
    pub routes: Vec<String>,
}

/// One route and what it loads.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct ReportRoute {
    pub path: String,
    pub files: Vec<String>,
    pub raw: u64,
    pub brotli: u64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct BundleReport {
    pub schema_version: u32,
    pub manifest_version: u64,
    pub totals: Sizes,
    pub files: Vec<ReportFile>,
    pub routes: Vec<ReportRoute>,
}

fn strings(v: &Value) -> Vec<String> {
    v.as_array()
        .map(|a| {
            a.iter()
                .filter_map(|x| x.as_str().map(String::from))
                .collect()
        })
        .unwrap_or_default()
}

/// Build the report for the manifest at `manifest_path`; chunk files are
/// read relative to the manifest's directory (the build output dir).
pub fn report_from_manifest(manifest_path: &Path) -> Result<BundleReport> {
    let text = std::fs::read_to_string(manifest_path)
        .with_context(|| format!("reading {}", crate::display_path(manifest_path)))?;
    let m: Value = serde_json::from_str(&text).context("manifest is not JSON")?;
    let version = m["schema_version"].as_u64().unwrap_or(0);
    if version < 3 {
        bail!(
            "{} is manifest v{version}; the bundle report needs manifest v3 (a CONTRACT-V3 build with a v2 policy)",
            crate::display_path(manifest_path)
        );
    }
    let out_dir = manifest_path.parent().unwrap_or(Path::new("."));

    // file -> kind
    let mut kinds: BTreeMap<String, String> = BTreeMap::new();
    let mut entry_files: BTreeMap<String, BTreeSet<String>> = BTreeMap::new();
    if let Some(entries) = m["entries"].as_object() {
        for (id, e) in entries {
            let Some(own) = e["file"].as_str() else {
                continue;
            };
            kinds.insert(own.to_string(), "entry".into());
            let mut closure: Vec<String> = strings(&e["imports"]);
            closure.push(own.to_string());
            for f in &closure {
                kinds.entry(f.clone()).or_insert_with(|| "shared".into());
                entry_files.entry(f.clone()).or_default().insert(id.clone());
            }
            for css in strings(&e["css"]) {
                kinds.insert(css.clone(), "style".into());
                entry_files.entry(css).or_default().insert(id.clone());
            }
        }
    }
    if let Some(lazy) = m["lazy"].as_object() {
        for f in lazy.values().filter_map(|v| v.as_str()) {
            kinds.entry(f.to_string()).or_insert_with(|| "lazy".into());
        }
    }

    let mut route_files: BTreeMap<String, BTreeSet<String>> = BTreeMap::new();
    let mut routes: Vec<ReportRoute> = Vec::new();
    let mut sizes: BTreeMap<String, Sizes> = BTreeMap::new();
    let mut size_of = |f: &str| -> Result<Sizes> {
        if let Some(s) = sizes.get(f) {
            return Ok(s.clone());
        }
        let bytes = std::fs::read(out_dir.join(f))
            .with_context(|| format!("manifest lists {f}, which is not in the output"))?;
        let s = Sizes {
            raw: bytes.len() as u64,
            brotli: crate::compression::brotli_bytes(&bytes).len() as u64,
        };
        sizes.insert(f.to_string(), s.clone());
        Ok(s)
    };
    for r in m["routes"].as_array().into_iter().flatten() {
        let Some(path) = r["path"].as_str() else {
            continue;
        };
        let mut files: Vec<String> = strings(&r["preload"]);
        for a in r["client_assets"].as_array().into_iter().flatten() {
            if a["kind"] == "style"
                && let Some(f) = a["file"].as_str()
                && !files.iter().any(|x| x == f)
            {
                kinds.entry(f.to_string()).or_insert_with(|| "style".into());
                files.push(f.to_string());
            }
        }
        let mut total = Sizes::default();
        for f in &files {
            kinds.entry(f.clone()).or_insert_with(|| "shared".into());
            let s = size_of(f)?;
            total.raw += s.raw;
            total.brotli += s.brotli;
            route_files
                .entry(f.clone())
                .or_default()
                .insert(path.to_string());
        }
        routes.push(ReportRoute {
            path: path.to_string(),
            files,
            raw: total.raw,
            brotli: total.brotli,
        });
    }
    routes.sort_by(|a, b| a.path.cmp(&b.path));

    let mut files = Vec::new();
    let mut totals = Sizes::default();
    for (file, kind) in &kinds {
        let s = size_of(file)?;
        totals.raw += s.raw;
        totals.brotli += s.brotli;
        files.push(ReportFile {
            file: file.clone(),
            kind: kind.clone(),
            raw: s.raw,
            brotli: s.brotli,
            entries: entry_files
                .get(file)
                .map(|s| s.iter().cloned().collect())
                .unwrap_or_default(),
            routes: route_files
                .get(file)
                .map(|s| s.iter().cloned().collect())
                .unwrap_or_default(),
        });
    }
    Ok(BundleReport {
        schema_version: REPORT_SCHEMA_VERSION,
        manifest_version: version,
        totals,
        files,
        routes,
    })
}

/// One self-contained HTML page: the report as JSON plus a treemap.
pub fn render_html(report: &BundleReport) -> String {
    // `</` can't appear in the embedded JSON: it would end the script.
    let data = serde_json::to_string(report)
        .unwrap_or_else(|_| "{}".into())
        .replace("</", "<\\/");
    format!(
        r#"<!doctype html>
<html lang="en"><head><meta charset="utf-8"><title>PledgePack bundle report</title>
<style>
body{{font:13px system-ui,sans-serif;margin:16px;color:#222}}
#map{{position:relative;width:100%;height:560px;border:1px solid #ccc}}
.box{{position:absolute;box-sizing:border-box;border:1px solid #fff;overflow:hidden;padding:2px 4px;color:#fff;font-size:11px}}
.route{{border:2px solid #222;background:transparent;color:#222;font-weight:600}}
.entry{{background:#3b6fb6}}.shared{{background:#4f9a6a}}.lazy{{background:#9a6a4f}}.style{{background:#8a4f9a}}
table{{border-collapse:collapse;margin-top:16px}}td,th{{padding:2px 8px;text-align:right}}td:first-child,th:first-child{{text-align:left}}
</style></head><body>
<h1>Bundle report</h1>
<p>Measure: <label><input type="radio" name="m" value="raw" checked> raw</label>
<label><input type="radio" name="m" value="brotli"> brotli</label> &middot; <span id="total"></span></p>
<div id="map"></div>
<table id="routes"><thead><tr><th>Route</th><th>Files</th><th>Raw</th><th>Brotli</th></tr></thead><tbody></tbody></table>
<script id="report" type="application/json">{data}</script>
<script>
const R = JSON.parse(document.getElementById('report').textContent);
const size = Object.fromEntries(R.files.map(f => [f.file, f]));
function layout(items, x, y, w, h, key) {{
  // Slice-and-dice: split along the longer side, in order.
  const total = items.reduce((s, i) => s + i[key], 0) || 1;
  let off = 0;
  return items.map(i => {{
    const share = i[key] / total;
    const r = w >= h
      ? {{x: x + off * w, y, w: share * w, h}}
      : {{x, y: y + off * h, w, h: share * h}};
    off += share;
    return [i, r];
  }});
}}
function draw() {{
  const key = document.querySelector('input[name=m]:checked').value;
  const map = document.getElementById('map');
  map.textContent = '';
  const W = map.clientWidth, H = map.clientHeight;
  document.getElementById('total').textContent =
    'total ' + R.totals[key].toLocaleString() + ' bytes (' + key + ')';
  for (const [route, r] of layout(R.routes, 0, 0, W, H, key)) {{
    const files = route.files.map(f => size[f]).filter(Boolean);
    for (const [f, b] of layout(files, r.x, r.y + 16, r.w, Math.max(0, r.h - 16), key)) {{
      const d = document.createElement('div');
      d.className = 'box ' + f.kind;
      Object.assign(d.style, {{left: b.x + 'px', top: b.y + 'px', width: b.w + 'px', height: b.h + 'px'}});
      d.title = f.file + ' — ' + f[key].toLocaleString() + ' bytes (' + key + ')';
      d.textContent = f.file.split('/').pop();
      map.appendChild(d);
    }}
    const d = document.createElement('div');
    d.className = 'box route';
    Object.assign(d.style, {{left: r.x + 'px', top: r.y + 'px', width: r.w + 'px', height: r.h + 'px'}});
    d.textContent = route.path + ' (' + route[key].toLocaleString() + ')';
    map.appendChild(d);
  }}
  const body = document.querySelector('#routes tbody');
  body.textContent = '';
  for (const r of R.routes) {{
    const tr = document.createElement('tr');
    for (const v of [r.path, r.files.length, r.raw.toLocaleString(), r.brotli.toLocaleString()]) {{
      const td = document.createElement('td'); td.textContent = v; tr.appendChild(td);
    }}
    body.appendChild(tr);
  }}
}}
document.querySelectorAll('input[name=m]').forEach(i => i.addEventListener('change', draw));
addEventListener('resize', draw);
draw();
</script></body></html>
"#
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fixture_dir() -> std::path::PathBuf {
        Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/bundle_report")
    }

    #[test]
    fn bundle_report_data_matches_golden() {
        let dir = fixture_dir();
        let report = report_from_manifest(&dir.join("__pledge_ps_manifest.json")).unwrap();
        let got = serde_json::to_string_pretty(&report).unwrap() + "\n";
        let golden_path = dir.join("report.golden.json");
        if std::env::var("PLEDGE_UPDATE_SNAPSHOTS").is_ok() {
            std::fs::write(&golden_path, &got).unwrap();
        }
        let want = std::fs::read_to_string(&golden_path)
            .unwrap()
            .replace("\r\n", "\n");
        assert_eq!(got, want, "run with PLEDGE_UPDATE_SNAPSHOTS=1 to update");

        // Invariants the golden must keep: every route total is the sum of
        // its files, and the shared chunk names both entries.
        for r in &report.routes {
            let raw: u64 = r
                .files
                .iter()
                .map(|f| report.files.iter().find(|x| &x.file == f).unwrap().raw)
                .sum();
            assert_eq!(raw, r.raw, "{}", r.path);
        }
        let shared = report.files.iter().find(|f| f.kind == "shared").unwrap();
        assert_eq!(shared.entries, ["island:A", "island:B"]);

        let html = render_html(&report);
        assert!(html.contains("\"schema_version\":1"));
        assert!(
            !html.contains("src=\"http"),
            "the page must be self-contained"
        );
    }

    #[test]
    fn bundle_report_refuses_manifest_v2() {
        let t = tempfile::tempdir().unwrap();
        let p = t.path().join("m.json");
        std::fs::write(&p, r#"{"schema_version":2,"routes":[]}"#).unwrap();
        let e = report_from_manifest(&p).unwrap_err().to_string();
        assert!(e.contains("needs manifest v3"), "{e}");
    }
}
