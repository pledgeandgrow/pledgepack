// Data format transforms: MDX, GraphQL, YAML, CSV, TSV, TOML

use super::TransformOutput;
use super::assets::{invalid_data, json_module, module};
use anyhow::Result;
use std::path::Path;

pub(super) fn transform_mdx(source: &str, file_path: &str) -> Result<TransformOutput> {
    Ok(module(
        crate::asset_pipeline::compile_mdx(source, file_path).code,
    ))
}

pub(super) fn transform_graphql(source: &str) -> Result<TransformOutput> {
    Ok(module(crate::asset_pipeline::graphql_to_module(source)))
}

pub(super) fn transform_yaml(source: &str, file: &str, root: &Path) -> Result<TransformOutput> {
    let value = crate::asset_pipeline::parse_yaml(source)
        .map_err(|(message, at)| invalid_data("YAML", &message, at, source, file, root))?;
    Ok(module(json_module(&value)))
}

pub(super) fn transform_csv(source: &str) -> Result<TransformOutput> {
    Ok(module(crate::asset_pipeline::transform_csv(source)))
}

pub(super) fn transform_tsv(source: &str) -> Result<TransformOutput> {
    Ok(module(crate::asset_pipeline::transform_tsv(source)))
}

/// #61: Transform TOML into an ES module with named exports + default export
pub(super) fn transform_toml(source: &str, file: &str, root: &Path) -> Result<TransformOutput> {
    let value: toml::Value = toml::from_str(source).map_err(|e: toml::de::Error| {
        let before = &source[..e.span().map_or(0, |s| s.start).min(source.len())];
        let line = before.matches('\n').count() + 1;
        let column = before.len() - before.rfind('\n').map_or(0, |i| i + 1) + 1;
        invalid_data("TOML", e.message(), (line, column), source, file, root)
    })?;
    Ok(module(json_module(&toml_value(value))))
}

/// Dates are text, as in JSON.
fn toml_value(value: toml::Value) -> serde_json::Value {
    match value {
        toml::Value::String(s) => s.into(),
        toml::Value::Integer(n) => n.into(),
        toml::Value::Float(n) => n.into(),
        toml::Value::Boolean(b) => b.into(),
        toml::Value::Datetime(d) => d.to_string().into(),
        toml::Value::Array(a) => a.into_iter().map(toml_value).collect(),
        toml::Value::Table(t) => t.into_iter().map(|(k, v)| (k, toml_value(v))).collect(),
    }
}
