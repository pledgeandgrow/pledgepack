//! i18n when `pledgepack-core` is built without its `i18n` feature
//! (ROADMAP goal 25: i18n is an optional side feature). The types the
//! engine carries stay; an i18n-enabled config is refused at load with a
//! message naming the feature, so it never silently builds without i18n.

use crate::config::I18nConfig;
use std::collections::BTreeMap;

/// Extracted translation key with metadata.
#[derive(Debug, Clone, serde::Serialize)]
pub struct ExtractedKey {
    pub key: String,
    pub file: String,
    pub line: u32,
    pub column: u32,
}

/// Keys found in one file (always empty without the feature).
#[derive(Debug, Clone, Default)]
pub struct ExtractionResult {
    pub keys: Vec<ExtractedKey>,
}

/// Catalog of extracted keys (always empty without the feature).
#[derive(Debug, Clone, Default, serde::Serialize)]
pub struct TranslationCatalog {
    pub keys: BTreeMap<String, Vec<ExtractedKey>>,
}

impl TranslationCatalog {
    pub fn merge(&mut self, other: TranslationCatalog) {
        for (key, locations) in other.keys {
            self.keys.entry(key).or_default().extend(locations);
        }
    }
    pub fn to_json(&self) -> String {
        serde_json::to_string_pretty(self).unwrap_or_else(|_| "{}".to_string())
    }
    pub fn all_keys(&self) -> Vec<String> {
        self.keys.keys().cloned().collect()
    }
    pub fn len(&self) -> usize {
        self.keys.len()
    }
    pub fn is_empty(&self) -> bool {
        self.keys.is_empty()
    }
}

/// Without the feature, an enabled i18n config is an error.
pub fn validate_i18n_config(config: &I18nConfig) -> anyhow::Result<()> {
    if config.enabled {
        anyhow::bail!(
            "i18n is not built into this pledgepack binary (it is an optional feature since 0.6.0); \
             install a build with `--features extras`, or remove `i18n.enabled`"
        );
    }
    Ok(())
}

/// Unreachable in practice: an enabled config is refused at load.
pub fn transform_i18n_imports(code: &str, _config: &I18nConfig) -> String {
    code.to_string()
}

/// No extraction without the feature.
pub fn extract_i18n_keys(_source: &str, _file_path: &str) -> ExtractionResult {
    ExtractionResult::default()
}
