//! PledgeStack build policy (input) and build diagnostics (output).
//!
//! CONTRACT.md §3 and §4 (cross-repo interface v2). pledgejs writes
//! `.pledge/build-policy.json` and passes `--policy <path>`; pledgepack
//! validates it (PP-POL-001), runs the graph checks in [`crate::policy_graph`]
//! and writes `.pledge/build-diagnostics.json`. Any error-severity diagnostic
//! makes the CLI exit with [`DIAGNOSTICS_EXIT_CODE`].

use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

/// Supported `build-policy.json` `schema_version`.
pub const BUILD_POLICY_SCHEMA_VERSION: u32 = 1;
/// `build-diagnostics.json` `schema_version`.
pub const DIAGNOSTICS_SCHEMA_VERSION: u32 = 1;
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
}

impl Default for SecretsPolicy {
    fn default() -> Self {
        Self {
            markers: Vec::new(),
            public_env_prefix: "PUBLIC_".into(),
        }
    }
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
    /// Default per-route JS budget in bytes (`None` = no budget).
    pub default: Option<u64>,
    /// Route path → budget in bytes.
    pub routes: BTreeMap<String, u64>,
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
}

impl Default for CspPolicy {
    fn default() -> Self {
        Self {
            inline_scripts: InlineScripts::Forbid,
            trusted_types_policies: vec!["pledge".into(), "pledge#hmr".into()],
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
    /// [`codes::POLICY`] diagnostic message.
    pub fn parse(text: &str) -> Result<Self, String> {
        let value: serde_json::Value = serde_json::from_str(text)
            .map_err(|e| format!("build policy is not valid JSON: {e}"))?;
        let obj = value
            .as_object()
            .ok_or_else(|| "build policy must be a JSON object".to_string())?;
        if let Some(path) = find_prototype_key(&value, "$") {
            return Err(format!(
                "build policy contains a forbidden prototype key at {path}"
            ));
        }
        match obj.get("schema_version").and_then(|v| v.as_u64()) {
            Some(v) if v == BUILD_POLICY_SCHEMA_VERSION as u64 => {}
            Some(v) => {
                return Err(format!(
                    "unsupported build policy schema_version {v} (this pledgepack supports {BUILD_POLICY_SCHEMA_VERSION})"
                ));
            }
            None => return Err("build policy is missing an integer schema_version".into()),
        }
        let policy: BuildPolicy = serde_json::from_value(value.clone())
            .map_err(|e| format!("invalid build policy: {e}"))?;
        policy.validate()?;
        Ok(policy)
    }

    /// Read and parse a policy file.
    pub fn load(path: &Path) -> Result<Self, String> {
        let text = std::fs::read_to_string(path).map_err(|e| {
            format!(
                "cannot read build policy {}: {e}",
                crate::display_path(path)
            )
        })?;
        Self::parse(&text)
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
            if g.contains('\\') || Path::new(g).is_absolute() || g.split('/').any(|s| s == "..") {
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
        }
    }
}

/// The diagnostics document.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DiagnosticsFile {
    pub schema_version: u32,
    pub diagnostics: Vec<Diagnostic>,
}

impl DiagnosticsFile {
    pub fn new(mut diagnostics: Vec<Diagnostic>) -> Self {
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
            schema_version: DIAGNOSTICS_SCHEMA_VERSION,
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
        let e = BuildPolicy::parse(r#"{"schema_version":2}"#).unwrap_err();
        assert!(e.contains("schema_version 2"), "{e}");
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
