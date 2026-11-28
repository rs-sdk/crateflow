//! Rustdoc JSON item helpers: IDs, paths, experimental markers, and public names.
use std::collections::{BTreeMap, BTreeSet};

use anyhow::{anyhow, Context, Result};
use serde_json::Value;

use super::util::required_str;

pub(super) fn item_key(id: &Value) -> Result<String> {
    match id {
        Value::Number(number) => Ok(number.to_string()),
        Value::String(value) => Ok(value.clone()),
        _ => Err(anyhow!("invalid rustdoc item ID")),
    }
}

pub(super) fn item_path(document: &Value, id: &str) -> String {
    document["paths"][id]["path"].as_array().map_or_else(
        || id.to_owned(),
        |parts| parts.iter().filter_map(Value::as_str).collect::<Vec<_>>().join("::"),
    )
}

/// Return whether an item's rustdoc text marks it as experimental.
///
/// Recognizes a line exactly equal to `**Unstable.**` or starting with `**Unstable:**`.
/// Matching is case-sensitive and does not trim whitespace: `**Unstable.** More text`
/// does not match, while `**Unstable:** More text` does. Missing or non-string docs
/// return `false`. This is a checker convention, not a Rust stability attribute.
pub(super) fn unstable(item: &Value) -> bool {
    item["docs"].as_str().is_some_and(|docs| {
        docs.lines()
            .any(|line| line.starts_with("**Unstable:**") || line == "**Unstable.**")
    })
}

pub(super) fn type_definition(item: &Value) -> bool {
    item["inner"].as_object().is_some_and(|inner| {
        inner.keys().any(|kind| {
            matches!(
                kind.as_str(),
                "struct" | "enum" | "union" | "trait" | "trait_alias" | "type_alias" | "extern_type"
            )
        })
    })
}

pub(super) fn resolve_item(document: &Value, names: &BTreeMap<String, BTreeSet<String>>, path: &str) -> Result<String> {
    if let Some((id, _)) = names.iter().find(|(_, names)| names.contains(path)) {
        return Ok(id.clone());
    }
    document["paths"]
        .as_object()
        .context("rustdoc has no paths")?
        .iter()
        .find(|(id, summary)| {
            summary["crate_id"] == 0 && !document["index"][*id].is_null() && item_path(document, id) == path
        })
        .map(|(id, _)| id.clone())
        .with_context(|| format!("cannot resolve plumbing item {path} in dependency rustdoc"))
}

pub(super) fn public_names(
    document: &Value,
    id: &Value,
    parent: String,
    exported_name: Option<&str>,
    names: &mut BTreeMap<String, BTreeSet<String>>,
    seen: Option<&BTreeSet<String>>,
) -> Result<()> {
    let key = item_key(id)?;
    let item = &document["index"][&key];
    if item.is_null() || item["crate_id"] != 0 {
        return Ok(());
    }
    if unstable(item) && seen.is_some_and(|seen| !seen.contains(&key)) {
        return Ok(());
    }
    let inner = item["inner"].as_object().context("item has no definition")?;
    let (kind, definition) = inner.iter().next().context("empty definition")?;
    let name = match (exported_name, kind.as_str()) {
        (Some(name), _) => name,
        (None, "use") => required_str(definition, "name")?,
        _ => required_str(item, "name")?,
    };
    let path = if parent.is_empty() {
        name.to_owned()
    } else {
        format!("{parent}::{name}")
    };
    if kind == "use" {
        let target = &definition["id"];
        if !target.is_null() {
            let target_id = item_key(target)?;
            if document["index"][&target_id]["crate_id"] == 0 {
                // Traverse the definition using its exported name, even when its source module is private.
                public_names(document, target, parent, Some(name), names, seen)?;
            }
        }
        return Ok(());
    }
    let paths = names.entry(key).or_default();
    // Recursive module re-exports have infinitely many spellings; keep the finite parent path.
    if paths.iter().any(|previous| path.starts_with(&format!("{previous}::"))) || !paths.insert(path.clone()) {
        return Ok(());
    }
    let children = named_children(kind, definition);
    if let Some(children) = children {
        for child in children.as_array().context("named children must be an array")? {
            if child.is_null() {
                continue;
            }
            let child_id = item_key(child)?;
            let inherit = matches!(kind.as_str(), "enum" | "variant" | "trait");
            if inherit || document["index"][&child_id]["visibility"] == "public" {
                public_names(document, child, path.clone(), None, names, seen)?;
            }
        }
    }
    Ok(())
}

pub(super) fn named_children<'a>(kind: &str, definition: &'a Value) -> Option<&'a Value> {
    match kind {
        "module" | "trait" | "impl" => definition.get("items"),
        "enum" => definition.get("variants"),
        "struct" => definition
            .pointer("/kind/plain/fields")
            .or_else(|| definition.pointer("/kind/tuple")),
        "union" => definition.get("fields"),
        "variant" => definition
            .pointer("/kind/struct/fields")
            .or_else(|| definition.pointer("/kind/tuple")),
        _ => None,
    }
}
