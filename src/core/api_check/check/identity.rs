//! Dependency source and version-family identity checks.
use std::{
    collections::{BTreeMap, BTreeSet},
    path::Path,
};

use anyhow::{anyhow, Context, Result};
use serde_json::Value;

use super::super::Reason;
use super::{tooling::library_name, util::required_str};

pub(super) fn compatibility_family(version: &str) -> Result<String> {
    let parts: Vec<_> = version.split(['.', '-', '+']).take(3).collect();
    if parts.len() != 3 || parts.iter().any(|part| part.parse::<u64>().is_err()) {
        return Err(anyhow!("invalid dependency version {version}"));
    }
    Ok(if parts[0] != "0" {
        parts[0].to_owned()
    } else if parts[1] != "0" {
        parts[..2].join(".")
    } else {
        parts.join(".")
    })
}

pub(super) fn dependency_identities(metadata: &Value, crate_name: &str) -> Result<BTreeSet<String>> {
    let candidates: Vec<_> = metadata["packages"]
        .as_array()
        .context("metadata has no packages")?
        .iter()
        .filter(|package| library_name(package).is_ok_and(|name| name == crate_name))
        .collect();
    if candidates.len() > 1 {
        return Err(anyhow!(
            "public crate {crate_name} maps to multiple Cargo packages; resolve its precise origin before releasing"
        ));
    }
    candidates
        .into_iter()
        .map(|package| {
            let family = compatibility_family(required_str(package, "version")?)?;
            let source = match package["source"].as_str() {
                Some(source) => source.to_owned(),
                None => {
                    let manifest = Path::new(required_str(package, "manifest_path")?);
                    let root = Path::new(required_str(metadata, "workspace_root")?);
                    match manifest.strip_prefix(root) {
                        Ok(relative) => format!("workspace:{}", relative.display()),
                        Err(_) => format!("path:{}", manifest.display()),
                    }
                }
            };
            Ok(format!("{source}::{family}"))
        })
        .collect()
}

pub(super) fn identity_changes(
    exposed: &BTreeMap<String, BTreeSet<String>>,
    baseline: &Value,
    current: &Value,
) -> Result<Vec<Reason>> {
    let mut changes = Vec::new();
    for name in exposed
        .keys()
        .filter(|name| !matches!(name.as_str(), "std" | "core" | "alloc"))
    {
        let before = dependency_identities(baseline, name)?;
        let after = dependency_identities(current, name)?;
        if before.is_empty() && after.is_empty() {
            return Err(anyhow!(
                "cannot identify public dependency crate {name} in Cargo metadata"
            ));
        }
        if !before.is_empty() && before != after {
            log::warn!("Public dependency identity changed for {name}: {before:?} -> {after:?}");
            changes.push(Reason::DependencyIdentityChanged {
                crate_name: name.clone(),
                paths: exposed[name].clone(),
                before,
                after,
            });
        }
    }
    Ok(changes)
}
