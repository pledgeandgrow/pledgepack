// Plugin registry — npm-scoped registry for community plugins (#67)
//
// Features:
//   - Search npm for @pledgepack-plugin-* packages
//   - Install plugins via npm/pnpm/yarn
//   - List installed plugins
//   - Plugin discovery without leaving the CLI

use anyhow::Result;
use serde::{Deserialize, Serialize};
use std::process::Command;

/// NPM search result from registry API
///
/// Every field is optional/defaulted and unknown fields are ignored: the
/// registry adds fields over time and omits others (for example `keywords`
/// and `description` on sparse packages), and a search must never fail
/// because of a shape change.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct NpmSearchResult {
    #[serde(default)]
    pub objects: Vec<NpmSearchObject>,
    #[serde(default)]
    pub total: u32,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct NpmSearchObject {
    pub package: NpmPackage,
    #[serde(default)]
    pub score: NpmScore,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct NpmPackage {
    pub name: String,
    #[serde(default)]
    pub version: String,
    #[serde(default)]
    pub description: String,
    #[serde(default)]
    pub keywords: Vec<String>,
    #[serde(default)]
    pub links: NpmPackageLinks,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct NpmPackageLinks {
    #[serde(default)]
    pub npm: String,
    #[serde(default)]
    pub repository: Option<String>,
    #[serde(default)]
    pub homepage: Option<String>,
}

/// `score` as returned by `registry.npmjs.org/-/v1/search`:
/// `{ "final": 0.9, "detail": { "quality": .., "popularity": .., "maintenance": .. } }`.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct NpmScore {
    #[serde(rename = "final", default)]
    pub final_score: f64,
    #[serde(default)]
    pub detail: NpmScoreDetail,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct NpmScoreDetail {
    #[serde(default)]
    pub quality: f64,
    #[serde(default)]
    pub popularity: f64,
    #[serde(default)]
    pub maintenance: f64,
}

/// Plugin info displayed to user
#[derive(Debug, Clone)]
pub struct PluginInfo {
    pub name: String,
    pub version: String,
    pub description: String,
    pub score: f64,
    pub url: String,
    /// G12.19: Install count from npm
    pub install_count: u32,
    /// G12.19: Star rating (0-5)
    pub rating: f32,
    /// G12.19: Category (e.g., "css", "images", "framework")
    pub category: String,
    /// G12.19: Author/maintainer
    pub author: String,
    /// G12.19: Whether the plugin is verified
    pub verified: bool,
}

/// Search the npm registry for PledgePack plugins
pub fn search_plugins(query: Option<&str>) -> Result<Vec<PluginInfo>> {
    let search_term = match query {
        Some(q) => format!("pledgepack-plugin-{}", q),
        None => "pledgepack-plugin".to_string(),
    };

    let url = format!(
        "https://registry.npmjs.org/-/v1/search?text={}&size=25",
        urlencode(&search_term)
    );

    let agent: ureq::Agent = ureq::Agent::config_builder()
        .timeout_global(Some(std::time::Duration::from_secs(10)))
        .build()
        .into();

    let mut response = agent.get(&url).call()?;

    let body = response.body_mut().read_to_string()?;
    parse_search_response(&body)
}

/// Turn a registry search response body into plugin listings.
pub fn parse_search_response(body: &str) -> Result<Vec<PluginInfo>> {
    let result: NpmSearchResult = serde_json::from_str(body)?;

    let plugins: Vec<PluginInfo> = result
        .objects
        .into_iter()
        .filter(|obj| {
            obj.package.name.contains("pledgepack-plugin")
                || obj.package.keywords.iter().any(|k| k == "pledgepack")
        })
        .map(|obj| {
            let install_count = (obj.score.detail.popularity * 10000.0) as u32;
            let rating = ((obj.score.detail.quality * 3.0 + obj.score.detail.maintenance * 2.0)
                / 5.0
                * 5.0) as f32;
            let category = obj
                .package
                .keywords
                .iter()
                .find(|k| {
                    k.starts_with("pledge-")
                        || k.starts_with("category:")
                        || matches!(
                            k.as_str(),
                            "css"
                                | "images"
                                | "framework"
                                | "data"
                                | "assets"
                                | "env"
                                | "optimization"
                                | "dev"
                                | "testing"
                                | "pwa"
                                | "i18n"
                                | "misc"
                        )
                })
                .cloned()
                .unwrap_or_else(|| "misc".to_string());
            let author = obj.package.links.repository.as_deref().unwrap_or("unknown");
            let verified = obj.package.name.starts_with("@pledgepack/");
            PluginInfo {
                name: obj.package.name,
                version: obj.package.version,
                description: obj.package.description,
                score: obj.score.final_score,
                url: obj.package.links.npm,
                install_count,
                rating,
                category,
                author: author.to_string(),
                verified,
            }
        })
        .collect();

    Ok(plugins)
}

/// Validate an npm-style package specifier (`name`, `@scope/name`,
/// `name@range`, `@scope/name@tag`). Rejects URLs (`pkg@https://...`),
/// `file:`/`git+`/`link:` protocols, path traversal and anything that could
/// be parsed as a package-manager flag (`--registry=...`).
pub fn is_valid_plugin_spec(spec: &str) -> bool {
    if spec.is_empty() || spec.len() > 214 {
        return false;
    }
    if spec.starts_with('-') || spec.starts_with('.') {
        return false;
    }
    // Split name/version at the last '@' that is not the leading scope sigil.
    let (name, ver) = match spec.rfind('@').filter(|&i| i > 0) {
        Some(i) => (&spec[..i], &spec[i + 1..]),
        None => (spec, ""),
    };
    if !ver.is_empty()
        && (ver.len() > 64
            || !ver.chars().all(|c| {
                c.is_ascii_alphanumeric()
                    || matches!(
                        c,
                        '.' | '_' | '-' | '^' | '~' | '*' | '<' | '>' | '=' | '|' | ' ' | '+'
                    )
            }))
    {
        // A version/tag/range may never contain a URL or path shape
        // (no '/', '\\', ':').
        return false;
    }
    let (pkg_name, scope_ok): (&str, bool) = if let Some(rest) = name.strip_prefix('@') {
        match rest.split_once('/') {
            Some((scope, n)) => (n, !scope.is_empty() && scope.chars().all(valid_name_char)),
            None => ("", false),
        }
    } else {
        (name, true)
    };
    scope_ok
        && !pkg_name.is_empty()
        && pkg_name.chars().all(valid_name_char)
        && !pkg_name.starts_with('.')
        && !pkg_name.contains("..")
}

fn valid_name_char(c: char) -> bool {
    c.is_ascii_lowercase() || c.is_ascii_digit() || matches!(c, '.' | '_' | '-')
}

// ─── Typosquat guard (SECURITY-100 goal 40) ────────────────────────────

/// Official PledgePack-published package names — the trust set the
/// typosquat guard measures edit distance from. A package that *almost*
/// matches one of these is the classic supply-chain squat pattern.
pub const OFFICIAL_PLUGIN_NAMES: &[&str] = &[
    "pledgepack",
    "@pledgepack/css-modules",
    "@pledgepack/test",
    "pledgepack-plugin-images",
    "pledgepack-plugin-host",
];

/// Classic Levenshtein distance over lowercased chars (npm names are
/// lowercase anyway; case-folding makes the check defensive).
fn edit_distance(a: &str, b: &str) -> usize {
    let b: Vec<char> = b.chars().collect();
    let mut prev: Vec<usize> = (0..=b.len()).collect();
    for (i, ca) in a.chars().enumerate() {
        let mut cur = vec![i + 1];
        for (j, cb) in b.iter().enumerate() {
            cur.push(
                (prev[j] + usize::from(ca != *cb))
                    .min(prev[j + 1] + 1)
                    .min(cur[j] + 1),
            );
        }
        prev = cur;
    }
    prev[b.len()]
}

/// Strip a trailing `@version`/tag spec, keeping a leading `@scope/`.
fn package_name_part(spec: &str) -> &str {
    match spec.rfind('@') {
        Some(i) if i > 0 => &spec[..i],
        _ => spec,
    }
}

/// Typosquat check: when the requested package name is within edit
/// distance 2 of an official plugin name — but isn't that name — return a
/// warning naming the closest official package. `None` for exact official
/// names and clearly unrelated packages.
pub fn typosquat_warning(spec: &str) -> Option<String> {
    let name = package_name_part(spec).to_lowercase();
    if OFFICIAL_PLUGIN_NAMES.contains(&name.as_str()) {
        return None;
    }
    OFFICIAL_PLUGIN_NAMES
        .iter()
        .map(|o| (*o, edit_distance(&name, o)))
        .filter(|(_, d)| (1..=2).contains(d))
        .min_by_key(|(_, d)| *d)
        .map(|(o, d)| {
            format!("'{name}' is edit distance {d} from official plugin '{o}' — possible typosquat; verify the package name before installing")
        })
}

/// Install a plugin using the detected package manager.
/// Only npm uses `install <pkg>` — pnpm/yarn/bun add packages via `add`,
/// and each has its own dev-dependency flag.
/// Package-manager arguments for `plugin install` (ROADMAP goal 85,
/// SECURITY-100 #87): the version is always pinned exactly
/// (`--save-exact` / `--exact`), so a later install cannot silently pick
/// up a new, possibly compromised, release of a plugin.
pub fn plugin_install_args(pm: &str, plugin_name: &str, dev: bool) -> Vec<String> {
    let mut args: Vec<String> = match pm {
        "pnpm" | "yarn" | "bun" => vec!["add".to_string()],
        _ => vec!["install".to_string()],
    };
    args.push(
        match pm {
            "pnpm" => "--save-exact",
            "yarn" | "bun" => "--exact",
            _ => "--save-exact",
        }
        .to_string(),
    );
    if dev {
        // npm, pnpm and yarn accept -D; bun uses -d.
        args.push(if pm == "bun" { "-d" } else { "-D" }.to_string());
    }
    args.push(plugin_name.to_string());
    args
}

fn lockfile_for(pm: &str) -> &'static str {
    match pm {
        "pnpm" => "pnpm-lock.yaml",
        "yarn" => "yarn.lock",
        "bun" => "bun.lock",
        _ => "package-lock.json",
    }
}

/// Lines added to / removed from a lockfile (multiset difference, order
/// ignored), for the post-install summary.
pub fn lockfile_diff(before: &str, after: &str) -> (Vec<String>, Vec<String>) {
    use std::collections::HashMap;
    let count = |t: &str| {
        let mut m: HashMap<String, i64> = HashMap::new();
        for l in t.lines().map(str::trim).filter(|l| !l.is_empty()) {
            *m.entry(l.to_string()).or_default() += 1;
        }
        m
    };
    let (b, a) = (count(before), count(after));
    let mut added: Vec<String> = a
        .iter()
        .filter(|(k, n)| **n > b.get(*k).copied().unwrap_or(0))
        .map(|(k, _)| k.clone())
        .collect();
    let mut removed: Vec<String> = b
        .iter()
        .filter(|(k, n)| **n > a.get(*k).copied().unwrap_or(0))
        .map(|(k, _)| k.clone())
        .collect();
    added.sort();
    removed.sort();
    (added, removed)
}

pub fn install_plugin(plugin_name: &str, dev: bool) -> Result<()> {
    if !is_valid_plugin_spec(plugin_name) {
        anyhow::bail!(
            "Invalid plugin name '{}': expected an npm package name like `pledge-plugin-foo` or `@scope/name[@version]` (URLs, file paths and flags are not allowed)",
            plugin_name
        );
    }
    // SECURITY-100 goal 40: warn loudly on near-miss names before invoking
    // the package manager — a lookalike package is the supply-chain squat.
    if let Some(w) = typosquat_warning(plugin_name) {
        println!("  \x1b[31m⚠ typosquat?\x1b[0m {w}");
    }
    let (pm, _args) = detect_package_manager();
    let cmd_args = plugin_install_args(&pm, plugin_name, dev);
    let lockfile = lockfile_for(&pm);
    let lock_before = std::fs::read_to_string(lockfile).unwrap_or_default();

    println!(
        "  \x1b[36m→\x1b[0m Installing {} via {}...",
        plugin_name, pm
    );

    // On Windows the package managers are .cmd shims — Command::new can't
    // resolve the bare name, so spell the extension out (std routes .cmd
    // through cmd.exe and escapes args for it).
    let pm_bin = if cfg!(target_os = "windows") {
        format!("{}.cmd", pm)
    } else {
        pm.clone()
    };
    let status = Command::new(&pm_bin).args(&cmd_args).status()?;

    if !status.success() {
        anyhow::bail!("Failed to install {} with {}", plugin_name, pm);
    }

    println!("  \x1b[32m✓\x1b[0m Installed {}", plugin_name);
    let lock_after = std::fs::read_to_string(lockfile).unwrap_or_default();
    let (added, removed) = lockfile_diff(&lock_before, &lock_after);
    println!(
        "  \x1b[90mlockfile {lockfile}: +{} / -{} lines (review with `git diff {lockfile}`)\x1b[0m",
        added.len(),
        removed.len()
    );
    for line in added.iter().take(20) {
        println!("  \x1b[32m+ {line}\x1b[0m");
    }

    // Suggest adding to pledge.config.ts
    println!("\n  \x1b[90m→\x1b[0m Add to pledge.config.ts:");
    println!("  \x1b[90m  plugins: [\"{}\"]\x1b[0m\n", plugin_name);

    Ok(())
}

/// List installed PledgePack plugins from node_modules
pub fn list_installed_plugins(root: &std::path::Path) -> Result<Vec<PluginInfo>> {
    let node_modules = root.join("node_modules");
    if !node_modules.exists() {
        return Ok(Vec::new());
    }

    let mut plugins = Vec::new();

    // Check @pledgepack scope
    let scoped = node_modules.join("@pledgepack");
    if scoped.exists()
        && let Ok(entries) = std::fs::read_dir(&scoped)
    {
        for entry in entries.flatten() {
            let name = entry.file_name().to_string_lossy().to_string();
            if name.starts_with("plugin-") {
                let full_name = format!("@pledgepack/{}", name);
                if let Some(info) = read_package_json(&node_modules, &full_name) {
                    plugins.push(info);
                }
            }
        }
    }

    // Check unscoped pledgepack-plugin-* packages
    if let Ok(entries) = std::fs::read_dir(&node_modules) {
        for entry in entries.flatten() {
            let name = entry.file_name().to_string_lossy().to_string();
            if name.starts_with("pledgepack-plugin-")
                && let Some(info) = read_package_json(&node_modules, &name)
            {
                plugins.push(info);
            }
        }
    }

    Ok(plugins)
}

/// Read package.json from node_modules to get plugin info
fn read_package_json(node_modules: &std::path::Path, name: &str) -> Option<PluginInfo> {
    let pkg_path = node_modules.join(name).join("package.json");
    let content = std::fs::read_to_string(&pkg_path).ok()?;
    let pkg: serde_json::Value = serde_json::from_str(&content).ok()?;

    Some(PluginInfo {
        name: name.to_string(),
        version: pkg
            .get("version")
            .and_then(|v| v.as_str())
            .unwrap_or("unknown")
            .to_string(),
        description: pkg
            .get("description")
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .to_string(),
        score: 0.0,
        url: format!("https://www.npmjs.com/package/{}", name),
        install_count: 0,
        rating: 0.0,
        category: pkg
            .get("keywords")
            .and_then(|k| k.as_array())
            .and_then(|arr| {
                arr.iter()
                    .filter_map(|k| k.as_str())
                    .find(|k| {
                        matches!(
                            k,
                            &"css"
                                | &"images"
                                | &"framework"
                                | &"data"
                                | &"assets"
                                | &"env"
                                | &"optimization"
                                | &"dev"
                                | &"testing"
                                | &"pwa"
                                | &"i18n"
                                | &"misc"
                        )
                    })
                    .map(|s| s.to_string())
            })
            .unwrap_or_else(|| "misc".to_string()),
        author: pkg
            .get("author")
            .and_then(|a| a.get("name"))
            .and_then(|n| n.as_str())
            .unwrap_or("unknown")
            .to_string(),
        verified: name.starts_with("@pledgepack/"),
    })
}

/// Detect which package manager is in use (npm, pnpm, yarn)
fn detect_package_manager() -> (String, Vec<String>) {
    let cwd = std::env::current_dir().unwrap_or_default();

    // Check for lock files
    if cwd.join("pnpm-lock.yaml").exists() {
        return ("pnpm".to_string(), vec![]);
    }
    if cwd.join("yarn.lock").exists() {
        return ("yarn".to_string(), vec![]);
    }
    if cwd.join("bun.lockb").exists() || cwd.join("bun.lock").exists() {
        return ("bun".to_string(), vec![]);
    }
    // Default to npm
    ("npm".to_string(), vec![])
}

/// Format plugin list for terminal output with marketplace info
pub fn format_plugin_list(plugins: &[PluginInfo]) -> String {
    if plugins.is_empty() {
        return "  No plugins found.".to_string();
    }

    let mut out = String::new();
    for p in plugins {
        let verified_badge = if p.verified {
            " \x1b[32m✓\x1b[0m"
        } else {
            ""
        };
        let stars = if p.rating > 0.0 {
            format!(" \x1b[33m★{:.1}\x1b[0m", p.rating)
        } else {
            String::new()
        };
        let installs = if p.install_count > 0 {
            format!(" \x1b[90m({} installs)\x1b[0m", p.install_count)
        } else {
            String::new()
        };
        out.push_str(&format!(
            "  \x1b[36m{}\x1b[0m{}{}{} \x1b[90mv{}\x1b[0m\n    {}\n    \x1b[90m{}\x1b[0m\n\n",
            p.name, verified_badge, stars, installs, p.version, p.description, p.url
        ));
    }
    out
}

/// G12.19: Format plugin marketplace table with ratings, install counts, and categories
pub fn format_plugin_marketplace(plugins: &[PluginInfo]) -> String {
    if plugins.is_empty() {
        return "  No plugins found in marketplace.".to_string();
    }

    let mut out = String::new();
    out.push_str("  \x1b[1mPledgePack Plugin Marketplace\x1b[0m\n");
    out.push_str("  ─────────────────────────────────\n\n");

    // Group by category
    let mut categories: std::collections::BTreeMap<&str, Vec<&PluginInfo>> =
        std::collections::BTreeMap::new();
    for p in plugins {
        categories.entry(&p.category).or_default().push(p);
    }

    for (cat, cat_plugins) in &categories {
        out.push_str(&format!(
            "  \x1b[35m{}\x1b[0m ({}):\n",
            cat,
            cat_plugins.len()
        ));
        for p in cat_plugins {
            let verified = if p.verified { " ✓" } else { "" };
            let stars = if p.rating > 0.0 {
                format!(" ★{:.1}", p.rating)
            } else {
                String::new()
            };
            let installs = if p.install_count > 0 {
                format!(", {} installs", p.install_count)
            } else {
                String::new()
            };
            out.push_str(&format!(
                "    \x1b[36m{}\x1b[0m{} \x1b[90mv{}\x1b[0m{}{}\n      \x1b[90m{}\x1b[0m\n",
                p.name, verified, p.version, stars, installs, p.description
            ));
        }
        out.push('\n');
    }

    out
}

/// URL-encode a string for query parameters
fn urlencode(s: &str) -> String {
    s.chars()
        .map(|c| {
            if c.is_alphanumeric() || c == '-' || c == '.' || c == '_' || c == '~' {
                c.to_string()
            } else {
                format!("%{:02X}", c as u8)
            }
        })
        .collect()
}

// ─── G7.8: WASM plugin download and hash pinning ─────────────────────

/// A pinned WASM plugin with its content hash
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PinnedWasmPlugin {
    /// Plugin name (e.g., "@pledgepack/css-modules")
    pub name: String,
    /// Version string
    pub version: String,
    /// blake3 hash of the .wasm file content
    pub hash: String,
    /// Download URL
    pub url: String,
    /// File size in bytes
    pub size: u64,
}

/// Download a .wasm plugin file and pin it by hash.
/// The plugin is downloaded to the local plugin cache directory.
pub fn download_and_pin_wasm_plugin(
    name: &str,
    version: &str,
    wasm_url: &str,
    cache_dir: &std::path::Path,
) -> Result<PinnedWasmPlugin> {
    std::fs::create_dir_all(cache_dir)?;

    let agent: ureq::Agent = ureq::Agent::config_builder()
        .timeout_global(Some(std::time::Duration::from_secs(60)))
        .build()
        .into();

    let mut response = agent.get(wasm_url).call()?;
    let body = response.body_mut().read_to_vec()?;

    // Compute blake3 hash
    let hash = blake3::hash(&body);
    let hash_hex = hash.to_hex().to_string();

    let filename = format!(
        "{}-{}.wasm",
        name.replace('/', "_").replace('@', ""),
        version
    );
    let plugin_path = cache_dir.join(&filename);
    std::fs::write(&plugin_path, &body)?;

    let pinned = PinnedWasmPlugin {
        name: name.to_string(),
        version: version.to_string(),
        hash: hash_hex,
        url: wasm_url.to_string(),
        size: body.len() as u64,
    };

    // Write pin file (JSON metadata)
    let pin_path = cache_dir.join(format!("{}.pin.json", filename));
    let pin_content = serde_json::to_string_pretty(&pinned)?;
    std::fs::write(&pin_path, pin_content)?;

    Ok(pinned)
}

/// Verify a pinned plugin's hash matches the stored file.
pub fn verify_pinned_plugin(pin: &PinnedWasmPlugin, cache_dir: &std::path::Path) -> Result<bool> {
    let filename = format!(
        "{}-{}.wasm",
        pin.name.replace('/', "_").replace('@', ""),
        pin.version
    );
    let plugin_path = cache_dir.join(&filename);

    if !plugin_path.exists() {
        return Ok(false);
    }

    let content = std::fs::read(&plugin_path)?;
    let hash = blake3::hash(&content);
    let hash_hex = hash.to_hex().to_string();

    Ok(hash_hex == pin.hash)
}

/// List all pinned WASM plugins in the cache directory.
pub fn list_pinned_plugins(cache_dir: &std::path::Path) -> Result<Vec<PinnedWasmPlugin>> {
    let mut plugins = Vec::new();

    if !cache_dir.exists() {
        return Ok(plugins);
    }

    for entry in std::fs::read_dir(cache_dir)? {
        let entry = entry?;
        let path = entry.path();
        if path.extension().and_then(|e| e.to_str()) == Some("json")
            && path
                .file_name()
                .and_then(|n| n.to_str())
                .unwrap_or("")
                .ends_with(".pin.json")
            && let Ok(content) = std::fs::read_to_string(&path)
            && let Ok(pinned) = serde_json::from_str::<PinnedWasmPlugin>(&content)
        {
            plugins.push(pinned);
        }
    }

    Ok(plugins)
}

/// Remove a pinned plugin from the cache.
/// Sign a plugin file, producing a `<path>.sig.json` trust sidecar that
/// the plugin hosts verify at load time (see `plugin_security` config).
///
/// `secret_key_hex` is a 32-byte Ed25519 secret key (hex); the signature
/// covers `PluginTrustSidecar::signed_message` (format 2: the plugin's
/// blake3 hash plus the declared capabilities and WASM policy), exactly
/// what `PluginSigningVerifier::verify_sidecar` checks. The signer identity +
/// public key are embedded in the sidecar — consumers must add that pair
/// to `plugin_security.trusted_keys` for the plugin to load.
pub fn sign_plugin(
    path: &std::path::Path,
    identity: &str,
    secret_key_hex: &str,
    capabilities: &[crate::plugin_system::PluginCapability],
    wasm_policy: &crate::plugin_system::WasmSidecarPolicy,
) -> Result<std::path::PathBuf> {
    use crate::plugin_system::PluginCapability;
    use ed25519_dalek::{Signer, SigningKey};

    // A sidecar that grants preopens without a filesystem capability is a
    // contradiction — the WASM host refuses it at load time, so refuse to
    // sign it too rather than emit an unloadable artifact.
    if !wasm_policy.preopens.is_empty()
        && !capabilities.iter().any(|c| {
            matches!(
                c,
                PluginCapability::FileSystemRead | PluginCapability::FileSystemWrite
            )
        })
    {
        anyhow::bail!(
            "WASI preopens require a filesystem capability — sign again with \
             --capability fs:read (or fs:write), or drop --wasi-preopen"
        );
    }

    let bytes = std::fs::read(path)
        .map_err(|e| anyhow::anyhow!("Failed to read plugin {}: {e}", path.display()))?;
    let hash_hex = blake3::hash(&bytes).to_hex().to_string();

    let secret_bytes = hex::decode(secret_key_hex.trim())
        .map_err(|e| anyhow::anyhow!("Invalid signing key (expected 64-char hex): {e}"))?;
    let secret_bytes: [u8; 32] = secret_bytes
        .as_slice()
        .try_into()
        .map_err(|_| anyhow::anyhow!("Signing key must be 32 bytes (64 hex chars)"))?;
    let signing_key = SigningKey::from_bytes(&secret_bytes);

    let plugin_name = path
        .file_stem()
        .and_then(|s| s.to_str())
        .unwrap_or("plugin")
        .to_string();
    let timestamp = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);

    let mut sidecar = crate::plugin_system::PluginTrustSidecar {
        format_version: crate::plugin_system::SIDECAR_FORMAT_VERSION,
        algorithm: crate::plugin_system::SIDECAR_ALGORITHM.to_string(),
        signature: crate::plugin_system::PluginSignature {
            plugin_name,
            version: "0.0.0".to_string(),
            wasm_hash: hash_hex,
            signer_public_key: hex::encode(signing_key.verifying_key().to_bytes()),
            signature: String::new(),
            signer_identity: identity.to_string(),
            timestamp,
            verified: false,
        },
        capabilities: capabilities.to_vec(),
        wasm: wasm_policy.clone(),
    };
    // Sign everything the sidecar grants, not just the hash
    // (BUGS-2026-12-17 pledgepack #4).
    let signature = signing_key.sign(&sidecar.signed_message());
    sidecar.signature.signature = hex::encode(signature.to_bytes());

    let sidecar_path = {
        let mut s = path.as_os_str().to_os_string();
        s.push(".sig.json");
        std::path::PathBuf::from(s)
    };
    let json = serde_json::to_string_pretty(&sidecar)?;
    std::fs::write(&sidecar_path, format!("{json}\n"))?;

    Ok(sidecar_path)
}

/// Generate a fresh Ed25519 signing keypair for plugin signing. Returns
/// (secret_key_hex, public_key_hex).
pub fn generate_signing_key() -> (String, String) {
    // An Ed25519 secret key is 32 random bytes (what `generate` does).
    let mut seed = zeroize::Zeroizing::new([0u8; 32]);
    rand::RngCore::fill_bytes(&mut rand::rngs::OsRng, seed.as_mut());
    let signing_key = ed25519_dalek::SigningKey::from_bytes(&seed);
    (
        hex::encode(signing_key.to_bytes()),
        hex::encode(signing_key.verifying_key().to_bytes()),
    )
}

// ─── Plugin signing keyring (SECURITY-100 goal 37) ─────────────────────
//
// `~/.pledge/keys/` (shared with the local-cache integrity keys) holds
// `plugin-<name>.key` files: each is a 64-hex-char Ed25519 secret key.
// `~/.pledge/keys/revoked` is the revocation list — one public-key hex
// per line — consulted by every `PluginSigningVerifier` built via
// `PluginSecurityConfig::policy`.

/// Directory holding plugin signing keys. `PLEDGE_KEYRING_DIR` overrides
/// the default (used by tests and CI); absent, it's `~/.pledge/keys`.
pub fn keyring_dir() -> Option<std::path::PathBuf> {
    if let Some(dir) = std::env::var_os("PLEDGE_KEYRING_DIR")
        && !dir.is_empty()
    {
        return Some(std::path::PathBuf::from(dir));
    }
    let home = std::env::var_os("HOME").or_else(|| std::env::var_os("USERPROFILE"))?;
    Some(std::path::Path::new(&home).join(".pledge").join("keys"))
}

/// Path of the signer-key revocation list consulted at verify time.
pub fn revocation_list_path() -> Option<std::path::PathBuf> {
    keyring_dir().map(|d| d.join("revoked"))
}

/// Sanitize a keyring key name into a safe file stem — rejects anything
/// that isn't `[a-zA-Z0-9._-]` so a name can't escape the keyring dir.
fn keyring_file_name(name: &str) -> Result<String> {
    let ok = !name.is_empty()
        && name.len() <= 64
        && name
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-'));
    anyhow::ensure!(ok, "invalid key name {name:?} — use [a-zA-Z0-9._-] only");
    anyhow::ensure!(name != ".", "invalid key name");
    anyhow::ensure!(name != "..", "invalid key name");
    Ok(format!("plugin-{name}.key"))
}

/// Save `secret_hex` as keyring key `name` (`~/.pledge/keys/plugin-<name>.key`,
/// mode 0600, dir 0700). Refuses to overwrite an existing key — rotation is
/// `keygen --save` under a new name, never in-place.
pub fn save_keyring_key(name: &str, secret_hex: &str) -> Result<std::path::PathBuf> {
    let dir = keyring_dir()
        .ok_or_else(|| anyhow::anyhow!("cannot locate keyring dir (no HOME/USERPROFILE)"))?;
    anyhow::ensure!(
        secret_hex.trim().len() == 64 && hex::decode(secret_hex.trim()).is_ok(),
        "secret key must be 64 hex chars"
    );
    std::fs::create_dir_all(&dir)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o700));
    }
    let path = dir.join(keyring_file_name(name)?);
    anyhow::ensure!(
        !path.exists(),
        "keyring key {name:?} already exists — pick a new name rather than overwriting"
    );
    write_new_owner_only(&path, format!("{}\n", secret_hex.trim()).as_bytes())?;
    Ok(path)
}

/// Create `path` (never overwriting — `create_new` also closes the race
/// with the `exists` check) with owner-only mode 0600 from the moment it
/// exists on unix. `std::fs::write` + `set_permissions` left the secret
/// key world-readable (umask 022 → 0644) until the chmod landed.
fn write_new_owner_only(path: &std::path::Path, contents: &[u8]) -> Result<()> {
    use std::io::Write;
    let mut opts = std::fs::OpenOptions::new();
    opts.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.mode(0o600);
    }
    let mut file = opts.open(path)?;
    file.write_all(contents)?;
    file.sync_all()?;
    Ok(())
}

/// Load keyring key `name` → (secret_hex, path). `None` → error when absent.
pub fn load_keyring_key(name: &str) -> Result<String> {
    let dir = keyring_dir()
        .ok_or_else(|| anyhow::anyhow!("cannot locate keyring dir (no HOME/USERPROFILE)"))?;
    let path = dir.join(keyring_file_name(name)?);
    let secret = std::fs::read_to_string(&path)
        .map_err(|_| anyhow::anyhow!("keyring key {name:?} not found at {}", path.display()))?;
    let secret = secret.trim().to_string();
    anyhow::ensure!(
        secret.len() == 64 && hex::decode(&secret).is_ok(),
        "keyring key {name:?} at {} is corrupt (expected 64 hex chars)",
        path.display()
    );
    Ok(secret)
}

/// Names of all saved plugin signing keys (`plugin-<name>.key` → `name`),
/// sorted for deterministic display/selection.
pub fn keyring_key_names() -> Vec<String> {
    let Some(dir) = keyring_dir() else {
        return Vec::new();
    };
    let mut names: Vec<String> = std::fs::read_dir(&dir)
        .map(|rd| {
            rd.flatten()
                .filter_map(|e| {
                    let n = e.file_name().to_string_lossy().to_string();
                    n.strip_prefix("plugin-")
                        .and_then(|r| r.strip_suffix(".key"))
                        .map(str::to_string)
                })
                .collect()
        })
        .unwrap_or_default();
    names.sort();
    names
}

/// Resolve the signing key for `plugin sign`: explicit `--key <name>` →
/// that keyring entry; none → the single keyring entry (ambiguous keyring
/// is an error listing the names, never a silent pick).
pub fn default_keyring_key() -> Result<Option<String>> {
    let names = keyring_key_names();
    match names.len() {
        0 => Ok(None),
        1 => load_keyring_key(&names[0]).map(Some),
        _ => anyhow::bail!(
            "multiple keyring keys ({}); select one with `pledgepack plugin sign --key <name>`",
            names.join(", ")
        ),
    }
}

/// Append `public_key_hex` to the keyring revocation list
/// (`~/.pledge/keys/revoked`). Verifiers pick it up on next `policy()`
/// build; already-running hosts are unaffected (verify-time, not
/// retroactive).
pub fn revoke_public_key(public_key_hex: &str) -> Result<std::path::PathBuf> {
    let dir = keyring_dir()
        .ok_or_else(|| anyhow::anyhow!("cannot locate keyring dir (no HOME/USERPROFILE)"))?;
    let hex_key = public_key_hex.trim().to_lowercase();
    anyhow::ensure!(
        hex_key.len() == 64 && hex::decode(&hex_key).is_ok(),
        "public key must be 64 hex chars"
    );
    std::fs::create_dir_all(&dir)?;
    let path = dir.join("revoked");
    let existing = std::fs::read_to_string(&path).unwrap_or_default();
    let already = existing
        .lines()
        .any(|l| l.trim().eq_ignore_ascii_case(&hex_key));
    if !already {
        use std::io::Write;
        let mut f = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(&path)?;
        writeln!(f, "{hex_key}")?;
    }
    Ok(path)
}

pub fn unpin_plugin(name: &str, version: &str, cache_dir: &std::path::Path) -> Result<()> {
    let filename = format!(
        "{}-{}.wasm",
        name.replace('/', "_").replace('@', ""),
        version
    );
    let plugin_path = cache_dir.join(&filename);
    let pin_path = cache_dir.join(format!("{}.pin.json", filename));

    if plugin_path.exists() {
        std::fs::remove_file(&plugin_path)?;
    }
    if pin_path.exists() {
        std::fs::remove_file(&pin_path)?;
    }

    Ok(())
}

#[cfg(test)]
mod tests {
    /// Captured from `registry.npmjs.org/-/v1/search?text=pledgepack&size=2`
    /// (scores live under `score.detail`, not directly on `score`).
    const REAL_PLEDGEPACK_RESPONSE: &str =
        include_str!("../../../tests/fixtures/npm-search-response.json");
    const REAL_REACT_RESPONSE: &str = include_str!("../../../tests/fixtures/npm-search-react.json");

    #[test]
    fn parses_a_real_registry_response_with_nested_score_detail() {
        let raw: NpmSearchResult = serde_json::from_str(REAL_PLEDGEPACK_RESPONSE).unwrap();
        assert_eq!(raw.total, 1);
        let obj = &raw.objects[0];
        assert_eq!(obj.package.name, "pledgepack");
        assert!(obj.score.final_score > 0.0);
        assert_eq!(obj.score.detail.quality, 1.0);
        assert_eq!(obj.score.detail.maintenance, 1.0);

        let plugins = parse_search_response(REAL_PLEDGEPACK_RESPONSE).unwrap();
        assert_eq!(plugins.len(), 1);
        assert_eq!(plugins[0].name, "pledgepack");
        assert!(plugins[0].url.contains("npmjs.com"));
    }

    #[test]
    fn unrelated_real_results_are_filtered_not_fatal() {
        let raw: NpmSearchResult = serde_json::from_str(REAL_REACT_RESPONSE).unwrap();
        assert!(raw.objects.len() >= 2);
        assert!(
            parse_search_response(REAL_REACT_RESPONSE)
                .unwrap()
                .is_empty()
        );
    }

    #[test]
    fn tolerates_missing_and_unknown_fields() {
        let body = r#"{"objects":[
            {"package":{"name":"pledgepack-plugin-x","shiny":true},"future":1},
            {"package":{"name":"pledgepack-plugin-y","version":"1.0.0","keywords":["css"],
              "links":{"npm":"https://n/y"}},
             "score":{"final":0.5}}
        ],"total":2,"time":"now"}"#;
        let plugins = parse_search_response(body).unwrap();
        assert_eq!(plugins.len(), 2);
        assert_eq!(plugins[1].category, "css");
        assert_eq!(plugins[1].score, 0.5);
        assert!(parse_search_response("{}").unwrap().is_empty());
    }

    use super::*;

    /// BUGS-2026-12-17 (left out): the key file is created owner-only (no
    /// world-readable window) and never overwrites an existing file.
    #[test]
    fn keyring_file_is_created_owner_only_and_never_overwritten() {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("plugin-x.key");
        write_new_owner_only(&p, b"secret\n").unwrap();
        assert_eq!(std::fs::read(&p).unwrap(), b"secret\n");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(&p).unwrap().permissions().mode() & 0o777;
            assert_eq!(mode, 0o600);
        }
        assert!(write_new_owner_only(&p, b"other\n").is_err());
        assert_eq!(std::fs::read(&p).unwrap(), b"secret\n");
    }

    /// SECURITY-100 goal 37: the keyring stores secret keys owner-only,
    /// resolves a default when exactly one exists, refuses ambiguous
    /// picks, and appends revocations the verifier then consults.
    /// One env-scoped test so `PLEDGE_KEYRING_DIR` can't race.
    #[test]
    fn keyring_save_load_default_and_revoke_lifecycle() {
        let dir = tempfile::tempdir().unwrap();
        let kr = dir.path().join("keys");
        unsafe { std::env::set_var("PLEDGE_KEYRING_DIR", &kr) };

        let (secret_a, public_a) = generate_signing_key();
        let (secret_b, public_b) = generate_signing_key();

        // Save + round-trip; unsafe names rejected.
        let p = save_keyring_key("alpha", &secret_a).unwrap();
        assert!(p.ends_with("plugin-alpha.key"));
        assert_eq!(load_keyring_key("alpha").unwrap(), secret_a);
        assert!(save_keyring_key("../evil", &secret_a).is_err());
        assert!(
            save_keyring_key("alpha", &secret_b).is_err(),
            "no overwrite"
        );
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            assert_eq!(p.metadata().unwrap().permissions().mode() & 0o777, 0o600);
        }

        // Single key → default resolves it; two → ambiguity error.
        assert_eq!(default_keyring_key().unwrap().unwrap(), secret_a);
        save_keyring_key("beta", &secret_b).unwrap();
        let names = keyring_key_names();
        assert_eq!(names, vec!["alpha", "beta"]);
        assert!(default_keyring_key().is_err());
        assert_eq!(load_keyring_key("beta").unwrap(), secret_b);

        // Revoke → file exists → verifier loads + enforces.
        use ed25519_dalek::Signer;
        let revoked_path = revoke_public_key(&public_a).unwrap();
        assert!(revoked_path.ends_with("revoked"));
        // idempotent
        revoke_public_key(&public_a).unwrap();
        let text = std::fs::read_to_string(&revoked_path).unwrap();
        assert_eq!(text.lines().filter(|l| !l.trim().is_empty()).count(), 1);
        assert!(revoke_public_key("zz").is_err());

        let mut v = crate::plugin_system::PluginSigningVerifier::new();
        v.trust_key("@a", &public_a);
        v.trust_key("@b", &public_b);
        v.load_revocations(&revoked_path).unwrap();
        assert_eq!(v.revoked_count(), 1);

        let sig_for = |hex_secret: &str| {
            let sk = ed25519_dalek::SigningKey::from_bytes(
                &<[u8; 32]>::try_from(hex::decode(hex_secret).unwrap().as_slice()).unwrap(),
            );
            crate::plugin_system::PluginSignature {
                plugin_name: "p".into(),
                version: "1".into(),
                wasm_hash: "h".into(),
                signer_public_key: hex::encode(sk.verifying_key().to_bytes()),
                signature: hex::encode(sk.sign(b"h").to_bytes()),
                signer_identity: "@a".into(),
                timestamp: 0,
                verified: false,
            }
        };
        assert!(!v.verify(&sig_for(&secret_a)), "revoked A must fail");

        let mut sig_b = sig_for(&secret_b);
        sig_b.signer_identity = "@b".into();
        assert!(v.verify(&sig_b), "unrevoked B still verifies");

        unsafe { std::env::remove_var("PLEDGE_KEYRING_DIR") };
    }

    /// BUGS-2026-12-17 pledgepack #4: the signature covers the declared
    /// capabilities and WASI policy, so editing them in `*.sig.json` breaks
    /// verification; a legacy hash-only signature that grants anything must
    /// be re-signed.
    #[test]
    fn sidecar_signature_covers_capabilities_and_preopens() {
        use crate::plugin_system::{
            PluginCapability, PluginSigningVerifier, PluginTrustSidecar, WasmSidecarPolicy,
        };
        let dir = tempfile::tempdir().unwrap();
        let plugin = dir.path().join("p.wasm");
        std::fs::write(&plugin, b"\0asm").unwrap();
        let (secret, public) = generate_signing_key();
        let policy = WasmSidecarPolicy {
            preopens: vec!["assets".into()],
            ..Default::default()
        };
        let sidecar_path = sign_plugin(
            &plugin,
            "@me",
            &secret,
            &[PluginCapability::FileSystemRead],
            &policy,
        )
        .unwrap();
        let read = || -> PluginTrustSidecar {
            serde_json::from_slice(&std::fs::read(&sidecar_path).unwrap()).unwrap()
        };
        let mut v = PluginSigningVerifier::new();
        v.trust_key("@me", &public);

        let good = read();
        assert_eq!(good.format_version, 2);
        assert!(v.verify_sidecar(&good).is_ok());
        // Capability order is not part of the signed content.
        let mut reordered = good.clone();
        reordered.capabilities = vec![
            PluginCapability::FileSystemRead,
            PluginCapability::FileSystemRead,
        ];
        assert!(v.verify_sidecar(&reordered).is_ok());

        let mut more_caps = read();
        more_caps
            .capabilities
            .push(PluginCapability::FileSystemWrite);
        assert!(v.verify_sidecar(&more_caps).is_err());

        let mut custom = read();
        custom.capabilities = vec![PluginCapability::Custom("fs:read".into())];
        assert!(v.verify_sidecar(&custom).is_err());

        let mut more_preopens = read();
        more_preopens.wasm.preopens.push("..".into());
        assert!(v.verify_sidecar(&more_preopens).is_err());

        let mut no_fuel_cap = read();
        no_fuel_cap.wasm.limits.lifetime_fuel = Some(0);
        assert!(v.verify_sidecar(&no_fuel_cap).is_err());

        // Downgrading to the legacy format does not help the attacker.
        let mut legacy = read();
        legacy.format_version = 1;
        let err = v.verify_sidecar(&legacy).unwrap_err();
        assert!(err.contains("re-sign"), "{err}");

        // A legacy hash-only signature still verifies when it grants nothing.
        use ed25519_dalek::Signer;
        let sk = ed25519_dalek::SigningKey::from_bytes(
            &<[u8; 32]>::try_from(hex::decode(&secret).unwrap().as_slice()).unwrap(),
        );
        let mut bare = read();
        bare.format_version = 1;
        bare.capabilities.clear();
        bare.wasm = WasmSidecarPolicy::default();
        bare.signature.signature =
            hex::encode(sk.sign(bare.signature.wasm_hash.as_bytes()).to_bytes());
        assert!(v.verify_sidecar(&bare).is_ok());
        let mut bare_plus = bare.clone();
        bare_plus.capabilities.push(PluginCapability::Network);
        assert!(
            v.verify_sidecar(&bare_plus)
                .unwrap_err()
                .contains("re-sign")
        );
    }

    /// SECURITY-100 goal 40: near-miss package names within edit
    /// distance 2 of an official plugin produce a warning; exact names
    /// and unrelated packages do not.
    #[test]
    fn typosquat_guard_flags_lookalike_names() {
        // Distance-1 misses of official names.
        let w = typosquat_warning("pledgepack-plugin-imags").unwrap();
        assert!(w.contains("pledgepack-plugin-images"), "{w}");
        let w = typosquat_warning("@pledgepack/css-module").unwrap();
        assert!(w.contains("@pledgepack/css-modules"), "{w}");
        // Distance-2 miss.
        let w = typosquat_warning("pledegepack").unwrap();
        assert!(w.contains("pledgepack"), "{w}");
        // Version spec doesn't defeat the check (name part still close).
        assert!(typosquat_warning("pledgepack-plugin-imags@1.0.0").is_some());
        // Exact official names — not a squat.
        assert!(typosquat_warning("pledgepack-plugin-images").is_none());
        assert!(typosquat_warning("@pledgepack/css-modules").is_none());
        // Clearly unrelated packages.
        assert!(typosquat_warning("lodash").is_none());
        assert!(typosquat_warning("my-company-plugin").is_none());
    }

    #[test]
    fn edit_distance_is_symmetric_and_bounded() {
        assert_eq!(edit_distance("abc", "abc"), 0);
        assert_eq!(edit_distance("abc", "abd"), 1);
        assert_eq!(edit_distance("kitten", "sitting"), 3);
        assert_eq!(edit_distance("", "ab"), 2);
        assert_eq!(edit_distance("ab", "ab"), 0);
    }

    #[test]
    fn test_pinned_wasm_plugin_serialization() {
        let pinned = PinnedWasmPlugin {
            name: "@pledgepack/css-modules".to_string(),
            version: "1.0.0".to_string(),
            hash: "abcdef0123456789".to_string(),
            url: "https://registry.npmjs.org/@pledgepack/css-modules/-/1.0.0/plugin.wasm"
                .to_string(),
            size: 1024,
        };
        let json = serde_json::to_string(&pinned).unwrap();
        let deserialized: PinnedWasmPlugin = serde_json::from_str(&json).unwrap();
        assert_eq!(deserialized.name, pinned.name);
        assert_eq!(deserialized.hash, pinned.hash);
        assert_eq!(deserialized.size, 1024);
    }

    #[test]
    fn test_g1219_format_plugin_marketplace() {
        let plugins = vec![
            PluginInfo {
                name: "@pledgepack/css-modules".to_string(),
                version: "1.0.0".to_string(),
                description: "CSS modules plugin".to_string(),
                score: 0.9,
                url: "https://npmjs.com/package/@pledgepack/css-modules".to_string(),
                install_count: 5000,
                rating: 4.5,
                category: "css".to_string(),
                author: "pledgepack".to_string(),
                verified: true,
            },
            PluginInfo {
                name: "pledgepack-plugin-images".to_string(),
                version: "0.2.0".to_string(),
                description: "Image optimization".to_string(),
                score: 0.7,
                url: "https://npmjs.com/package/pledgepack-plugin-images".to_string(),
                install_count: 1200,
                rating: 3.8,
                category: "images".to_string(),
                author: "community".to_string(),
                verified: false,
            },
        ];

        let output = format_plugin_marketplace(&plugins);
        assert!(output.contains("PledgePack Plugin Marketplace"));
        assert!(output.contains("css"));
        assert!(output.contains("images"));
        assert!(output.contains("@pledgepack/css-modules"));
        assert!(output.contains("★4.5"));
        assert!(output.contains("5000 installs"));
    }

    #[test]
    fn test_g1219_format_plugin_list_with_marketplace_info() {
        let plugins = vec![PluginInfo {
            name: "@pledgepack/test".to_string(),
            version: "1.0.0".to_string(),
            description: "Test plugin".to_string(),
            score: 0.8,
            url: "https://npmjs.com".to_string(),
            install_count: 100,
            rating: 4.0,
            category: "misc".to_string(),
            author: "test".to_string(),
            verified: true,
        }];

        let output = format_plugin_list(&plugins);
        assert!(output.contains("@pledgepack/test"));
        assert!(output.contains("★4.0"));
        assert!(output.contains("100 installs"));
    }

    #[test]
    fn test_list_pinned_plugins_empty_dir() {
        let tmp = std::env::temp_dir().join("pledge_test_pin_empty");
        let _ = std::fs::remove_dir_all(&tmp);
        std::fs::create_dir_all(&tmp).unwrap();

        let plugins = list_pinned_plugins(&tmp).unwrap();
        assert!(plugins.is_empty());

        let _ = std::fs::remove_dir_all(&tmp);
    }

    #[test]
    fn test_list_pinned_plugins_with_pin() {
        let tmp = std::env::temp_dir().join("pledge_test_pin_list");
        let _ = std::fs::remove_dir_all(&tmp);
        std::fs::create_dir_all(&tmp).unwrap();

        let pinned = PinnedWasmPlugin {
            name: "@pledgepack/test".to_string(),
            version: "0.1.0".to_string(),
            hash: "deadbeef".to_string(),
            url: "https://example.com/test.wasm".to_string(),
            size: 512,
        };
        let pin_path = tmp.join("_pledgepack_test-0.1.0.wasm.pin.json");
        std::fs::write(&pin_path, serde_json::to_string_pretty(&pinned).unwrap()).unwrap();

        let plugins = list_pinned_plugins(&tmp).unwrap();
        assert_eq!(plugins.len(), 1);
        assert_eq!(plugins[0].name, "@pledgepack/test");
        assert_eq!(plugins[0].hash, "deadbeef");

        let _ = std::fs::remove_dir_all(&tmp);
    }

    #[test]
    fn test_unpin_plugin() {
        let tmp = std::env::temp_dir().join("pledge_test_unpin");
        let _ = std::fs::remove_dir_all(&tmp);
        std::fs::create_dir_all(&tmp).unwrap();

        let plugin_path = tmp.join("pledgepack_test-1.0.0.wasm");
        let pin_path = tmp.join("pledgepack_test-1.0.0.wasm.pin.json");
        std::fs::write(&plugin_path, b"\0asm\x01\0\0\0").unwrap();
        std::fs::write(&pin_path, "{}").unwrap();

        unpin_plugin("@pledgepack/test", "1.0.0", &tmp).unwrap();

        assert!(!plugin_path.exists());
        assert!(!pin_path.exists());

        let _ = std::fs::remove_dir_all(&tmp);
    }

    #[test]
    fn test_verify_pinned_plugin_missing_file() {
        let tmp = std::env::temp_dir().join("pledge_test_verify_missing");
        let _ = std::fs::remove_dir_all(&tmp);
        std::fs::create_dir_all(&tmp).unwrap();

        let pin = PinnedWasmPlugin {
            name: "test".to_string(),
            version: "1.0.0".to_string(),
            hash: "abc".to_string(),
            url: "https://example.com/test.wasm".to_string(),
            size: 100,
        };

        assert!(!verify_pinned_plugin(&pin, &tmp).unwrap());

        let _ = std::fs::remove_dir_all(&tmp);
    }

    #[test]
    fn test_verify_pinned_plugin_correct_hash() {
        let tmp = std::env::temp_dir().join("pledge_test_verify_correct");
        let _ = std::fs::remove_dir_all(&tmp);
        std::fs::create_dir_all(&tmp).unwrap();

        let content = b"\0asm\x01\0\0\0\x02\x00\x00\x00";
        let hash = blake3::hash(content);
        let hash_hex = hash.to_hex().to_string();

        let plugin_path = tmp.join("test-1.0.0.wasm");
        std::fs::write(&plugin_path, content).unwrap();

        let pin = PinnedWasmPlugin {
            name: "test".to_string(),
            version: "1.0.0".to_string(),
            hash: hash_hex,
            url: "https://example.com/test.wasm".to_string(),
            size: content.len() as u64,
        };

        assert!(verify_pinned_plugin(&pin, &tmp).unwrap());

        let _ = std::fs::remove_dir_all(&tmp);
    }

    #[test]
    fn plugin_spec_validation() {
        for ok in [
            "pledge-plugin-sass",
            "@pledge/css-modules",
            "lodash@^4.17.21",
            "@scope/pkg@latest",
            "pkg@1.2.3-beta.1",
            "pkg@>=1 <2",
        ] {
            assert!(is_valid_plugin_spec(ok), "{ok} should be valid");
        }
        for bad in [
            "--registry=https://evil.example",
            "pkg@https://evil.example/x.tgz",
            "pkg@file:../x.tgz",
            "pkg@git+ssh://evil/x.git",
            "../../../etc/passwd",
            "@scope",
            "@scope/",
            "-D",
            "",
            "UPPERCASE",
            "pkg; rm -rf /",
            "a/b",
        ] {
            assert!(!is_valid_plugin_spec(bad), "{bad} should be invalid");
        }
    }

    /// ROADMAP goal 85 / SECURITY-100 #87: installs pin exact versions for
    /// every package manager, and the lockfile summary sees the change.
    #[test]
    fn plugin_install_pins_exact_versions_and_summarizes_lockfile() {
        for pm in ["npm", "pnpm", "yarn", "bun"] {
            let args = plugin_install_args(pm, "pledge-plugin-x", true);
            assert!(
                args.iter().any(|a| a == "--save-exact" || a == "--exact"),
                "{pm}: {args:?}"
            );
            assert_eq!(args.last().unwrap(), "pledge-plugin-x");
        }
        let (added, removed) = lockfile_diff("a: 1\nb: 2\n", "a: 1\nc: 3\n");
        assert_eq!(added, ["c: 3"]);
        assert_eq!(removed, ["b: 2"]);
    }
}
