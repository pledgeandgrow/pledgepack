//! Plugin lockfile (ROADMAP-2 goal 184). `pledge plugin lock` writes
//! `pledge-plugins.lock`: the sha256 of every configured plugin file (and
//! its `.sig.json` sidecar when there is one). When the lockfile exists,
//! `pledge build` refuses a plugin that is missing from it or whose bytes
//! changed, so a plugin swapped on disk (a compromised package update, a
//! tampered checkout) cannot run unnoticed. Commit the lockfile.

use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};
use sha2::Digest;
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

/// File name of the plugin lockfile, at the project root.
pub const PLUGIN_LOCK_FILE: &str = "pledge-plugins.lock";

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct PluginLock {
    pub version: u32,
    /// Plugin path as configured → pinned hashes.
    pub plugins: BTreeMap<String, LockedPlugin>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct LockedPlugin {
    /// sha256 of the plugin file, hex.
    pub sha256: String,
    /// sha256 of `<file>.sig.json`, when the plugin is signed.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sidecar_sha256: Option<String>,
}

fn sha256_file(path: &Path) -> Result<String> {
    let bytes = std::fs::read(path).with_context(|| format!("read {}", path.display()))?;
    Ok(hex::encode(sha2::Sha256::digest(&bytes)))
}

fn sidecar_of(path: &Path) -> PathBuf {
    let mut s = path.as_os_str().to_owned();
    s.push(".sig.json");
    PathBuf::from(s)
}

fn resolve(root: &Path, configured: &str) -> PathBuf {
    let p = Path::new(configured);
    if p.is_absolute() {
        p.to_path_buf()
    } else {
        root.join(p)
    }
}

fn hash_plugin(root: &Path, configured: &str) -> Result<LockedPlugin> {
    let path = resolve(root, configured);
    let sidecar = sidecar_of(&path);
    Ok(LockedPlugin {
        sha256: sha256_file(&path)?,
        sidecar_sha256: if sidecar.is_file() {
            Some(sha256_file(&sidecar)?)
        } else {
            None
        },
    })
}

/// Hash every configured plugin and write the lockfile. Returns its path.
pub fn write_plugin_lock(root: &Path, plugins: &[String]) -> Result<PathBuf> {
    let mut lock = PluginLock {
        version: 1,
        plugins: BTreeMap::new(),
    };
    for p in plugins {
        lock.plugins.insert(p.clone(), hash_plugin(root, p)?);
    }
    let path = root.join(PLUGIN_LOCK_FILE);
    let mut json = serde_json::to_string_pretty(&lock)?;
    json.push('\n');
    std::fs::write(&path, json).with_context(|| format!("write {}", path.display()))?;
    Ok(path)
}

/// What the lockfile check found.
#[derive(Debug, PartialEq, Eq)]
pub enum LockStatus {
    /// No lockfile: nothing is pinned.
    Absent,
    /// Every configured plugin matches its pinned hashes.
    Verified(usize),
}

/// Check the configured plugins against the lockfile, if there is one.
/// Errors name each plugin that is unlisted or changed.
pub fn check_plugin_lock(root: &Path, plugins: &[String]) -> Result<LockStatus> {
    let path = root.join(PLUGIN_LOCK_FILE);
    let raw = match std::fs::read_to_string(&path) {
        Ok(r) => r,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(LockStatus::Absent),
        Err(e) => return Err(e).with_context(|| format!("read {}", path.display())),
    };
    let lock: PluginLock = serde_json::from_str(&raw)
        .with_context(|| format!("{PLUGIN_LOCK_FILE} is not a valid plugin lockfile"))?;
    anyhow::ensure!(
        lock.version == 1,
        "{PLUGIN_LOCK_FILE}: unknown version {}",
        lock.version
    );
    let mut problems = Vec::new();
    for p in plugins {
        let Some(pinned) = lock.plugins.get(p) else {
            problems.push(format!("{p}: not in the lockfile"));
            continue;
        };
        let now = hash_plugin(root, p)?;
        if now.sha256 != pinned.sha256 {
            problems.push(format!(
                "{p}: file changed (sha256 {} , locked {})",
                &now.sha256[..12],
                &pinned.sha256[..12.min(pinned.sha256.len())]
            ));
        }
        if now.sidecar_sha256 != pinned.sidecar_sha256 {
            problems.push(format!("{p}: signature sidecar changed"));
        }
    }
    anyhow::ensure!(
        problems.is_empty(),
        "plugin lockfile check failed:\n  {}\n  → If the change is intended, review it and run `pledge plugin lock`.",
        problems.join("\n  ")
    );
    Ok(LockStatus::Verified(plugins.len()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn plugin_lock_pins_files_and_sidecars() {
        let t = tempfile::tempdir().unwrap();
        let root = t.path();
        std::fs::create_dir_all(root.join("plugins")).unwrap();
        std::fs::write(root.join("plugins/a.js"), "export default {}").unwrap();
        std::fs::write(root.join("plugins/b.js"), "export default {}").unwrap();
        std::fs::write(root.join("plugins/b.js.sig.json"), "{}").unwrap();
        let plugins = vec!["plugins/a.js".to_string(), "plugins/b.js".to_string()];

        assert_eq!(
            check_plugin_lock(root, &plugins).unwrap(),
            LockStatus::Absent
        );
        write_plugin_lock(root, &plugins).unwrap();
        assert_eq!(
            check_plugin_lock(root, &plugins).unwrap(),
            LockStatus::Verified(2)
        );

        std::fs::write(root.join("plugins/a.js"), "export default {evil:1}").unwrap();
        let e = check_plugin_lock(root, &plugins).unwrap_err().to_string();
        assert!(e.contains("plugins/a.js: file changed"), "{e}");

        write_plugin_lock(root, &plugins).unwrap();
        std::fs::write(root.join("plugins/b.js.sig.json"), "{\"x\":1}").unwrap();
        let e = check_plugin_lock(root, &plugins).unwrap_err().to_string();
        assert!(e.contains("plugins/b.js: signature sidecar changed"), "{e}");

        write_plugin_lock(root, &plugins).unwrap();
        let more = vec![
            plugins[0].clone(),
            plugins[1].clone(),
            "plugins/c.js".into(),
        ];
        std::fs::write(root.join("plugins/c.js"), "x").unwrap();
        let e = check_plugin_lock(root, &more).unwrap_err().to_string();
        assert!(e.contains("plugins/c.js: not in the lockfile"), "{e}");
    }
}
