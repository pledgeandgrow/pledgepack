//! Stand-in for `pledgepack_js_plugin_host` when the `js-plugins` feature
//! is off (ROADMAP-2 goal 148: the QuickJS engine is not in the default
//! binary).
//!
//! [`JsPluginHost`] here has no values: a build with plugins configured is
//! refused before one would be created, and the dev server skips its
//! `plugins/` directory. The methods exist only so the code that holds an
//! `Option<JsPluginHost>` compiles unchanged.

use anyhow::Result;
use pledgepack_core::plugin_hooks::{BuildHook, CodeResult, HtmlResult, PluginHooks, ResolvedId};

/// The message for a project that uses JS plugins in a build without them.
pub fn not_built() -> anyhow::Error {
    anyhow::anyhow!(
        "JS plugins are not built into this pledgepack binary (an optional feature since \
         0.5.0). Install a build with them: `cargo install --git \
         https://github.com/pledgeandgrow/pledgepack pledgepack-cli --features js-plugins`"
    )
}

/// A plugin host that cannot exist.
pub enum JsPluginHost {}

/// What a loaded plugin declares (never constructed).
pub struct JsPlugin {
    pub has_resolve_id: bool,
    pub has_load: bool,
    pub has_transform: bool,
}

/// The modules a `handleHotUpdate` hook returned (never constructed).
pub struct HotUpdateResult {
    pub module_ids: Vec<String>,
}

impl JsPluginHost {
    pub fn plugins(&self) -> &[JsPlugin] {
        match *self {}
    }
    pub fn handle_hot_update(&mut self, _file: &str, _timestamp: u64) -> Option<HotUpdateResult> {
        match *self {}
    }
    pub fn generate_bundle(&self) -> Result<()> {
        match *self {}
    }
    pub fn build_end(&self) -> Result<()> {
        match *self {}
    }
    pub fn plugin_provenance(&self) -> &[pledgepack_core::security::PluginProvenance] {
        match *self {}
    }
}

impl PluginHooks for JsPluginHost {
    fn plugin_count(&self) -> usize {
        match *self {}
    }
    fn plugin_name(&self, _plugin: usize) -> String {
        match *self {}
    }
    fn supports(&self, _plugin: usize, _hook: BuildHook) -> bool {
        match *self {}
    }
    fn resolve_id(
        &self,
        _plugin: usize,
        _source: &str,
        _importer: Option<&str>,
    ) -> Result<Option<ResolvedId>> {
        match *self {}
    }
    fn load(&self, _plugin: usize, _id: &str) -> Result<Option<CodeResult>> {
        match *self {}
    }
    fn transform(&self, _plugin: usize, _code: &str, _id: &str) -> Result<Option<CodeResult>> {
        match *self {}
    }
    fn render_chunk(
        &self,
        _plugin: usize,
        _code: &str,
        _filename: &str,
        _chunk_type: &str,
    ) -> Result<Option<CodeResult>> {
        match *self {}
    }
    fn transform_index_html(
        &self,
        _plugin: usize,
        _html: &str,
        _filename: &str,
    ) -> Result<Option<HtmlResult>> {
        match *self {}
    }
}
