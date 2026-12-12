//! `integrity.node_modules` (CONTRACT-V3 §1, PP-INT-001; ROADMAP-2 goal 171).
//!
//! npm's lockfile `integrity` is the hash of the package *tarball*, which is
//! gone after install, so installed files cannot be hashed against it
//! directly. The check is therefore:
//!
//! 1. every bundled package has a `package-lock.json` entry at its install
//!    path, and its installed `package.json` version equals the locked one;
//! 2. the package's installed contents are hashed and the hash is recorded
//!    against the locked `integrity` the first time pledgepack sees that
//!    `(path, integrity)` pair (trust on first use, in
//!    `<cache dir>/integrity.json`); a later build that finds different
//!    contents for the same locked integrity reports the package as
//!    modified.
//!
//! Projects without `package-lock.json` (pnpm, yarn) are not checked.

use crate::policy::{Diagnostic, IntegrityMode, Severity, codes};
use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};

/// Baseline file name inside the cache directory.
pub const BASELINE_FILE: &str = "integrity.json";

/// Hash of a package directory's files (sorted relative paths and bytes;
/// nested `node_modules` excluded).
pub fn package_content_hash(dir: &Path) -> String {
    fn walk(base: &Path, d: &Path, out: &mut Vec<(String, PathBuf)>) {
        let Ok(rd) = std::fs::read_dir(d) else {
            return;
        };
        for e in rd.flatten() {
            let p = e.path();
            let Ok(ft) = e.file_type() else { continue };
            if ft.is_dir() {
                if e.file_name() != "node_modules" {
                    walk(base, &p, out);
                }
            } else if ft.is_file() {
                let rel = p
                    .strip_prefix(base)
                    .unwrap_or(&p)
                    .to_string_lossy()
                    .replace('\\', "/");
                out.push((rel, p));
            }
        }
    }
    let mut files = Vec::new();
    walk(dir, dir, &mut files);
    files.sort();
    let mut h = blake3::Hasher::new();
    for (rel, p) in files {
        h.update(rel.as_bytes());
        h.update(&[0]);
        if let Ok(bytes) = std::fs::read(&p) {
            h.update(&(bytes.len() as u64).to_le_bytes());
            h.update(&bytes);
        }
        h.update(&[0xff]);
    }
    h.finalize().to_hex().to_string()
}

/// Check the packages installed at `package_dirs` (absolute) against
/// `<root>/package-lock.json`. Returns PP-INT-001 diagnostics with the
/// severity `mode` asks for (none for `Off`).
pub fn check_node_modules(
    root: &Path,
    package_dirs: &BTreeSet<PathBuf>,
    mode: IntegrityMode,
    cache_dir: &Path,
) -> Vec<Diagnostic> {
    let severity = match mode {
        IntegrityMode::Off => return Vec::new(),
        IntegrityMode::Warn => Severity::Warning,
        IntegrityMode::Error => Severity::Error,
    };
    let Ok(text) = std::fs::read_to_string(root.join("package-lock.json")) else {
        return Vec::new();
    };
    let Ok(lock) = serde_json::from_str::<serde_json::Value>(&text) else {
        return vec![Diagnostic::new(
            codes::INTEGRITY,
            severity,
            "package-lock.json is not valid JSON",
        )];
    };
    let Some(packages) = lock["packages"].as_object() else {
        return Vec::new();
    };
    let baseline_path = cache_dir.join(BASELINE_FILE);
    let mut baseline: BTreeMap<String, String> = std::fs::read_to_string(&baseline_path)
        .ok()
        .and_then(|t| serde_json::from_str(&t).ok())
        .unwrap_or_default();
    let before = baseline.clone();
    let mut out = Vec::new();
    for dir in package_dirs {
        let Ok(rel) = dir.strip_prefix(root) else {
            continue;
        };
        let rel = rel.to_string_lossy().replace('\\', "/");
        let name = crate::client_v3::package_dir_of(&dir.join("x"))
            .and_then(|d| {
                d.strip_prefix(root)
                    .ok()
                    .map(|r| r.to_string_lossy().replace('\\', "/"))
            })
            .and_then(|r| r.rsplit_once("node_modules/").map(|(_, n)| n.to_string()))
            .unwrap_or_else(|| rel.clone());
        let mut d = |msg: String| {
            let mut diag = Diagnostic::new(codes::INTEGRITY, severity, msg);
            diag.module = Some(rel.clone());
            diag.package = Some(name.clone());
            out.push(diag);
        };
        let Some(entry) = packages.get(&rel) else {
            d(format!("{rel} is not in package-lock.json"));
            continue;
        };
        if entry["link"].as_bool() == Some(true) {
            continue; // workspace link: source code, not an installed tarball
        }
        let installed: Option<String> = std::fs::read_to_string(dir.join("package.json"))
            .ok()
            .and_then(|t| serde_json::from_str::<serde_json::Value>(&t).ok())
            .and_then(|v| v["version"].as_str().map(str::to_string));
        let locked = entry["version"].as_str();
        if let Some(locked) = locked
            && installed.as_deref() != Some(locked)
        {
            d(format!(
                "{rel}: installed version {} does not match the locked {locked}",
                installed.as_deref().unwrap_or("(none)")
            ));
            continue;
        }
        let Some(integrity) = entry["integrity"].as_str() else {
            continue;
        };
        let key = format!("{rel}@{integrity}");
        let hash = package_content_hash(dir);
        match baseline.get(&key) {
            Some(known) if *known != hash => d(format!(
                "{rel}: installed files changed since this locked version was first seen ({integrity})"
            )),
            Some(_) => {}
            None => {
                baseline.insert(key, hash);
            }
        }
    }
    if baseline != before {
        let _ = std::fs::create_dir_all(cache_dir);
        if let Ok(t) = serde_json::to_string_pretty(&baseline) {
            let _ = std::fs::write(&baseline_path, t);
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn write(root: &Path, rel: &str, body: &str) {
        let p = root.join(rel);
        std::fs::create_dir_all(p.parent().unwrap()).unwrap();
        std::fs::write(p, body).unwrap();
    }

    /// Goal 171: a modified, unlocked or re-versioned package is PP-INT-001.
    #[test]
    fn modified_unlocked_and_mismatched_packages_are_int_001() {
        let t = tempfile::tempdir().unwrap();
        let root = t.path();
        write(
            root,
            "package-lock.json",
            r#"{"lockfileVersion":3,"packages":{
              "":{"name":"app"},
              "node_modules/a":{"version":"1.0.0","integrity":"sha512-AAA"},
              "node_modules/@s/b":{"version":"2.0.0","integrity":"sha512-BBB"}
            }}"#,
        );
        write(
            root,
            "node_modules/a/package.json",
            r#"{"name":"a","version":"1.0.0"}"#,
        );
        write(root, "node_modules/a/index.js", "module.exports = 1;\n");
        write(
            root,
            "node_modules/@s/b/package.json",
            r#"{"name":"@s/b","version":"2.0.1"}"#,
        );
        write(
            root,
            "node_modules/c/package.json",
            r#"{"name":"c","version":"1.0.0"}"#,
        );
        let cache = root.join("node_modules/.pledge-cache");
        let dirs: BTreeSet<PathBuf> = ["node_modules/a", "node_modules/@s/b", "node_modules/c"]
            .iter()
            .map(|r| root.join(r))
            .collect();

        let first = check_node_modules(root, &dirs, IntegrityMode::Error, &cache);
        let msgs: Vec<_> = first.iter().map(|d| d.message.clone()).collect();
        assert_eq!(first.len(), 2, "{msgs:?}");
        assert!(
            msgs.iter()
                .any(|m| m.contains("node_modules/@s/b") && m.contains("2.0.1"))
        );
        assert!(
            msgs.iter()
                .any(|m| m.contains("node_modules/c is not in package-lock.json"))
        );
        assert!(
            first
                .iter()
                .all(|d| d.severity == Severity::Error && d.code == "PP-INT-001")
        );
        assert_eq!(first[0].package.as_deref(), Some("@s/b"));

        // Unchanged: nothing new for `a`.
        let only_a: BTreeSet<PathBuf> = [root.join("node_modules/a")].into();
        assert!(check_node_modules(root, &only_a, IntegrityMode::Error, &cache).is_empty());
        // Modified after first sight.
        write(
            root,
            "node_modules/a/index.js",
            "module.exports = 2; // tampered\n",
        );
        let d = check_node_modules(root, &only_a, IntegrityMode::Warn, &cache);
        assert_eq!(d.len(), 1);
        assert!(d[0].message.contains("changed"), "{}", d[0].message);
        assert_eq!(d[0].severity, Severity::Warning);
        assert!(check_node_modules(root, &only_a, IntegrityMode::Off, &cache).is_empty());
    }
}
