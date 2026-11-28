//! Normalized signatures of the supported public API.
use std::collections::{BTreeMap, BTreeSet};

use anyhow::{Context, Result};
use serde_json::Value;

use super::super::Reason;
#[cfg(test)]
use super::walk::walk_api;
use super::{
    items::{item_key, named_children, public_names, type_definition},
    util::{required_str, string_array, CHILD_KEYS},
};

pub(super) fn item_signatures(document: &Value, seen: &BTreeSet<String>) -> Result<BTreeMap<String, Value>> {
    let mut names = BTreeMap::new();
    public_names(document, &document["root"], String::new(), None, &mut names, Some(seen))?;
    for id in seen {
        let item = &document["index"][id];
        if item["crate_id"] == 0
            && !names.contains_key(id)
            && item["inner"].as_object().is_some_and(|inner| {
                inner
                    .keys()
                    .any(|kind| matches!(kind.as_str(), "struct" | "enum" | "union" | "trait" | "type_alias"))
            })
        {
            // A returned type can expose fields and methods even when its defining module is private.
            let mut path = string_array(&document["paths"][id]["path"])?;
            let name = path.pop().context("reachable type has no canonical path")?;
            public_names(
                document,
                &Value::String(id.clone()),
                path.join("::"),
                Some(&name),
                &mut names,
                Some(seen),
            )?;
        }
    }
    let mut parents = BTreeMap::new();
    for (id, item) in document["index"].as_object().context("rustdoc has no index")? {
        if let Some(inner) = item["inner"].as_object() {
            for (kind, definition) in inner {
                if let Some(children) = named_children(kind, definition).and_then(Value::as_array) {
                    for child in children.iter().filter(|child| !child.is_null()) {
                        parents.insert(item_key(child)?, id.clone());
                    }
                }
            }
        }
    }
    let mut signatures = BTreeMap::new();
    for id in seen {
        let item = &document["index"][id];
        if item["crate_id"].as_u64() != Some(0) {
            continue;
        }
        let inner = item["inner"].as_object().context("item has no definition")?;
        let (kind, definition) = inner.iter().next().context("item has no definition")?;
        let inherited = inherited_parameters(document, id, &parents)?;
        if kind == "impl" {
            let mut parameters = inherited.clone();
            bind_parameters(&definition["generics"]["params"], &mut parameters)?;
            let target = normalized_type(&definition["for"], document, &names, &parameters)?;
            let trait_type = normalized_type(&definition["trait"], document, &names, &parameters)?;
            let path = format!("impl {trait_type} for {target}");
            let impl_signature = signature(kind, definition, document, &names, &inherited)?;
            if !definition["trait"].is_null() {
                signatures.insert(path.clone(), impl_signature.clone());
            }
            for method in definition["items"].as_array().context("impl has no items")? {
                let method_id = item_key(method)?;
                if !seen.contains(&method_id) {
                    continue;
                }
                let method = &document["index"][method_id];
                let definition = method["inner"].as_object().context("impl item has no definition")?;
                let (kind, definition) = definition.iter().next().context("empty impl item")?;
                signatures.insert(
                    format!("{path}::{}", required_str(method, "name")?),
                    serde_json::json!({"impl": impl_signature, "item": signature(kind, definition, document, &names, &parameters)?}),
                );
            }
        } else if let Some(paths) = names
            .get(id)
            .filter(|_| !matches!(kind.as_str(), "module" | "use" | "macro" | "proc_macro"))
        {
            let mut signature = signature(kind, definition, document, &names, &inherited)?;
            if type_definition(item) {
                signature["identity"] = serde_json::json!({"resolved_identity": paths});
            }
            for path in paths {
                signatures.insert(path.clone(), signature.clone());
            }
        }
    }
    Ok(signatures)
}

fn signature(
    kind: &str,
    definition: &Value,
    document: &Value,
    names: &BTreeMap<String, BTreeSet<String>>,
    parameters: &BTreeMap<String, String>,
) -> Result<Value> {
    let mut value = definition.clone();
    let shape = definition["kind"].as_str().or_else(|| {
        definition["kind"]
            .as_object()
            .and_then(|value| value.keys().next().map(String::as_str))
    });
    if let Some(fields) = value.as_object_mut() {
        for member in CHILD_KEYS.into_iter().filter(|key| *key != "tuple").chain([
            "kind",
            "has_body",
            "provided_trait_methods",
            "blanket_impl",
        ]) {
            fields.remove(member);
        }
    }
    if let Some(inputs) = value.pointer_mut("/sig/inputs").filter(|_| kind == "function") {
        let types = inputs
            .as_array()
            .context("function inputs must be an array")?
            .iter()
            .map(|input| {
                input
                    .as_array()
                    .and_then(|input| input.get(1))
                    .cloned()
                    .context("unknown function input shape")
            })
            .collect::<Result<Vec<Value>>>()?;
        *inputs = Value::Array(types);
    }
    Ok(serde_json::json!({"kind": kind, "shape": shape, "type": normalized_type(&value, document, names, parameters)?}))
}

fn inherited_parameters(
    document: &Value,
    id: &str,
    parents: &BTreeMap<String, String>,
) -> Result<BTreeMap<String, String>> {
    let Some(parent) = parents.get(id) else {
        return Ok(BTreeMap::new());
    };
    let mut parameters = inherited_parameters(document, parent, parents)?;
    if let Some(inner) = document["index"][parent]["inner"].as_object() {
        for definition in inner.values() {
            bind_parameters(&definition["generics"]["params"], &mut parameters)?;
        }
    }
    Ok(parameters)
}

fn bind_parameters(params: &Value, parameters: &mut BTreeMap<String, String>) -> Result<()> {
    if let Some(params) = params.as_array() {
        let offset = parameters.len();
        for (position, param) in params.iter().enumerate() {
            parameters.insert(
                required_str(param, "name")?.to_owned(),
                format!("parameter{}", offset + position),
            );
        }
    }
    Ok(())
}

fn normalized_type(
    value: &Value,
    document: &Value,
    names: &BTreeMap<String, BTreeSet<String>>,
    parameters: &BTreeMap<String, String>,
) -> Result<Value> {
    match value {
        Value::Object(fields) => {
            let mut parameters = parameters.clone();
            bind_parameters(&value["generics"]["params"], &mut parameters)?;
            bind_parameters(&value["generic_params"], &mut parameters)?;
            let mut normalized = serde_json::Map::new();
            for (key, value) in fields {
                if key == "id" {
                    let id = item_key(value)?;
                    let path = match names.get(&id) {
                        Some(paths) if document["index"][&id]["crate_id"] == 0 => serde_json::json!(paths),
                        _ => Value::String(
                            string_array(&document["paths"][&id]["path"])
                                .with_context(|| format!("cannot normalize type {id}"))?
                                .join("::"),
                        ),
                    };
                    normalized.insert("resolved_identity".into(), path);
                } else if matches!(
                    key.as_str(),
                    "generic" | "lifetime" | "outlives" | "param" | "len" | "expr" | "default"
                ) || (key == "name"
                    && fields.get("kind").is_some_and(|kind| {
                        kind.get("type").is_some() || kind.get("lifetime").is_some() || kind.get("const").is_some()
                    }))
                {
                    // shortcut: compound const expressions stay textual; parse them when supporting generic const expressions.
                    let rename = |value: &Value| {
                        value
                            .as_str()
                            .and_then(|name| parameters.get(name))
                            .map_or_else(|| value.clone(), |name| Value::String(name.clone()))
                    };
                    normalized.insert(
                        key.clone(),
                        match value {
                            Value::Array(values) => Value::Array(values.iter().map(rename).collect()),
                            Value::String(_) => rename(value),
                            _ => normalized_type(value, document, names, &parameters)?,
                        },
                    );
                } else if key != "path" || !fields.contains_key("id") {
                    normalized.insert(key.clone(), normalized_type(value, document, names, &parameters)?);
                }
            }
            Ok(Value::Object(normalized))
        }
        Value::Array(values) => values
            .iter()
            .map(|value| normalized_type(value, document, names, parameters))
            .collect::<Result<Vec<_>>>()
            .map(Value::Array),
        _ => Ok(value.clone()),
    }
}

pub(super) fn signature_changes(before: &BTreeMap<String, Value>, after: &BTreeMap<String, Value>) -> Vec<Reason> {
    let mut changes = Vec::new();
    for (path, signature) in before {
        let current = after.get(path).or_else(|| matching_impl(path, signature, after));
        if !current.is_some_and(|current| same_signature(signature, current)) {
            log::warn!("Public type signature changed or disappeared: {path}");
            changes.push(Reason::SignatureChanged {
                path: path.clone(),
                before: signature.clone(),
                after: current.cloned(),
            });
        }
    }
    changes
}

fn matching_impl<'a>(path: &str, signature: &Value, after: &'a BTreeMap<String, Value>) -> Option<&'a Value> {
    if !path.starts_with("impl ") {
        return None;
    }
    // Impl keys contain type names, so an added export can change their spelling.
    after.iter().find_map(|(candidate, value)| {
        (candidate.starts_with("impl ")
            && (signature.get("item").is_none() || path.rsplit("::").next() == candidate.rsplit("::").next())
            && same_signature(signature, value))
        .then_some(value)
    })
}

fn same_signature(before: &Value, after: &Value) -> bool {
    match (before, after) {
        (Value::Object(before), Value::Object(after)) => {
            before.len() == after.len()
                && before.iter().all(|(key, value)| {
                    after.get(key).is_some_and(|current| {
                        if let ("resolved_identity", Value::Array(before), Value::Array(after)) =
                            (key.as_str(), value, current)
                        {
                            before.iter().all(|path| after.contains(path))
                        } else {
                            same_signature(value, current)
                        }
                    })
                })
        }
        (Value::Array(before), Value::Array(after)) => {
            before.len() == after.len()
                && before
                    .iter()
                    .zip(after)
                    .all(|(before, after)| same_signature(before, after))
        }
        _ => before == after,
    }
}

#[cfg(test)]
pub(super) fn unchanged_types(before: &Value, after: &Value) -> Result<bool> {
    Ok(signature_changes(&type_signatures(before)?, &type_signatures(after)?).is_empty())
}

#[cfg(test)]
pub(super) fn type_signatures(document: &Value) -> Result<BTreeMap<String, Value>> {
    item_signatures(document, &walk_api(document)?.seen)
}
