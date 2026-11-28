//! rustdoc JSON generation and filtering for semver-checks.
use std::{collections::BTreeSet, fs, io, path::Path, process::Command};

use anyhow::{anyhow, Context, Result};
use serde_json::Value;

use super::{
    items::{item_key, unstable},
    tooling::{find_package, library_name, successful},
    util::{required_str, CHILD_KEYS},
};

pub(super) fn rustdoc_document(
    manifest: &Path,
    features: &[String],
    metadata: &Value,
    package: &str,
    output: &Path,
) -> Result<Value> {
    let rustc = Command::new("rustc").arg("-vV").output()?;
    if !rustc.status.success() {
        return Err(anyhow!("could not determine the rustc host target"));
    }
    let version = String::from_utf8(rustc.stdout)?;
    let host = version
        .lines()
        .find_map(|line| line.strip_prefix("host: "))
        .context("rustc -vV has no host target")?;
    let target = Path::new(required_str(metadata, "target_directory")?);
    fs::create_dir_all(target)?;
    let lock = fs::OpenOptions::new()
        .create(true)
        .truncate(false)
        .write(true)
        .open(target.join(".cargo-api-check-rustdoc.lock"))?;
    // Cargo's build lock ends before we copy the JSON, so serialize that entire operation.
    lock.lock()?;
    let path = target.join(host).join("doc").join(format!(
        "{}.json",
        library_name(find_package(metadata, package, manifest)?)?
    ));
    // Discard only this generated JSON, so a failed or redirected rustdoc invocation cannot reuse a stale API.
    match fs::remove_file(&path) {
        Ok(()) => {}
        Err(err) if err.kind() == io::ErrorKind::NotFound => {}
        Err(err) => return Err(err.into()),
    }
    let mut rustdoc = Command::new("cargo");
    rustdoc
        .env("RUSTC_BOOTSTRAP", "1")
        .args(["rustdoc", "--locked", "--lib", "--manifest-path"])
        .arg(manifest)
        .args(["--target", host])
        .args(features)
        .args([
            "--",
            "-D",
            "warnings",
            "-Z",
            "unstable-options",
            "--output-format",
            "json",
        ]);
    successful(rustdoc)?;
    fs::copy(path, output)?;
    Ok(serde_json::from_reader(fs::File::open(output)?)?)
}

pub(super) fn supported_document(document: &Value, supported: &BTreeSet<String>) -> Result<Value> {
    let mut kept = supported.clone();
    // Preserve export paths through modules and re-exports, but only to collected definitions.
    kept.insert(item_key(&document["root"])?);
    loop {
        let mut changed = false;
        for (id, item) in document["index"].as_object().context("rustdoc has no index")? {
            let target = &item["inner"]["use"]["id"];
            let contains_supported = item["inner"]["module"]["items"].as_array().is_some_and(|children| {
                children
                    .iter()
                    .any(|child| item_key(child).is_ok_and(|id| kept.contains(&id)))
            });
            if !unstable(item) && (contains_supported || (!target.is_null() && kept.contains(&item_key(target)?))) {
                changed |= kept.insert(id.clone());
            }
        }
        if !changed {
            break;
        }
    }
    let mut filtered = document.clone();
    let index = filtered["index"].as_object_mut().context("rustdoc has no index")?;
    // Removed children must also leave the index: semver analysis requires variants and methods to have owners.
    index.retain(|id, item| item["crate_id"] != 0 || kept.contains(id));
    for item in index.values_mut().filter(|item| item["crate_id"] == 0) {
        filter_children(&mut item["inner"], &kept)?;
    }
    Ok(filtered)
}

fn filter_children(value: &mut Value, kept: &BTreeSet<String>) -> Result<()> {
    match value {
        Value::Object(fields) => {
            let mut stripped = false;
            for (key, value) in fields.iter_mut() {
                if let Some(children) = value.as_array_mut().filter(|_| CHILD_KEYS.contains(&key.as_str())) {
                    let mut selected = Vec::new();
                    for child in children.iter() {
                        if child.is_object() {
                            let mut child = child.clone();
                            filter_children(&mut child, kept)?;
                            selected.push(child);
                        } else if child.is_null() || kept.contains(&item_key(child)?) {
                            selected.push(child.clone());
                        } else if key == "tuple" {
                            selected.push(Value::Null);
                        } else {
                            stripped = true;
                        }
                    }
                    *children = selected;
                } else {
                    filter_children(value, kept)?;
                }
            }
            if stripped && fields.contains_key("has_stripped_fields") {
                fields.insert("has_stripped_fields".into(), Value::Bool(true));
            }
        }
        Value::Array(values) => {
            for value in values {
                filter_children(value, kept)?;
            }
        }
        _ => {}
    }
    Ok(())
}
