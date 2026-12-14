//! Persistent dev transform cache (ROADMAP-2 goal 136).
//!
//! `pledge dev` used to re-run every transform after a restart. Each
//! built-in transform result is now also written to
//! `<cache.dir>/dev-transforms/<key>.json`, and a restarted server reuses
//! it. The key ([`pledgepack_core::task_transform::dev_transform_cache_key`])
//! covers the source and its derived inputs, the path and kind, the
//! compiler, mode, target, `.env` values and the whole resolved config, so
//! a stale entry is never served: anything that could change the output
//! changes the key. Entries carry a checksum; a corrupt or unreadable entry
//! is a miss. Plugin `transform` hooks run before the cache (their output is
//! the keyed source) and `enforce: 'post'` hooks after it, so plugin edits
//! are never hidden. With `cache.enabled: false` nothing is read or written.

use pledgepack_core::PledgeConfig;
use pledgepack_core::module::ModuleKind;
use pledgepack_core::transform::TransformOutput;
use serde::{Deserialize, Serialize};
use std::path::PathBuf;
use std::sync::atomic::{AtomicUsize, Ordering};

/// Entries larger than this are not written.
const MAX_ENTRY_BYTES: usize = 8 * 1024 * 1024;

#[derive(Serialize, Deserialize)]
struct Entry {
    code: String,
    source_map: Option<String>,
    css_modules: Option<Vec<(String, String)>>,
    is_css: bool,
    extracted_css: Option<String>,
    is_worker: bool,
    dynamic_imports: Vec<String>,
    content_hash: Option<String>,
}

#[derive(Serialize, Deserialize)]
struct Stored {
    /// blake3 of `entry` as JSON.
    checksum: String,
    entry: String,
}

/// The cache directory and its counters.
pub struct DevCache {
    dir: Option<PathBuf>,
    hits: AtomicUsize,
    writes: AtomicUsize,
}

impl DevCache {
    pub fn for_config(config: &PledgeConfig) -> Self {
        let dir = config.cache.enabled.then(|| {
            let base = if config.cache.dir.is_relative() {
                config.root.join(&config.cache.dir)
            } else {
                config.cache.dir.clone()
            };
            base.join("dev-transforms")
        });
        Self {
            dir,
            hits: AtomicUsize::new(0),
            writes: AtomicUsize::new(0),
        }
    }

    /// The entry key for a module, or `None` when the cache is off.
    pub fn key(
        &self,
        source: &str,
        kind: ModuleKind,
        file_path: &str,
        config: &PledgeConfig,
    ) -> Option<String> {
        self.dir.as_ref()?;
        Some(pledgepack_core::task_transform::dev_transform_cache_key(
            source, kind, file_path, config,
        ))
    }

    pub fn get(&self, key: &str) -> Option<TransformOutput> {
        let path = self.dir.as_ref()?.join(format!("{key}.json"));
        let stored: Stored = serde_json::from_slice(&std::fs::read(path).ok()?).ok()?;
        if blake3::hash(stored.entry.as_bytes()).to_hex().as_str() != stored.checksum {
            return None;
        }
        let e: Entry = serde_json::from_str(&stored.entry).ok()?;
        self.hits.fetch_add(1, Ordering::Relaxed);
        Some(TransformOutput {
            code: e.code,
            source_map: e.source_map,
            css_modules: e.css_modules,
            is_css: e.is_css,
            extracted_css: e.extracted_css,
            is_worker: e.is_worker,
            dynamic_imports: e.dynamic_imports,
            content_hash: e.content_hash,
        })
    }

    pub fn put(&self, key: &str, out: &TransformOutput) {
        let Some(dir) = self.dir.as_ref() else { return };
        let entry = Entry {
            code: out.code.clone(),
            source_map: out.source_map.clone(),
            css_modules: out.css_modules.clone(),
            is_css: out.is_css,
            extracted_css: out.extracted_css.clone(),
            is_worker: out.is_worker,
            dynamic_imports: out.dynamic_imports.clone(),
            content_hash: out.content_hash.clone(),
        };
        let Ok(entry) = serde_json::to_string(&entry) else {
            return;
        };
        if entry.len() > MAX_ENTRY_BYTES {
            return;
        }
        let stored = Stored {
            checksum: blake3::hash(entry.as_bytes()).to_hex().to_string(),
            entry,
        };
        let Ok(bytes) = serde_json::to_vec(&stored) else {
            return;
        };
        if std::fs::create_dir_all(dir).is_err() {
            return;
        }
        // Write then rename, so a reader never sees half an entry.
        let tmp = dir.join(format!("{key}.{}.tmp", std::process::id()));
        if std::fs::write(&tmp, bytes).is_ok()
            && std::fs::rename(&tmp, dir.join(format!("{key}.json"))).is_ok()
        {
            self.writes.fetch_add(1, Ordering::Relaxed);
        } else {
            let _ = std::fs::remove_file(&tmp);
        }
    }

    pub fn stats_json(&self) -> String {
        serde_json::json!({
            "enabled": self.dir.is_some(),
            "hits": self.hits.load(Ordering::Relaxed),
            "writes": self.writes.load(Ordering::Relaxed),
        })
        .to_string()
    }
}
