//! PledgeStack build policy (input) and build diagnostics (output).
//!
//! CONTRACT.md §3 and §4 (cross-repo interface v2), extended by
//! CONTRACT-V3.md §2 (policy v2: `entries`, `server`, transfer-size budgets,
//! `strict_dynamic`, output secret scan, `integrity`, `dev`) and §3
//! (diagnostics v2: `file`, `line`, `column`, `frame`, `package`, `host`,
//! `docs`). A v1 policy keeps the 0.5.0 behaviour exactly. pledgejs writes
//! `.pledge/build-policy.json` and passes `--policy <path>`; pledgepack
//! validates it (PP-POL-001), runs the graph checks in [`crate::policy_graph`]
//! and writes `.pledge/build-diagnostics.json`. Any error-severity diagnostic
//! makes the CLI exit with [`DIAGNOSTICS_EXIT_CODE`].

use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::Mutex;

/// Original `build-policy.json` `schema_version` (CONTRACT v2), still accepted.
pub const BUILD_POLICY_SCHEMA_VERSION: u32 = 1;
/// Policy `schema_version` of CONTRACT-V3 §2.
pub const BUILD_POLICY_SCHEMA_VERSION_V2: u32 = 2;
/// `build-diagnostics.json` `schema_version` written for a v1 policy.
pub const DIAGNOSTICS_SCHEMA_VERSION: u32 = 1;
/// `build-diagnostics.json` `schema_version` written for a v2 policy (CONTRACT-V3 §3).
pub const DIAGNOSTICS_SCHEMA_VERSION_V2: u32 = 2;
/// Top-level keys only a v2 policy may use.
const V2_ONLY_KEYS: &[&str] = &["entries", "server", "integrity", "dev", "chunk_imports"];
/// Process exit code when any error-severity diagnostic was produced.
pub const DIAGNOSTICS_EXIT_CODE: i32 = 3;
/// Project-relative location of the diagnostics file.
pub const DIAGNOSTICS_REL_PATH: &str = ".pledge/build-diagnostics.json";

/// Diagnostic codes (CONTRACT §4).
pub mod codes {
    pub const CAPABILITY: &str = "PP-CAP-001";
    pub const SECRET_MODULE: &str = "PP-SEC-001";
    pub const SECRET_ENV: &str = "PP-SEC-002";
    pub const BOUNDARY: &str = "PP-BND-001";
    pub const BUDGET: &str = "PP-BUD-001";
    pub const CSP_INLINE: &str = "PP-CSP-001";
    pub const POLICY: &str = "PP-POL-001";
    /// CONTRACT-V3 §3: a secret-looking token in an emitted client file.
    pub const SECRET_OUTPUT: &str = "PP-SEC-003";
    /// CONTRACT-V3 §3: a `node_modules` package does not match the lockfile.
    pub const INTEGRITY: &str = "PP-INT-001";
    /// CONTRACT-V3 §3: invalid or missing entry in `entries` / `server.entries`.
    pub const ENTRY: &str = "PP-ENT-001";
    /// CONTRACT-V3 §3: a client entry reaches a server-only entry module.
    pub const SERVER_ENTRY_IN_CLIENT: &str = "PP-BND-002";

    /// Every code pledgepack can emit (docs/diagnostics/<code>.md each).
    pub const ALL: &[&str] = &[
        CAPABILITY,
        SECRET_MODULE,
        SECRET_ENV,
        SECRET_OUTPUT,
        BOUNDARY,
        SERVER_ENTRY_IN_CLIENT,
        BUDGET,
        CSP_INLINE,
        POLICY,
        INTEGRITY,
        ENTRY,
    ];
}

/// Keys that must never appear anywhere in a policy document.
const PROTOTYPE_KEYS: &[&str] = &["__proto__", "constructor", "prototype"];

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "lowercase")]
pub enum PolicyMode {
    #[default]
    Standard,
    Strict,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
#[serde(default)]
pub struct ServerOnlyPolicy {
    pub markers: Vec<String>,
    pub patterns: Vec<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(default)]
pub struct SecretsPolicy {
    pub markers: Vec<String>,
    pub public_env_prefix: String,
    /// v2: scan every emitted client file for secret-looking tokens (PP-SEC-003).
    #[serde(skip_serializing_if = "is_false")]
    pub scan_output: bool,
}

impl Default for SecretsPolicy {
    fn default() -> Self {
        Self {
            markers: Vec::new(),
            public_env_prefix: "PUBLIC_".into(),
            scan_output: false,
        }
    }
}

fn is_false(b: &bool) -> bool {
    !*b
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
#[serde(default)]
pub struct CapabilitiesPolicy {
    /// Project-relative glob → granted capabilities.
    pub modules: BTreeMap<String, Vec<String>>,
    /// npm package name → granted capabilities.
    pub packages: BTreeMap<String, Vec<String>>,
    pub default_app: Vec<String>,
    pub default_package: Vec<String>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
#[serde(default)]
pub struct JsBudgets {
    /// v2: what the budget counts (`raw`, the v1 behaviour, `gzip` or `brotli`).
    pub measure: BudgetMeasure,
    /// Default per-route JS budget in bytes (`None` = no budget).
    pub default: Option<u64>,
    /// Route path → budget in bytes.
    pub routes: BTreeMap<String, u64>,
}

/// `js_budgets.measure` (CONTRACT-V3 §2).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "lowercase")]
pub enum BudgetMeasure {
    #[default]
    Raw,
    Gzip,
    Brotli,
}

impl BudgetMeasure {
    pub fn as_str(self) -> &'static str {
        match self {
            BudgetMeasure::Raw => "raw",
            BudgetMeasure::Gzip => "gzip",
            BudgetMeasure::Brotli => "brotli",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "lowercase")]
pub enum InlineScripts {
    #[default]
    Forbid,
    Hash,
    Allow,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(default)]
pub struct CspPolicy {
    pub inline_scripts: InlineScripts,
    pub trusted_types_policies: Vec<String>,
    /// v2: emit a loader that works under `'strict-dynamic'` (PP-177).
    #[serde(skip_serializing_if = "is_false")]
    pub strict_dynamic: bool,
}

impl Default for CspPolicy {
    fn default() -> Self {
        Self {
            inline_scripts: InlineScripts::Forbid,
            trusted_types_policies: vec!["pledge".into(), "pledge#hmr".into()],
            strict_dynamic: false,
        }
    }
}

/// `entries[].kind` (CONTRACT-V3 §2).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, PartialOrd, Ord, Hash)]
#[serde(rename_all = "lowercase")]
pub enum EntryKind {
    /// Loaded on every page that has any island or route entry.
    Runtime,
    /// Route-level hydration for the listed routes.
    Route,
    /// One interactive component, hydrated on its own.
    Island,
}

impl EntryKind {
    pub fn as_str(self) -> &'static str {
        match self {
            EntryKind::Runtime => "runtime",
            EntryKind::Route => "route",
            EntryKind::Island => "island",
        }
    }
}

/// One client entry of a v2 policy.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PolicyEntry {
    pub id: String,
    pub kind: EntryKind,
    /// Project-relative entry file (POSIX separators).
    pub file: String,
    /// Routes this entry hydrates (route / island kinds).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub routes: Vec<String>,
}

/// One server entry of a v2 policy.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ServerEntry {
    pub id: String,
    pub file: String,
}

/// `server.externals`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct ExternalsPolicy {
    /// Keep packages with native addons or install scripts external.
    pub auto: bool,
    /// More packages that always stay external.
    pub always: Vec<String>,
}

impl Default for ExternalsPolicy {
    fn default() -> Self {
        Self {
            auto: true,
            always: Vec::new(),
        }
    }
}

/// `server` block of a v2 policy (CONTRACT-V3 §2, §4).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct ServerPolicy {
    pub entries: Vec<ServerEntry>,
    /// Node target, `node<major>`.
    pub target: String,
    pub externals: ExternalsPolicy,
}

impl Default for ServerPolicy {
    fn default() -> Self {
        Self {
            entries: Vec::new(),
            target: "node20".into(),
            externals: ExternalsPolicy::default(),
        }
    }
}

/// `integrity.node_modules` (CONTRACT-V3 §2, PP-INT-001).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "lowercase")]
pub enum IntegrityMode {
    #[default]
    Off,
    Warn,
    Error,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct IntegrityPolicy {
    pub node_modules: IntegrityMode,
}

/// `dev` block of a v2 policy (CONTRACT-V3 §6).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct DevPolicy {
    pub live_diagnostics: bool,
    pub allowed_hosts: Vec<String>,
    pub fast_refresh: bool,
}

impl Default for DevPolicy {
    fn default() -> Self {
        Self {
            live_diagnostics: false,
            allowed_hosts: vec!["localhost".into(), "127.0.0.1".into()],
            fast_refresh: false,
        }
    }
}

/// `build-policy.json` (CONTRACT §3).
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct BuildPolicy {
    pub schema_version: u32,
    #[serde(default)]
    pub mode: PolicyMode,
    #[serde(default = "default_framework")]
    pub framework: String,
    #[serde(default)]
    pub client_entries: Vec<String>,
    #[serde(default)]
    pub server_only: ServerOnlyPolicy,
    #[serde(default)]
    pub secrets: SecretsPolicy,
    #[serde(default)]
    pub capabilities: CapabilitiesPolicy,
    #[serde(default)]
    pub js_budgets: JsBudgets,
    #[serde(default)]
    pub csp: CspPolicy,
    #[serde(default = "default_sri")]
    pub sri: String,
    #[serde(default = "default_true")]
    pub reproducible: bool,
    // ── v2 (CONTRACT-V3 §2) ────────────────────────────────────────────
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub entries: Vec<PolicyEntry>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub server: Option<ServerPolicy>,
    #[serde(default)]
    pub integrity: IntegrityPolicy,
    #[serde(default)]
    pub dev: DevPolicy,
    /// How client chunks import each other (ROADMAP-2 goal 123; additive,
    /// CONTRACT-NOTES 2026-12-12): `relative` (`./x.<hash>.js`, the
    /// default) or `import_map` (`@pp-chunk/x`, mapped by the manifest's
    /// `import_map`, so a chunk's hash does not change when only a chunk it
    /// imports changes).
    #[serde(default, skip_serializing_if = "ChunkImports::is_relative")]
    pub chunk_imports: ChunkImports,
}

/// `chunk_imports` of a v2 policy.
#[derive(Debug, Clone, Copy, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum ChunkImports {
    #[default]
    Relative,
    ImportMap,
}

impl ChunkImports {
    pub fn is_relative(&self) -> bool {
        *self == ChunkImports::Relative
    }
}

fn default_framework() -> String {
    "pledgestack".into()
}
fn default_sri() -> String {
    "sha384".into()
}
fn default_true() -> bool {
    true
}

impl BuildPolicy {
    /// Parse and validate a policy document. Every failure is a
    /// [`codes::POLICY`] (or, for `entries`, [`codes::ENTRY`]) diagnostic
    /// message; see [`BuildPolicy::parse_diagnostic`] for the code.
    pub fn parse(text: &str) -> Result<Self, String> {
        Self::parse_diagnostic(text).map_err(|d| d.message)
    }

    /// [`BuildPolicy::parse`] returning the failure as a diagnostic with
    /// the right code (PP-POL-001 or PP-ENT-001).
    // The diagnostic is the error payload callers write out as is; it is
    // built once per failed build, so its size does not matter.
    #[allow(clippy::result_large_err)]
    pub fn parse_diagnostic(text: &str) -> Result<Self, Diagnostic> {
        let pol = |m: String| Diagnostic::new(codes::POLICY, Severity::Error, m);
        let value: serde_json::Value = serde_json::from_str(text)
            .map_err(|e| pol(format!("build policy is not valid JSON: {e}")))?;
        let obj = value
            .as_object()
            .ok_or_else(|| pol("build policy must be a JSON object".to_string()))?;
        if let Some(path) = find_prototype_key(&value, "$") {
            return Err(pol(format!(
                "build policy contains a forbidden prototype key at {path}"
            )));
        }
        let version = match obj.get("schema_version").and_then(|v| v.as_u64()) {
            Some(v)
                if v == BUILD_POLICY_SCHEMA_VERSION as u64
                    || v == BUILD_POLICY_SCHEMA_VERSION_V2 as u64 =>
            {
                v as u32
            }
            Some(v) => {
                return Err(pol(format!(
                    "unsupported build policy schema_version {v} (this pledgepack supports {BUILD_POLICY_SCHEMA_VERSION} and {BUILD_POLICY_SCHEMA_VERSION_V2})"
                )));
            }
            None => {
                return Err(pol(
                    "build policy is missing an integer schema_version".into()
                ));
            }
        };
        if version == BUILD_POLICY_SCHEMA_VERSION
            && let Some(k) = V2_ONLY_KEYS.iter().find(|k| obj.contains_key(**k))
        {
            return Err(pol(format!(
                "invalid build policy: unknown field `{k}` (it needs schema_version {BUILD_POLICY_SCHEMA_VERSION_V2})"
            )));
        }
        // `entries` shape errors are PP-ENT-001, not PP-POL-001.
        let ent = |m: String| Diagnostic::new(codes::ENTRY, Severity::Error, m);
        if let Some(e) = obj.get("entries") {
            serde_json::from_value::<Vec<PolicyEntry>>(e.clone())
                .map_err(|e| ent(format!("invalid build policy entries: {e}")))?;
        }
        if let Some(e) = obj.get("server").and_then(|s| s.get("entries")) {
            serde_json::from_value::<Vec<ServerEntry>>(e.clone())
                .map_err(|e| ent(format!("invalid build policy server.entries: {e}")))?;
        }
        let mut policy: BuildPolicy = serde_json::from_value(value.clone())
            .map_err(|e| pol(format!("invalid build policy: {e}")))?;
        if version == BUILD_POLICY_SCHEMA_VERSION {
            // A v1 policy behaves exactly as in 0.5.0: nested v2 keys were
            // ignored there, so they are ignored here.
            policy.js_budgets.measure = BudgetMeasure::Raw;
            policy.csp.strict_dynamic = false;
            policy.secrets.scan_output = false;
        }
        policy.validate().map_err(pol)?;
        policy.validate_entries().map_err(ent)?;
        Ok(policy)
    }

    /// Read and parse a policy file.
    pub fn load(path: &Path) -> Result<Self, String> {
        // Cache parsed policies by path + mtime to speed up repeated loads
        // (e.g. dev server live diagnostics re-runs). Goal: faster policy load.
        static POLICY_CACHE: Mutex<HashMap<(PathBuf, u64), BuildPolicy>> = Mutex::new(HashMap::new());
        let metadata = std::fs::metadata(path).ok();
        let mtime = metadata.as_ref().and_then(|m| m.modified().ok()).and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok()).map(|d| d.as_secs()).unwrap_or(0);
        let key = (path.to_path_buf(), mtime);
        {
            let cache = POLICY_CACHE.lock().ok();
            if let Some(cache) = cache {
                if let Some(p) = cache.get(&key) {
                    return Ok(p.clone());
                }
            }
        }
        let text = std::fs::read_to_string(path).map_err(|e| {
            format!(
                "cannot read build policy {}: {e}",
                crate::display_path(path)
            )
        })?;
        let policy = Self::parse(&text)?;
        {
            let cache = POLICY_CACHE.lock().ok();
            if let Some(cache) = cache {
                cache.insert(key, policy.clone());
            }
        }
        Ok(policy)
    }

    fn validate(&self) -> Result<(), String> {
        if self.framework != "pledgestack" {
            return Err(format!(
                "build policy framework must be \"pledgestack\", got {:?}",
                self.framework
            ));
        }
        if !matches!(self.sri.as_str(), "sha256" | "sha384" | "sha512") {
            return Err(format!(
                "build policy sri must be sha256, sha384 or sha512, got {:?}",
                self.sri
            ));
        }
        let globs = self
            .client_entries
            .iter()
            .chain(self.server_only.patterns.iter())
            .chain(self.capabilities.modules.keys());
        for g in globs {
            if g.contains('\\') || is_absolute_on_any_os(g) || g.split('/').any(|s| s == "..") {
                return Err(format!(
                    "build policy glob {g:?} must be project-relative with POSIX separators"
                ));
            }
            globset::Glob::new(g)
                .map_err(|e| format!("invalid glob {g:?} in build policy: {e}"))?;
        }
        let caps = self
            .capabilities
            .modules
            .values()
            .chain(self.capabilities.packages.values())
            .flatten()
            .chain(self.capabilities.default_app.iter())
            .chain(self.capabilities.default_package.iter());
        for c in caps {
            if !KNOWN_CAPABILITIES.contains(&capability_name(c)) {
                return Err(format!(
                    "unknown capability {c:?} in build policy (known: {})",
                    KNOWN_CAPABILITIES.join(", ")
                ));
            }
        }
        if self.secrets.public_env_prefix.is_empty() {
            return Err("secrets.public_env_prefix must not be empty".into());
        }
        Ok(())
    }

    /// `entries` / `server.entries` rules (PP-ENT-001). File existence is
    /// checked at build time by [`BuildPolicy::missing_entry_files`].
    fn validate_entries(&self) -> Result<(), String> {
        let mut ids = std::collections::BTreeSet::new();
        let server: &[ServerEntry] = self
            .server
            .as_ref()
            .map(|s| s.entries.as_slice())
            .unwrap_or(&[]);
        let all = self
            .entries
            .iter()
            .map(|e| (e.id.as_str(), e.file.as_str()))
            .chain(server.iter().map(|e| (e.id.as_str(), e.file.as_str())));
        for (id, file) in all {
            if id.trim().is_empty() {
                return Err("entry with an empty id".into());
            }
            if !ids.insert(id) {
                return Err(format!("duplicate entry id {id:?}"));
            }
            if file.is_empty()
                || file.contains('\\')
                || is_absolute_on_any_os(file)
                || file.split('/').any(|s| s == "..")
            {
                return Err(format!(
                    "entry {id:?} file {file:?} must be project-relative with POSIX separators"
                ));
            }
        }
        for e in &self.entries {
            if e.kind == EntryKind::Route && e.routes.is_empty() {
                return Err(format!("route entry {:?} lists no routes", e.id));
            }
            if let Some(r) = e.routes.iter().find(|r| !r.starts_with('/')) {
                return Err(format!(
                    "entry {:?} route {r:?} must start with \"/\"",
                    e.id
                ));
            }
        }
        if let Some(s) = &self.server {
            let t = s.target.strip_prefix("node").unwrap_or("");
            if t.parse::<u32>().map(|v| v < 14).unwrap_or(true) {
                return Err(format!(
                    "server.target must be node<major> with major >= 14, got {:?}",
                    s.target
                ));
            }
        }
        Ok(())
    }

    /// `true` for a CONTRACT-V3 (schema_version 2) policy.
    pub fn is_v2(&self) -> bool {
        self.schema_version >= BUILD_POLICY_SCHEMA_VERSION_V2
    }

    /// Diagnostics `schema_version` to write for this policy.
    pub fn diagnostics_version(&self) -> u32 {
        if self.is_v2() {
            DIAGNOSTICS_SCHEMA_VERSION_V2
        } else {
            DIAGNOSTICS_SCHEMA_VERSION
        }
    }

    /// Server entries (empty without a `server` block).
    pub fn server_entries(&self) -> &[ServerEntry] {
        self.server
            .as_ref()
            .map(|s| s.entries.as_slice())
            .unwrap_or(&[])
    }

    /// PP-ENT-001 diagnostics for entry files that do not exist under `root`.
    pub fn missing_entry_files(&self, root: &Path) -> Vec<Diagnostic> {
        let client = self
            .entries
            .iter()
            .map(|e| (e.id.as_str(), e.file.as_str()));
        let server = self
            .server_entries()
            .iter()
            .map(|e| (e.id.as_str(), e.file.as_str()));
        client
            .chain(server)
            .filter(|(_, f)| !root.join(f).is_file())
            .map(|(id, f)| {
                let mut d = Diagnostic::new(
                    codes::ENTRY,
                    Severity::Error,
                    format!("entry {id:?}: file {f} does not exist"),
                );
                d.module = Some(f.to_string());
                d.file = Some(f.to_string());
                d
            })
            .collect()
    }

    /// `true` in `mode: "strict"`: budget and CSP warnings become errors.
    pub fn is_strict(&self) -> bool {
        self.mode == PolicyMode::Strict
    }

    /// Severity for diagnostics that are "warning (error in strict)".
    pub fn soft_severity(&self) -> Severity {
        if self.is_strict() {
            Severity::Error
        } else {
            Severity::Warning
        }
    }

    /// Budget for a route path, if any.
    pub fn budget_for(&self, route: &str) -> Option<u64> {
        self.js_budgets
            .routes
            .get(route)
            .copied()
            .or(self.js_budgets.default)
    }
}

/// Capability names from the CONTRACT §3 vocabulary.
pub const KNOWN_CAPABILITIES: &[&str] = &["fs", "net", "process", "env", "eval", "db"];

/// `fs:read:./uploads` → `fs`. pledgepack checks only the name at build time.
pub fn capability_name(cap: &str) -> &str {
    cap.split(':').next().unwrap_or(cap)
}

pub fn find_prototype_key(v: &serde_json::Value, path: &str) -> Option<String> {
    match v {
        serde_json::Value::Object(map) => {
            for (k, child) in map {
                if PROTOTYPE_KEYS.contains(&k.as_str()) {
                    return Some(format!("{path}.{k}"));
                }
                if let Some(p) = find_prototype_key(child, &format!("{path}.{k}")) {
                    return Some(p);
                }
            }
            None
        }
        serde_json::Value::Array(items) => items
            .iter()
            .enumerate()
            .find_map(|(i, c)| find_prototype_key(c, &format!("{path}[{i}]"))),
        _ => None,
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, PartialOrd, Ord)]
#[serde(rename_all = "lowercase")]
pub enum Severity {
    Warning,
    Error,
}

/// One entry of `build-diagnostics.json` (CONTRACT §4).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Diagnostic {
    pub code: String,
    pub severity: Severity,
    pub message: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub module: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub capability: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub import_chain: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub route: Option<String>,
    // ── diagnostics v2 (CONTRACT-V3 §3) ───────────────────────────────
    /// Project-relative file the problem is in.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub file: Option<String>,
    /// 1-based line.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub line: Option<u32>,
    /// 1-based column.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub column: Option<u32>,
    /// Code frame (`  11 | …\n> 12 | …\n     |     ^`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub frame: Option<String>,
    /// npm package the problem is in.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub package: Option<String>,
    /// Host a `net` capability reaches.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub host: Option<String>,
    /// Docs key: the code (`docs/diagnostics/<code>.md`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub docs: Option<String>,
}

impl Diagnostic {
    pub fn new(code: &str, severity: Severity, message: impl Into<String>) -> Self {
        Self {
            code: code.into(),
            severity,
            message: message.into(),
            module: None,
            capability: None,
            import_chain: Vec::new(),
            route: None,
            file: None,
            line: None,
            column: None,
            frame: None,
            package: None,
            host: None,
            docs: None,
        }
    }

    /// Set `file`, `line`, `column` and a code `frame` from source text
    /// (1-based line and column).
    pub fn with_location(mut self, file: &str, source: &str, line: u32, column: u32) -> Self {
        self.file = Some(file.to_string());
        self.line = Some(line);
        self.column = Some(column);
        self.frame = Some(code_frame(source, line, column));
        self
    }

    /// Fill the v2 fields that follow from v1 ones (`docs`, `file`,
    /// `package`).
    fn enrich_v2(&mut self) {
        if self.docs.is_none() {
            self.docs = Some(self.code.clone());
        }
        let is_package_diag = self.message.starts_with("package ");
        if let Some(m) = &self.module {
            if is_package_diag {
                if self.package.is_none() {
                    self.package = Some(m.clone());
                }
            } else if self.file.is_none() && (m.contains('/') || m.contains('.')) {
                self.file = Some(m.clone());
            }
        }
        if self.host.is_none()
            && let Some(c) = &self.capability
            && let Some(h) = c.strip_prefix("net:")
        {
            self.host = Some(h.to_string());
        }
    }

    /// Drop every v2 field (a v1 document keeps the 0.5.0 shape).
    fn strip_v2(&mut self) {
        self.file = None;
        self.line = None;
        self.column = None;
        self.frame = None;
        self.package = None;
        self.host = None;
        self.docs = None;
    }
}

/// A code frame around 1-based `line`/`column`: up to two lines before,
/// the line itself marked with `>`, and a caret line.
pub fn code_frame(source: &str, line: u32, column: u32) -> String {
    let lines: Vec<&str> = source.lines().collect();
    if line == 0 || line as usize > lines.len() {
        return String::new();
    }
    const SHOWN: usize = 160;
    let first = line.saturating_sub(2).max(1);
    let width = line.to_string().len();
    // The column, clamped to the line (a bogus column must not allocate
    // gigabytes of spaces), and a window of the line around it, so a caret
    // deep in a minified line still points at shown text.
    let target_len = lines[line as usize - 1].chars().count();
    let col = (column.max(1) as usize).min(target_len + 1);
    let start = if col > SHOWN { col - SHOWN / 2 } else { 0 };
    let mut out = Vec::new();
    for n in first..=line {
        let shown: String = lines[n as usize - 1]
            .chars()
            .skip(start)
            .take(SHOWN)
            .collect();
        let text = if start > 0 {
            format!("…{shown}")
        } else {
            shown
        };
        let mark = if n == line { '>' } else { ' ' };
        out.push(format!("{mark} {n:>width$} | {text}"));
    }
    let pad = col - 1 - start + usize::from(start > 0);
    out.push(format!("  {:>width$} | {}^", "", " ".repeat(pad)));
    out.join("\n")
}

/// The diagnostics document.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DiagnosticsFile {
    pub schema_version: u32,
    pub diagnostics: Vec<Diagnostic>,
}

impl DiagnosticsFile {
    /// A v1 document (CONTRACT v2 §4).
    pub fn new(diagnostics: Vec<Diagnostic>) -> Self {
        Self::with_version(diagnostics, DIAGNOSTICS_SCHEMA_VERSION)
    }

    /// A document of the given `schema_version` (1, or 2 for a v2 policy:
    /// CONTRACT-V3 §3 fields filled in).
    pub fn with_version(mut diagnostics: Vec<Diagnostic>, version: u32) -> Self {
        for d in &mut diagnostics {
            if version >= DIAGNOSTICS_SCHEMA_VERSION_V2 {
                d.enrich_v2();
            } else {
                d.strip_v2();
            }
        }
        // Deterministic order: errors first, then by code, module, message.
        diagnostics.sort_by(|a, b| {
            b.severity
                .cmp(&a.severity)
                .then_with(|| a.code.cmp(&b.code))
                .then_with(|| a.module.cmp(&b.module))
                .then_with(|| a.message.cmp(&b.message))
        });
        diagnostics.dedup();
        Self {
            schema_version: version,
            diagnostics,
        }
    }

    pub fn has_errors(&self) -> bool {
        self.diagnostics
            .iter()
            .any(|d| d.severity == Severity::Error)
    }

    /// Write to `<root>/.pledge/build-diagnostics.json`.
    pub fn write(&self, root: &Path) -> std::io::Result<PathBuf> {
        let path = root.join(DIAGNOSTICS_REL_PATH);
        if let Some(p) = path.parent() {
            std::fs::create_dir_all(p)?;
        }
        let mut json = serde_json::to_string_pretty(self).map_err(std::io::Error::other)?;
        json.push('\n');
        std::fs::write(&path, json)?;
        Ok(path)
    }

    /// Human-readable rendering for the terminal.
    pub fn render(&self) -> String {
        let mut s = String::new();
        for d in &self.diagnostics {
            let label = match d.severity {
                Severity::Error => "error",
                Severity::Warning => "warning",
            };
            s.push_str(&format!("{label}[{}]: {}\n", d.code, d.message));
            if d.import_chain.len() > 1 {
                s.push_str(&format!(
                    "    import chain: {}\n",
                    d.import_chain.join(" → ")
                ));
            }
            if let Some(r) = &d.route {
                s.push_str(&format!("    route: {r}\n"));
            }
            if let (Some(f), Some(l)) = (&d.file, d.line) {
                s.push_str(&format!("    at {f}:{l}:{}\n", d.column.unwrap_or(1)));
            }
            if let Some(fr) = d.frame.as_ref().filter(|f| !f.is_empty()) {
                for line in fr.lines() {
                    s.push_str(&format!("    {line}\n"));
                }
            }
        }
        s
    }
}

/// Error carrying a diagnostics document; the CLI maps it to exit code 3.
#[derive(Debug)]
pub struct PolicyViolation {
    pub diagnostics: DiagnosticsFile,
}

impl std::fmt::Display for PolicyViolation {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let errors = self
            .diagnostics
            .diagnostics
            .iter()
            .filter(|d| d.severity == Severity::Error)
            .count();
        write!(
            f,
            "build refused by policy: {errors} error diagnostic(s) (see {DIAGNOSTICS_REL_PATH})"
        )
    }
}

impl std::error::Error for PolicyViolation {}

/// True when `p` is absolute on Unix *or* Windows. `Path::is_absolute` only
/// knows the host OS, so a policy written on Windows (`C:/x.ts`, `//server/x`)
/// would pass on Linux and macOS and the build would differ per OS.
fn is_absolute_on_any_os(p: &str) -> bool {
    let b = p.as_bytes();
    p.starts_with('/')
        || p.starts_with('\\')
        || (b.len() >= 2 && b[0].is_ascii_alphabetic() && b[1] == b':')
        || Path::new(p).is_absolute()
}
#[cfg(test)]
mod tests {
    use super::*;

    const CONTRACT_EXAMPLE: &str =
        include_str!("../../../tests/fixtures/contract/build-policy.json");

    #[test]
    fn contract_golden_policy_parses() {
        let p = BuildPolicy::parse(CONTRACT_EXAMPLE).expect("golden policy parses");
        assert!(p.is_strict());
        assert_eq!(p.sri, "sha384");
        assert_eq!(p.budget_for("/orders"), Some(220_000));
        assert_eq!(p.budget_for("/other"), Some(150_000));
        assert_eq!(p.capabilities.packages["sharp"], vec!["fs:read"]);
    }

    #[test]
    fn policy_rejects_unknown_schema_version() {
        let e = BuildPolicy::parse(r#"{"schema_version":3}"#).unwrap_err();
        assert!(e.contains("schema_version 3"), "{e}");
        assert!(BuildPolicy::parse(r#"{}"#).is_err());
    }

    #[test]
    fn policy_rejects_unknown_top_level_key() {
        let e = BuildPolicy::parse(r#"{"schema_version":1,"modee":"strict"}"#).unwrap_err();
        assert!(e.contains("modee"), "{e}");
    }

    #[test]
    fn policy_rejects_prototype_keys_at_any_depth() {
        for doc in [
            r#"{"schema_version":1,"__proto__":{}}"#,
            r#"{"schema_version":1,"capabilities":{"modules":{"constructor":["fs"]}}}"#,
            r#"{"schema_version":1,"capabilities":{"packages":{"x":[]},"default_app":[],"modules":{"a/**":[]},"prototype":1}}"#,
        ] {
            let e = BuildPolicy::parse(doc).unwrap_err();
            assert!(e.contains("prototype key"), "{doc}: {e}");
        }
    }

    #[test]
    fn policy_rejects_bad_values() {
        for doc in [
            r#"{"schema_version":1,"sri":"md5"}"#,
            r#"{"schema_version":1,"framework":"next"}"#,
            r#"{"schema_version":1,"capabilities":{"default_app":["teleport"]}}"#,
            r#"{"schema_version":1,"client_entries":["../outside/**"]}"#,
            r#"{"schema_version":1,"client_entries":["app\\x.tsx"]}"#,
            r#"{"schema_version":1,"mode":"lenient"}"#,
            r#"[1]"#,
        ] {
            assert!(BuildPolicy::parse(doc).is_err(), "{doc} should be rejected");
        }
    }

    #[test]
    fn minimal_policy_gets_contract_defaults() {
        let p = BuildPolicy::parse(r#"{"schema_version":1}"#).unwrap();
        assert_eq!(p.mode, PolicyMode::Standard);
        assert_eq!(p.sri, "sha384");
        assert_eq!(p.csp.inline_scripts, InlineScripts::Forbid);
        assert_eq!(p.secrets.public_env_prefix, "PUBLIC_");
        assert!(p.reproducible);
    }

    #[test]
    fn capability_name_strips_qualifiers() {
        assert_eq!(capability_name("fs:read:./uploads"), "fs");
        assert_eq!(capability_name("net:api.stripe.com"), "net");
        assert_eq!(capability_name("db"), "db");
    }

    #[test]
    fn contract_golden_diagnostics_round_trip() {
        let text = include_str!("../../../tests/fixtures/contract/diagnostics.json");
        let d: DiagnosticsFile = serde_json::from_str(text).unwrap();
        assert_eq!(d.schema_version, DIAGNOSTICS_SCHEMA_VERSION);
        assert_eq!(d.diagnostics[0].code, codes::CAPABILITY);
        assert!(d.has_errors());
        let back: serde_json::Value = serde_json::to_value(&d).unwrap();
        let orig: serde_json::Value = serde_json::from_str(text).unwrap();
        assert_eq!(back, orig, "diagnostics serialize back to the golden shape");
    }

    const CONTRACT_V3_POLICY: &str =
        include_str!("../../../tests/fixtures/contract-v3/build-policy-v2.json");

    #[test]
    fn contract_v3_golden_policy_parses() {
        let p = BuildPolicy::parse(CONTRACT_V3_POLICY).expect("v2 golden policy parses");
        assert!(p.is_v2());
        assert_eq!(p.diagnostics_version(), 2);
        assert_eq!(p.entries.len(), 3);
        assert_eq!(p.entries[0].kind, EntryKind::Runtime);
        assert_eq!(p.entries[1].id, "route:/orders");
        assert_eq!(p.entries[1].routes, vec!["/orders"]);
        assert_eq!(p.entries[2].kind, EntryKind::Island);
        let server = p.server.as_ref().unwrap();
        assert_eq!(server.entries.len(), 3);
        assert_eq!(server.target, "node20");
        assert!(server.externals.auto);
        assert_eq!(server.externals.always, vec!["sharp", "better-sqlite3"]);
        assert_eq!(p.js_budgets.measure, BudgetMeasure::Brotli);
        assert_eq!(p.budget_for("/orders"), Some(130_000));
        assert_eq!(p.budget_for("/x"), Some(90_000));
        assert!(!p.csp.strict_dynamic);
        assert!(p.secrets.scan_output);
        assert_eq!(p.integrity.node_modules, IntegrityMode::Warn);
        assert!(p.dev.live_diagnostics && p.dev.fast_refresh);
        assert_eq!(p.dev.allowed_hosts, vec!["localhost", "127.0.0.1"]);
    }

    #[test]
    fn v1_policy_rejects_v2_keys_and_ignores_nested_v2_values() {
        for key in ["entries", "server", "integrity", "dev"] {
            let doc = format!(r#"{{"schema_version":1,"{key}":{{}}}}"#);
            let e = BuildPolicy::parse(&doc).unwrap_err();
            assert!(e.contains(key), "{doc}: {e}");
        }
        let p = BuildPolicy::parse(
            r#"{"schema_version":1,"js_budgets":{"measure":"brotli"},"csp":{"strict_dynamic":true},"secrets":{"scan_output":true}}"#,
        )
        .unwrap();
        assert_eq!(p.js_budgets.measure, BudgetMeasure::Raw);
        assert!(!p.csp.strict_dynamic && !p.secrets.scan_output);
        assert_eq!(p.diagnostics_version(), 1);
    }

    #[test]
    fn v2_entry_errors_are_pp_ent_001() {
        for doc in [
            r#"{"schema_version":2,"entries":[{"id":"a","kind":"widget","file":"a.tsx"}]}"#,
            r#"{"schema_version":2,"entries":[{"id":"a","kind":"route","file":"a.tsx"}]}"#,
            r#"{"schema_version":2,"entries":[{"id":"a","kind":"island","file":"../a.tsx"}]}"#,
            r#"{"schema_version":2,"entries":[{"id":"a","kind":"island","file":"a.tsx"},{"id":"a","kind":"runtime","file":"b.tsx"}]}"#,
            r#"{"schema_version":2,"entries":[{"id":"","kind":"runtime","file":"b.tsx"}]}"#,
            r#"{"schema_version":2,"entries":[{"id":"r","kind":"route","file":"b.tsx","routes":["orders"]}]}"#,
            r#"{"schema_version":2,"server":{"entries":[{"id":"s","file":"C:/x.ts"}]}}"#,
            r#"{"schema_version":2,"server":{"entries":[{"file":"x.ts"}]}}"#,
        ] {
            let d = BuildPolicy::parse_diagnostic(doc).unwrap_err();
            assert_eq!(d.code, codes::ENTRY, "{doc}: {}", d.message);
        }
        let d =
            BuildPolicy::parse_diagnostic(r#"{"schema_version":2,"server":{"target":"node8"}}"#)
                .unwrap_err();
        assert_eq!(d.code, codes::ENTRY, "{}", d.message);
        let d = BuildPolicy::parse_diagnostic(r#"{"schema_version":2,"bogus":1}"#).unwrap_err();
        assert_eq!(d.code, codes::POLICY);
    }

    #[test]
    fn missing_entry_files_are_reported() {
        let t = tempfile::tempdir().unwrap();
        std::fs::write(t.path().join("a.tsx"), "").unwrap();
        let p = BuildPolicy::parse(
            r#"{"schema_version":2,"entries":[{"id":"a","kind":"runtime","file":"a.tsx"},{"id":"b","kind":"island","file":"b.tsx"}],"server":{"entries":[{"id":"s","file":"s.ts"}]}}"#,
        )
        .unwrap();
        let d = p.missing_entry_files(t.path());
        let files: Vec<_> = d.iter().map(|d| d.file.clone().unwrap()).collect();
        assert_eq!(files, ["b.tsx", "s.ts"]);
        assert!(d.iter().all(|d| d.code == codes::ENTRY));
    }

    #[test]
    fn contract_v3_golden_diagnostics_round_trip() {
        let text = include_str!("../../../tests/fixtures/contract-v3/diagnostics-v2.json");
        let d: DiagnosticsFile = serde_json::from_str(text).unwrap();
        assert_eq!(d.schema_version, DIAGNOSTICS_SCHEMA_VERSION_V2);
        let back: serde_json::Value = serde_json::to_value(&d).unwrap();
        let orig: serde_json::Value = serde_json::from_str(text).unwrap();
        assert_eq!(
            back, orig,
            "diagnostics v2 serialize back to the golden shape"
        );
        for code in [
            codes::SECRET_OUTPUT,
            codes::ENTRY,
            codes::SERVER_ENTRY_IN_CLIENT,
            codes::INTEGRITY,
        ] {
            assert!(d.diagnostics.iter().any(|x| x.code == code), "{code}");
        }
    }

    #[test]
    fn diagnostics_v2_fill_docs_file_package_and_v1_strips_them() {
        let mut a = Diagnostic::new(codes::CAPABILITY, Severity::Error, "module app/x.ts uses");
        a.module = Some("app/x.ts".into());
        a.capability = Some("net:api.example.com".into());
        let mut b = Diagnostic::new(codes::CAPABILITY, Severity::Error, "package left-pad uses");
        b.module = Some("left-pad".into());
        let v2 = DiagnosticsFile::with_version(vec![a.clone(), b.clone()], 2);
        assert_eq!(v2.schema_version, 2);
        let x = v2
            .diagnostics
            .iter()
            .find(|d| d.module.as_deref() == Some("app/x.ts"))
            .unwrap();
        assert_eq!(x.docs.as_deref(), Some("PP-CAP-001"));
        assert_eq!(x.file.as_deref(), Some("app/x.ts"));
        assert_eq!(x.host.as_deref(), Some("api.example.com"));
        let y = v2
            .diagnostics
            .iter()
            .find(|d| d.module.as_deref() == Some("left-pad"))
            .unwrap();
        assert_eq!(y.package.as_deref(), Some("left-pad"));
        assert!(y.file.is_none());
        let v1 = DiagnosticsFile::new(vec![a.with_location("app/x.ts", "a\nb\n", 2, 1)]);
        let json = serde_json::to_string(&v1).unwrap();
        assert!(!json.contains("docs") && !json.contains("frame"), "{json}");
    }

    #[test]
    fn code_frame_marks_line_and_column() {
        let f = code_frame("one\ntwo\nthree\nfour", 3, 2);
        assert_eq!(f, "  1 | one\n  2 | two\n> 3 | three\n    |  ^");
        assert_eq!(code_frame("x", 5, 1), "");
    }

    #[test]
    fn diagnostics_file_is_sorted_and_written() {
        let t = tempfile::tempdir().unwrap();
        let f = DiagnosticsFile::new(vec![
            Diagnostic::new(codes::BUDGET, Severity::Warning, "b"),
            Diagnostic::new(codes::CAPABILITY, Severity::Error, "a"),
        ]);
        assert_eq!(f.diagnostics[0].code, codes::CAPABILITY);
        let p = f.write(t.path()).unwrap();
        let back: DiagnosticsFile =
            serde_json::from_str(&std::fs::read_to_string(p).unwrap()).unwrap();
        assert_eq!(back, f);
    }
}
