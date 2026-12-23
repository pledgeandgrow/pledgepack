//! CLI side of the PledgeStack ↔ PledgePack contract v2 (CONTRACT.md).
//!
//! - §2 framework selection: [`FrameworkFlag`] / [`pledgestack_mode`].
//! - §3 build policy: [`load_policy`] (PP-POL-001 on failure).
//! - §3/§4 graph checks before bundling: [`pre_build_checks`].
//! - §4–§6 after emit: [`post_emit`] writes manifest v2, checks JS budgets
//!   (PP-BUD-001) and inline scripts (PP-CSP-001), and the diagnostics file.
//! - §7 `verify-dist --against`: [`compare_trees`].
//!
//! Every error-severity diagnostic surfaces as a [`PolicyViolation`], which
//! `main` maps to exit code 3 after writing `.pledge/build-diagnostics.json`.

use anyhow::Result;
use pledgepack_adapter_pledgestack::{
    BuildInfo, ClientAsset, CspHashes, ManifestV2Extras, PledgeStackAdapter, RouteEntry,
};
use pledgepack_core::PledgeConfig;
use pledgepack_core::policy::{
    BuildPolicy, Diagnostic, DiagnosticsFile, InlineScripts, PolicyViolation, Severity, codes,
};
use pledgepack_core::policy_graph::{GraphInput, GraphReport, analyze_with_aliases};
use sha2::Digest;
use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};

/// `--framework` values (CONTRACT §2).
#[derive(Debug, Clone, Copy, PartialEq, Eq, clap::ValueEnum)]
pub enum FrameworkFlag {
    /// Plain bundler: no PledgeStack adapter, sitemap or route manifest.
    None,
    /// Run the PledgeStack adapter (route manifest v2, policy checks).
    Pledgestack,
}

/// The PledgeStack adapter runs only with `--framework pledgestack` or a
/// build policy (CONTRACT §2, ROADMAP goal 13).
pub fn pledgestack_mode(flag: Option<FrameworkFlag>, policy: Option<&BuildPolicy>) -> bool {
    flag == Some(FrameworkFlag::Pledgestack) || policy.is_some()
}

/// Load `--policy`. A missing or invalid file is a PP-POL-001 error: the
/// diagnostics file is written and a [`PolicyViolation`] returned.
pub fn load_policy(path: &Path, root: &Path) -> Result<(BuildPolicy, Vec<u8>)> {
    let bytes = std::fs::read(path).ok();
    let result = match &bytes {
        Some(b) => BuildPolicy::parse_diagnostic(&String::from_utf8_lossy(b)),
        None => Err(Diagnostic::new(
            codes::POLICY,
            Severity::Error,
            format!(
                "cannot read build policy {}",
                pledgepack_core::display_path(path)
            ),
        )),
    };
    match result {
        Ok(p) => Ok((p, bytes.unwrap_or_default())),
        Err(d) => {
            // A document that declares schema_version 2 gets diagnostics v2
            // even when it does not parse (CONTRACT-V3 §3).
            let version = bytes
                .as_deref()
                .and_then(|b| serde_json::from_slice::<serde_json::Value>(b).ok())
                .and_then(|v| v.get("schema_version").and_then(|x| x.as_u64()))
                .filter(|v| *v == 2)
                .map(|_| pledgepack_core::policy::DIAGNOSTICS_SCHEMA_VERSION_V2)
                .unwrap_or(pledgepack_core::policy::DIAGNOSTICS_SCHEMA_VERSION);
            Err(fail_with(root, vec![d], version))
        }
    }
}

/// Write the diagnostics file and return the violation error.
fn fail(root: &Path, diagnostics: Vec<Diagnostic>) -> anyhow::Error {
    fail_with(
        root,
        diagnostics,
        pledgepack_core::policy::DIAGNOSTICS_SCHEMA_VERSION,
    )
}

/// [`fail`] writing a diagnostics document of the given schema version.
pub fn fail_with(root: &Path, diagnostics: Vec<Diagnostic>, version: u32) -> anyhow::Error {
    let file = DiagnosticsFile::with_version(diagnostics, version);
    if let Err(e) = file.write(root) {
        tracing::warn!("could not write build diagnostics: {e}");
    }
    PolicyViolation { diagnostics: file }.into()
}

/// Apply the policy's output settings to the config (SRI algorithm,
/// SRI always on, Trusted Types policy list for the CSP).
pub fn apply_policy_to_config(config: &mut PledgeConfig, policy: &BuildPolicy) {
    let sec = config.security.get_or_insert_with(Default::default);
    sec.sri = true;
    sec.sri_algorithm = policy.sri.clone();
    // CONTRACT-V3 §2: a v2 policy's `entries` are the client entries.
    if policy.is_v2() {
        let mut files: Vec<String> = Vec::new();
        for e in &policy.entries {
            if !files.contains(&e.file) {
                files.push(e.file.clone());
            }
        }
        config.entry = files;
    }
}

/// Routes discovered by the PledgeStack adapter (`(path, file)`).
pub fn discover_routes(root: &Path) -> Result<(PledgeStackAdapter, Vec<(String, String)>)> {
    let mut adapter = PledgeStackAdapter::new(root);
    adapter.discover()?;
    let routes = adapter.js_routes();
    Ok((adapter, routes))
}

/// Run the capability / secret / boundary graph checks (ROADMAP 31–33).
/// Errors stop the build before bundling.
pub fn pre_build_checks(
    config: &PledgeConfig,
    policy: &BuildPolicy,
    routes: &[(String, String)],
) -> Result<GraphReport> {
    let out_dir = config.root.join(&config.out_dir);
    let report = analyze_with_aliases(
        &GraphInput {
            root: &config.root,
            policy,
            routes: routes.to_vec(),
            exclude: vec![out_dir],
            cache: None,
        },
        pledgepack_core::engine::resolver_aliases(config),
    );
    tracing::info!(
        "policy graph: {} modules, {} diagnostics",
        report.modules_scanned,
        report.diagnostics.len()
    );
    if report
        .diagnostics
        .iter()
        .any(|d| d.severity == Severity::Error)
    {
        return Err(fail_with(
            &config.root,
            report.diagnostics.clone(),
            policy.diagnostics_version(),
        ));
    }
    Ok(report)
}

/// `sha256-<base64>`.
pub fn sha256_b64(bytes: &[u8]) -> String {
    use base64::Engine;
    format!(
        "sha256-{}",
        base64::engine::general_purpose::STANDARD.encode(sha2::Sha256::digest(bytes))
    )
}

/// `build.inputs_hash` (CONTRACT §7): sources the build read, lockfiles,
/// the config file, the policy and the pledgepack version, hashed in
/// sorted project-relative order.
pub fn inputs_hash(
    root: &Path,
    module_paths: &[PathBuf],
    config_file: Option<&Path>,
    policy_bytes: Option<&[u8]>,
) -> String {
    let mut files: BTreeSet<PathBuf> = module_paths.iter().cloned().collect();
    for lock in [
        "pnpm-lock.yaml",
        "package-lock.json",
        "yarn.lock",
        "bun.lockb",
        "bun.lock",
        "package.json",
    ] {
        let p = root.join(lock);
        if p.is_file() {
            files.insert(p);
        }
    }
    if let Some(c) = config_file {
        files.insert(c.to_path_buf());
    }
    let mut keyed: BTreeMap<String, PathBuf> = BTreeMap::new();
    for f in files {
        let rel = f.strip_prefix(root).unwrap_or(&f);
        keyed.insert(pledgepack_core::normalize_path(rel), f);
    }
    let mut h = sha2::Sha256::new();
    h.update(b"pledgepack ");
    h.update(env!("CARGO_PKG_VERSION").as_bytes());
    h.update(b"\0");
    for (rel, path) in &keyed {
        h.update(rel.as_bytes());
        h.update(b"\0");
        if let Ok(b) = std::fs::read(path) {
            h.update(sha2::Sha256::digest(&b));
        }
    }
    if let Some(p) = policy_bytes {
        h.update(b"policy\0");
        h.update(sha2::Sha256::digest(p));
    }
    use base64::Engine;
    format!(
        "sha256-{}",
        base64::engine::general_purpose::STANDARD.encode(h.finalize())
    )
}

/// What the CLI knows about the emitted output.
pub struct EmitInfo {
    /// Output dir (absolute).
    pub out_dir: PathBuf,
    /// Module path (absolute) → emitted async chunk file (out-dir relative),
    /// for modules split into on-demand chunks.
    pub async_chunk_of: BTreeMap<PathBuf, String>,
    /// All module paths the bundler read.
    pub module_paths: Vec<PathBuf>,
}

/// Everything [`post_emit`] needs.
pub struct PostEmit<'a> {
    pub config: &'a PledgeConfig,
    pub config_file: Option<&'a Path>,
    pub policy: Option<&'a BuildPolicy>,
    pub policy_bytes: Option<&'a [u8]>,
    pub graph: Option<&'a GraphReport>,
    pub emit: EmitInfo,
}

fn asset(out_dir: &Path, rel: &str, kind: &str, alg: &str) -> Option<ClientAsset> {
    let rel = rel.trim_start_matches('/');
    let bytes = std::fs::read(out_dir.join(rel)).ok()?;
    Some(ClientAsset {
        file: rel.to_string(),
        integrity: pledgepack_core::security::generate_sri_hash_with(&bytes, alg),
        bytes: bytes.len() as u64,
        kind: kind.to_string(),
    })
}

/// Scripts and stylesheets referenced by the emitted HTML shell, in order.
fn shell_assets(html: &str, base: &str) -> Vec<(String, &'static str)> {
    let doc = scraper::Html::parse_document(html);
    let mut out = Vec::new();
    let strip = |u: &str| -> Option<String> {
        // Files on a CDN `base` are this build's own.
        if let Some(own) = u.strip_prefix(base).filter(|_| base.contains("://")) {
            return Some(own.trim_start_matches('/').to_string());
        }
        if u.starts_with("http:") || u.starts_with("https:") || u.starts_with("//") {
            return None;
        }
        let b = base.trim_end_matches('/');
        let u = u.strip_prefix(b).unwrap_or(u);
        Some(u.trim_start_matches('/').to_string())
    };
    if let Ok(sel) = scraper::Selector::parse("script[src]") {
        for el in doc.select(&sel) {
            if let Some(u) = el.value().attr("src").and_then(strip) {
                out.push((u, "script"));
            }
        }
    }
    if let Ok(sel) = scraper::Selector::parse("link[rel=stylesheet][href]") {
        for el in doc.select(&sel) {
            if let Some(u) = el.value().attr("href").and_then(strip) {
                out.push((u, "style"));
            }
        }
    }
    out
}

/// After emit: manifest v2, budgets, inline-script check, diagnostics file.
/// Returns the warnings (errors come back as a [`PolicyViolation`]).
pub fn post_emit(p: PostEmit<'_>) -> Result<Vec<Diagnostic>> {
    let config = p.config;
    let out_dir = &p.emit.out_dir;
    let alg = p.policy.map(|x| x.sri.as_str()).unwrap_or("sha384");
    let mut diagnostics: Vec<Diagnostic> = Vec::new();

    // ── CSP hashes + PP-CSP-001 ───────────────────────────────────────
    let mut csp = CspHashes::default();
    let mut html_files = Vec::new();
    collect_html(out_dir, &mut html_files);
    html_files.sort();
    for f in &html_files {
        let Ok(html) = std::fs::read_to_string(f) else {
            continue;
        };
        let blocks = pledgepack_core::security::inline_blocks(&html);
        let rel = pledgepack_core::normalize_path(f.strip_prefix(out_dir).unwrap_or(f));
        for s in &blocks.scripts {
            csp.script_hashes.push(sha256_b64(s.as_bytes()));
            if let Some(policy) = p.policy
                && policy.csp.inline_scripts == InlineScripts::Forbid
            {
                let mut d = Diagnostic::new(
                    codes::CSP_INLINE,
                    policy.soft_severity(),
                    format!(
                        "inline <script> emitted in {rel} while the build policy forbids inline scripts"
                    ),
                );
                d.module = Some(rel.clone());
                diagnostics.push(d);
            }
        }
        for s in &blocks.styles {
            csp.style_hashes.push(sha256_b64(s.as_bytes()));
        }
    }
    csp.script_hashes.sort();
    csp.script_hashes.dedup();
    csp.style_hashes.sort();
    csp.style_hashes.dedup();

    // ── Routes: client assets, JS bytes, PP-BUD-001 ───────────────────
    let (adapter, routes) = discover_routes(&config.root)?;
    let shell_html = std::fs::read_to_string(out_dir.join("index.html")).unwrap_or_default();
    let base = config.base.clone();
    let shell: Vec<(String, &str)> = shell_assets(&shell_html, &base);
    let mut route_entries = Vec::new();
    for (path, file) in &routes {
        let mut assets: Vec<ClientAsset> = Vec::new();
        let mut seen = BTreeSet::new();
        for (rel, kind) in &shell {
            if seen.insert(rel.clone())
                && let Some(a) = asset(out_dir, rel, kind, alg)
            {
                assets.push(a);
            }
        }
        let abs = config.root.join(file);
        let abs = abs.canonicalize().unwrap_or(abs);
        if let Some(chunk) = p.emit.async_chunk_of.get(&abs)
            && seen.insert(chunk.clone())
            && let Some(a) = asset(out_dir, chunk, "script", alg)
        {
            assets.push(a);
        }
        let js_bytes: u64 = assets
            .iter()
            .filter(|a| a.kind == "script")
            .map(|a| a.bytes)
            .sum();
        if let Some(policy) = p.policy
            && let Some(budget) = policy.budget_for(path)
            && js_bytes > budget
        {
            let mut d = Diagnostic::new(
                codes::BUDGET,
                policy.soft_severity(),
                format!("route {path} ships {js_bytes} bytes of JS, over its budget of {budget}"),
            );
            d.module = Some(file.clone());
            d.route = Some(path.clone());
            diagnostics.push(d);
        }
        let capabilities = p
            .graph
            .and_then(|g| g.route_capabilities.get(path).cloned())
            .unwrap_or_default();
        route_entries.push(RouteEntry {
            path: path.clone(),
            file: file.clone(),
            client_assets: assets,
            js_bytes,
            capabilities,
            ..Default::default()
        });
    }

    // ── Manifest v2 ───────────────────────────────────────────────────
    let extras = ManifestV2Extras {
        routes: route_entries,
        csp,
        build: BuildInfo {
            inputs_hash: inputs_hash(
                &config.root,
                &p.emit.module_paths,
                p.config_file,
                p.policy_bytes,
            ),
            reproducible: p.policy.map(|x| x.reproducible).unwrap_or(true),
            policy_hash: p.policy_bytes.map(sha256_b64),
        },
        capabilities_report: p
            .graph
            .map(|g| g.capabilities_report.clone())
            .unwrap_or_default(),
    };
    adapter.write_manifest_v2(&out_dir.join("__pledge_ps_manifest.json"), extras)?;

    // ── Diagnostics file ──────────────────────────────────────────────
    if p.policy.is_some() {
        let mut all = p.graph.map(|g| g.diagnostics.clone()).unwrap_or_default();
        all.extend(diagnostics.iter().cloned());
        let file = DiagnosticsFile::new(all);
        if file.has_errors() {
            return Err(fail(&config.root, file.diagnostics));
        }
        file.write(&config.root)?;
    }
    Ok(diagnostics)
}

fn collect_html(dir: &Path, out: &mut Vec<PathBuf>) {
    let Ok(rd) = std::fs::read_dir(dir) else {
        return;
    };
    for e in rd.flatten() {
        let p = e.path();
        if e.file_type().map(|t| t.is_dir()).unwrap_or(false) {
            collect_html(&p, out);
        } else if p.extension().is_some_and(|x| x == "html") {
            out.push(p);
        }
    }
}

/// Files that differ between two trees (CONTRACT §7 `verify-dist
/// --against`): content mismatch, or present on one side only. Paths are
/// relative with `/` separators, sorted.
pub fn compare_trees(a: &Path, b: &Path) -> Result<Vec<String>> {
    fn list(root: &Path) -> Result<BTreeMap<String, PathBuf>> {
        let mut out = BTreeMap::new();
        let mut stack = vec![root.to_path_buf()];
        while let Some(d) = stack.pop() {
            for e in std::fs::read_dir(&d)? {
                let e = e?;
                let p = e.path();
                let ft = e.file_type()?;
                if ft.is_dir() {
                    stack.push(p);
                } else {
                    let rel = pledgepack_core::normalize_path(p.strip_prefix(root).unwrap_or(&p));
                    out.insert(rel, p);
                }
            }
        }
        Ok(out)
    }
    if !a.is_dir() {
        anyhow::bail!("not a directory: {}", pledgepack_core::display_path(a));
    }
    if !b.is_dir() {
        anyhow::bail!("not a directory: {}", pledgepack_core::display_path(b));
    }
    let la = list(a)?;
    let lb = list(b)?;
    let mut diff = Vec::new();
    for (rel, pa) in &la {
        match lb.get(rel) {
            None => diff.push(format!("{rel} (only in {})", a.display())),
            Some(pb) => {
                if std::fs::read(pa)? != std::fs::read(pb)? {
                    diff.push(rel.clone());
                }
            }
        }
    }
    for rel in lb.keys() {
        if !la.contains_key(rel) {
            diff.push(format!("{rel} (only in {})", b.display()));
        }
    }
    diff.sort();
    Ok(diff)
}

/// The policy checks `pledge dev` runs at startup and, with
/// `dev.live_diagnostics`, after every change (CONTRACT-V3 §6): missing
/// entry files (PP-ENT-001) and the §3–§4 graph checks, as a diagnostics
/// document in the policy's diagnostics version.
pub fn dev_diagnostics(
    config: &PledgeConfig,
    policy: &BuildPolicy,
    cache: Option<&pledgepack_core::policy_graph::FactsCache>,
) -> pledgepack_core::policy::DiagnosticsFile {
    let root = config.root.as_path();
    let mut diags = policy.missing_entry_files(root);
    match discover_routes(root) {
        Ok((_, routes)) => {
            let report = analyze_with_aliases(
                &pledgepack_core::policy_graph::GraphInput {
                    root,
                    policy,
                    routes,
                    exclude: vec![root.join(&config.out_dir)],
                    cache,
                },
                pledgepack_core::engine::resolver_aliases(config),
            );
            diags.extend(report.diagnostics);
        }
        Err(e) => tracing::warn!("route discovery failed: {e}"),
    }
    pledgepack_core::policy::DiagnosticsFile::with_version(diags, policy.diagnostics_version())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn compare_trees_reports_changed_and_one_sided_files() {
        let a = tempfile::tempdir().unwrap();
        let b = tempfile::tempdir().unwrap();
        for d in [a.path(), b.path()] {
            std::fs::create_dir_all(d.join("sub")).unwrap();
            std::fs::write(d.join("same.js"), "1").unwrap();
            std::fs::write(d.join("sub/x.css"), "a{}").unwrap();
        }
        assert!(compare_trees(a.path(), b.path()).unwrap().is_empty());
        std::fs::write(b.path().join("sub/x.css"), "b{}").unwrap();
        std::fs::write(a.path().join("only-a.js"), "").unwrap();
        let d = compare_trees(a.path(), b.path()).unwrap();
        assert_eq!(d.len(), 2, "{d:?}");
        assert!(d[0].starts_with("only-a.js"));
        assert_eq!(d[1], "sub/x.css");
    }

    #[test]
    fn inputs_hash_is_order_independent_and_content_sensitive() {
        let t = tempfile::tempdir().unwrap();
        std::fs::write(t.path().join("a.ts"), "a").unwrap();
        std::fs::write(t.path().join("b.ts"), "b").unwrap();
        let a = t.path().join("a.ts");
        let b = t.path().join("b.ts");
        let h1 = inputs_hash(t.path(), &[a.clone(), b.clone()], None, None);
        let h2 = inputs_hash(t.path(), &[b.clone(), a.clone()], None, None);
        assert_eq!(h1, h2);
        assert!(h1.starts_with("sha256-"));
        let h3 = inputs_hash(t.path(), &[a.clone(), b.clone()], None, Some(b"{}"));
        assert_ne!(h1, h3, "policy is an input");
        std::fs::write(&b, "B").unwrap();
        assert_ne!(h1, inputs_hash(t.path(), &[a, b], None, None));
    }

    #[test]
    fn framework_selection_follows_contract_section_2() {
        let p = BuildPolicy::parse(r#"{"schema_version":1}"#).unwrap();
        assert!(!pledgestack_mode(None, None));
        assert!(!pledgestack_mode(Some(FrameworkFlag::None), None));
        assert!(pledgestack_mode(Some(FrameworkFlag::Pledgestack), None));
        assert!(pledgestack_mode(None, Some(&p)));
    }
}
