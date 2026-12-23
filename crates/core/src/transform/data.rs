// Data format transforms: MDX, GraphQL, YAML, CSV, TSV, TOML

use super::TransformOutput;
use super::assets::{invalid_data, json_module, module};
use anyhow::Result;
use std::collections::HashMap;
use std::fmt;
use std::path::Path;

/// The value of a JSON, YAML or TOML file, its keys in the order of the
/// file (`serde_json::Value` sorts them; `Object.keys` shows the order).
#[derive(Debug, Clone, PartialEq)]
pub enum Data {
    Scalar(serde_json::Value),
    Array(Vec<Data>),
    Object(Vec<(String, Data)>),
}

impl fmt::Display for Data {
    /// As compact JSON.
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Data::Scalar(value) => write!(f, "{value}"),
            Data::Array(items) => {
                f.write_str("[")?;
                for (i, item) in items.iter().enumerate() {
                    write!(f, "{}{item}", if i > 0 { "," } else { "" })?;
                }
                f.write_str("]")
            }
            Data::Object(entries) => {
                f.write_str("{")?;
                for (i, (key, value)) in entries.iter().enumerate() {
                    let key = serde_json::to_string(key).map_err(|_| fmt::Error)?;
                    write!(f, "{}{key}:{value}", if i > 0 { "," } else { "" })?;
                }
                f.write_str("}")
            }
        }
    }
}

impl<'de> serde::Deserialize<'de> for Data {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct Visitor;
        type Out<E> = Result<Data, E>;
        impl<'de> serde::de::Visitor<'de> for Visitor {
            type Value = Data;
            fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str("a value")
            }
            fn visit_bool<E>(self, v: bool) -> Out<E> {
                Ok(Data::Scalar(v.into()))
            }
            fn visit_i64<E>(self, v: i64) -> Out<E> {
                Ok(Data::Scalar(v.into()))
            }
            fn visit_u64<E>(self, v: u64) -> Out<E> {
                Ok(Data::Scalar(v.into()))
            }
            fn visit_f64<E>(self, v: f64) -> Out<E> {
                Ok(Data::Scalar(v.into()))
            }
            fn visit_str<E>(self, v: &str) -> Out<E> {
                Ok(Data::Scalar(v.into()))
            }
            fn visit_unit<E>(self) -> Out<E> {
                Ok(Data::Scalar(serde_json::Value::Null))
            }
            fn visit_none<E>(self) -> Out<E> {
                Ok(Data::Scalar(serde_json::Value::Null))
            }
            fn visit_some<D: serde::Deserializer<'de>>(self, d: D) -> Out<D::Error> {
                serde::Deserialize::deserialize(d)
            }
            fn visit_seq<A: serde::de::SeqAccess<'de>>(self, mut seq: A) -> Out<A::Error> {
                let mut items = Vec::new();
                while let Some(item) = seq.next_element()? {
                    items.push(item);
                }
                Ok(Data::Array(items))
            }
            fn visit_map<A: serde::de::MapAccess<'de>>(self, mut map: A) -> Out<A::Error> {
                let mut entries: Vec<(String, Data)> = Vec::new();
                let mut places: HashMap<String, usize> = HashMap::new();
                while let Some((key, value)) = map.next_entry::<String, Data>()? {
                    // The last of two equal keys counts, as in `JSON.parse`.
                    match places.get(&key) {
                        Some(at) => entries[*at].1 = value,
                        None => {
                            places.insert(key.clone(), entries.len());
                            entries.push((key, value));
                        }
                    }
                }
                Ok(Data::Object(entries))
            }
        }
        deserializer.deserialize_any(Visitor)
    }
}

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
fn toml_value(value: toml::Value) -> Data {
    match value {
        toml::Value::String(s) => Data::Scalar(s.into()),
        toml::Value::Integer(n) => Data::Scalar(n.into()),
        toml::Value::Float(n) => Data::Scalar(n.into()),
        toml::Value::Boolean(b) => Data::Scalar(b.into()),
        toml::Value::Datetime(d) => Data::Scalar(d.to_string().into()),
        toml::Value::Array(a) => Data::Array(a.into_iter().map(toml_value).collect()),
        toml::Value::Table(t) => {
            Data::Object(t.into_iter().map(|(k, v)| (k, toml_value(v))).collect())
        }
    }
}

#[cfg(test)]
mod tests {
    use super::Data;

    #[test]
    fn json_keeps_its_keys_in_order() {
        let source = r#"{"b":{"z":1.5,"a":[null,true,"x\"y"]},"10":-1,"a":1,"b":2}"#;
        let data: Data = serde_json::from_str(source).unwrap();
        assert_eq!(data.to_string(), r#"{"b":2,"10":-1,"a":1}"#);
        let source = r#"{"z":1.5,"a":[null,true,"x\"y",{}],"é":""}"#;
        let data: Data = serde_json::from_str(source).unwrap();
        assert_eq!(data.to_string(), source);
        let code = super::json_module(&data);
        assert!(
            code.starts_with("export const z = 1.5;\nexport const a = "),
            "{code}"
        );
    }
}
