//! Small helpers for reading Cargo metadata and rustdoc JSON values.
use anyhow::{Context, Result};
use serde_json::Value;

/// Keys whose arrays hold rustdoc item IDs for a definition's children.
pub(super) const CHILD_KEYS: [&str; 6] = ["items", "impls", "implementations", "variants", "fields", "tuple"];

pub(super) fn required_str<'a>(value: &'a Value, key: &str) -> Result<&'a str> {
    value[key]
        .as_str()
        .with_context(|| format!("missing string field {key}"))
}

pub(super) fn string_array(value: &Value) -> Result<Vec<String>> {
    value
        .as_array()
        .context("expected an array of strings")?
        .iter()
        .map(|value| value.as_str().map(str::to_owned).context("expected a string"))
        .collect()
}

pub(super) fn opt_string_array(value: Option<&Value>) -> Result<Vec<String>> {
    value.map_or_else(|| Ok(Vec::new()), string_array)
}
