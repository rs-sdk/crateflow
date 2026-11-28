//! Traversal of rustdoc JSON into the set of publicly reachable items.
use std::collections::{BTreeMap, BTreeSet};

use anyhow::{anyhow, Context, Result};
use serde_json::Value;

use super::{
    items::{item_key, item_path, type_definition, unstable},
    util::{required_str, CHILD_KEYS},
};

pub(super) struct ApiWalk<'a> {
    document: &'a Value,
    pub(super) seen: BTreeSet<String>,
    pub(super) dependencies: BTreeMap<String, BTreeSet<String>>,
    supported_only: bool,
    pub(super) unsupported: BTreeSet<String>,
}

pub(super) fn public_dependencies(document: &Value) -> Result<BTreeMap<String, BTreeSet<String>>> {
    Ok(walk_api(document)?.dependencies)
}

pub(super) fn walk_api(document: &Value) -> Result<ApiWalk<'_>> {
    walk_items(document, &[document["root"].clone()], false)
}

pub(super) fn walk_supported<'a>(document: &'a Value, roots: &[Value]) -> Result<ApiWalk<'a>> {
    walk_items(document, roots, true)
}

pub(super) fn walk_items<'a>(document: &'a Value, roots: &[Value], supported_only: bool) -> Result<ApiWalk<'a>> {
    if document["format_version"].as_u64() != Some(61) {
        return Err(anyhow!(
            "the API walker requires rustdoc JSON format 61; review schema changes before updating it"
        ));
    }
    if document["includes_private"].as_bool() != Some(false) {
        return Err(anyhow!("rustdoc JSON must omit private items"));
    }
    let mut walk = ApiWalk {
        document,
        seen: BTreeSet::new(),
        dependencies: BTreeMap::new(),
        supported_only,
        unsupported: BTreeSet::new(),
    };
    for root in roots {
        walk.visit(root, false)?;
    }
    Ok(walk)
}

impl ApiWalk<'_> {
    fn visit(&mut self, id: &Value, public_only: bool) -> Result<()> {
        if id.is_null() {
            return Ok(());
        }
        let key = item_key(id)?;
        let item = &self.document["index"][&key];
        if public_only && !item.is_null() && item["visibility"] != "public" {
            return Ok(());
        }
        if self.supported_only && unstable(item) {
            if !public_only && type_definition(item) {
                let path = item_path(self.document, &key);
                log::warn!("Stable API refers to experimental type {path}");
                self.unsupported.insert(path);
            }
            return Ok(());
        }
        // Rustdoc gives instantiated blanket impls the local crate ID, so use their trait's origin.
        if !item["inner"]["impl"]["blanket_impl"].is_null() {
            let trait_id = item_key(&item["inner"]["impl"]["trait"]["id"])?;
            let origin = self.document["index"][&trait_id]["crate_id"]
                .as_u64()
                .or_else(|| self.document["paths"][&trait_id]["crate_id"].as_u64())
                .context("blanket trait has no crate identity")?;
            if origin != 0 {
                return Ok(());
            }
        }
        if !self.seen.insert(key.clone()) {
            return Ok(());
        }
        let summary = &self.document["paths"][&key];
        let crate_id = item["crate_id"]
            .as_u64()
            .or_else(|| summary["crate_id"].as_u64())
            .with_context(|| format!("rustdoc item {key} has no crate identity"))?;
        if crate_id != 0 {
            let name = required_str(&self.document["external_crates"][crate_id.to_string()], "name")?;
            let path = summary["path"].as_array().map_or_else(
                || format!("{name}::{}", item["name"].as_str().unwrap_or("impl")),
                |parts| parts.iter().filter_map(Value::as_str).collect::<Vec<_>>().join("::"),
            );
            self.dependencies.entry(name.to_owned()).or_default().insert(path);
            if item["inner"]["impl"].is_null() {
                return Ok(());
            }
        }
        let inner = item["inner"]
            .as_object()
            .with_context(|| format!("rustdoc item {key} has no definition"))?;
        if inner.len() != 1 {
            return Err(anyhow!("rustdoc item {key} has an unknown definition shape"));
        }
        let (kind, value) = inner.iter().next().context("empty item definition")?;
        match kind.as_str() {
            "module" => self.children(&value["items"], true),
            "impl" => {
                let mut signature = value.clone();
                signature.as_object_mut().context("invalid impl")?.remove("items");
                self.scan(&signature)?;
                self.children(&value["items"], value["trait"].is_null())
            }
            "struct" | "union" => {
                let mut definition = value.clone();
                // Ordinary rustdoc output strips private fields; verify visibility on any fields that remain.
                if let Some(fields) = definition.pointer_mut("/kind/plain/fields") {
                    self.children(fields, true)?;
                    *fields = Value::Array(Vec::new());
                }
                if let Some(fields) = definition.get_mut("fields") {
                    self.children(fields, true)?;
                    *fields = Value::Array(Vec::new());
                }
                self.scan(&definition)
            }
            "enum" | "variant" | "function" | "type_alias" | "trait" | "trait_alias" | "struct_field"
            | "assoc_type" | "assoc_const" | "constant" | "static" | "extern_type" | "use" | "macro" | "proc_macro"
            | "primitive" | "keyword" => self.scan(value),
            _ => Err(anyhow!(
                "unsupported rustdoc item kind {kind}; update the API walker before releasing"
            )),
        }
    }

    fn children(&mut self, ids: &Value, public_only: bool) -> Result<()> {
        for id in ids.as_array().context("rustdoc child IDs must be an array")? {
            self.visit(id, public_only)?;
        }
        Ok(())
    }

    fn scan(&mut self, value: &Value) -> Result<()> {
        match value {
            Value::Object(fields) => {
                for (key, value) in fields {
                    match key.as_str() {
                        "id" => self.visit(value, false)?,
                        _ if CHILD_KEYS.contains(&key.as_str()) && value.is_array() => {
                            for child in value.as_array().context("expected child IDs")? {
                                if child.is_number() || child.is_string() || child.is_null() {
                                    self.visit(child, false)?;
                                } else {
                                    self.scan(child)?;
                                }
                            }
                        }
                        _ => self.scan(value)?,
                    }
                }
            }
            Value::Array(values) => {
                for value in values {
                    self.scan(value)?;
                }
            }
            _ => {}
        }
        Ok(())
    }
}
