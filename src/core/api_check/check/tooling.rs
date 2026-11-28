//! Cargo metadata, feature, and baseline-archive helpers.
use std::{
    collections::BTreeSet,
    io::{self, Write},
    path::{Path, PathBuf},
    process::{Command, Output, Stdio},
};

use anyhow::{anyhow, Context, Result};
use serde_json::Value;

use super::{
    super::{git_root, metadata, FeatureProfile},
    util::{opt_string_array, required_str},
};

pub(super) fn cargo_metadata(manifest: &Path, features: &[String]) -> Result<Value> {
    Ok(serde_json::to_value(metadata(Some(manifest), features)?)?)
}

fn manifest_matches(package: &Value, manifest: &Path) -> bool {
    package["manifest_path"]
        .as_str()
        .is_some_and(|path| Path::new(path).canonicalize().is_ok_and(|path| path == manifest))
}

pub(super) fn manifest_package<'a>(metadata: &'a Value, manifest: &Path) -> Result<&'a Value> {
    let manifest = manifest.canonicalize()?;
    metadata["packages"]
        .as_array()
        .context("metadata has no packages")?
        .iter()
        .find(|package| manifest_matches(package, &manifest))
        .context("manifest package missing from metadata")
}

pub(super) fn find_package<'a>(metadata: &'a Value, name: &str, manifest: &Path) -> Result<&'a Value> {
    let manifest = manifest.canonicalize()?;
    metadata["packages"]
        .as_array()
        .context("metadata has no packages")?
        .iter()
        .find(|package| package["name"] == name && manifest_matches(package, &manifest))
        .with_context(|| format!("package {name} missing from metadata"))
}

pub(super) fn library_name(package: &Value) -> Result<&str> {
    package["targets"]
        .as_array()
        .context("package has no targets")?
        .iter()
        .find(|target| is_library(target))
        .and_then(|target| target["name"].as_str())
        .context("package has no library target")
}

fn is_library(target: &Value) -> bool {
    target["kind"].as_array().is_some_and(|kinds| {
        kinds.iter().any(|kind| {
            matches!(
                kind.as_str(),
                Some("lib" | "rlib" | "dylib" | "staticlib" | "cdylib" | "proc-macro")
            )
        })
    })
}

pub(super) fn planned_dependency_crate<'a>(metadata: &'a Value, name: &str) -> Result<Option<&'a str>> {
    let members = metadata["workspace_members"]
        .as_array()
        .context("metadata has no workspace members")?;
    let mut matches = metadata["packages"]
        .as_array()
        .context("metadata has no packages")?
        .iter()
        .filter(|package| package["name"] == name && members.contains(&package["id"]));
    let package = matches
        .next()
        .with_context(|| format!("planned dependency {name} is not a workspace member"))?;
    if matches.next().is_some() {
        return Err(anyhow!("planned dependency {name} is ambiguous"));
    }
    let targets = package["targets"].as_array().context("package has no targets")?;
    let libraries: Vec<_> = targets.iter().filter(|target| is_library(target)).collect();
    match libraries.as_slice() {
        [] => Ok(None),
        [library] => Ok(Some(required_str(library, "name")?)),
        _ => Err(anyhow!("planned dependency {name} has multiple library targets")),
    }
}

pub(super) fn unstable_features(package: &Value) -> Result<Vec<String>> {
    opt_string_array(package["metadata"]["crateflow"].get("unstable-features"))
}

pub(super) fn feature_args(profile: &FeatureProfile, features: &Value, unstable: &[String]) -> Result<Vec<String>> {
    let defaults = profile.default_features;
    let selected = &profile.features;
    let mut pending = selected.clone();
    if defaults {
        pending.push("default".into());
    }
    let mut seen = BTreeSet::new();
    while let Some(feature) = pending.pop() {
        if !seen.insert(feature.clone()) {
            continue;
        }
        if unstable.contains(&feature) {
            return Err(anyhow!("stable API profile enables excluded feature {feature}"));
        }
        if let Some(values) = features[&feature].as_array() {
            pending.extend(
                values
                    .iter()
                    .filter_map(Value::as_str)
                    .filter(|value| features.get(value).is_some())
                    .map(str::to_owned),
            );
        } else if feature != "default" {
            return Err(anyhow!("unknown stable profile feature {feature}"));
        }
    }
    let mut args = Vec::new();
    if !defaults {
        args.push("--no-default-features".into());
    }
    if !selected.is_empty() {
        args.extend(["--features".into(), selected.join(",")]);
    }
    Ok(args)
}

pub(super) fn archive_baseline(root: &Path, revision: &str, destination: &Path) -> Result<PathBuf> {
    let repository_root = git_root(root)?;
    let mut archive = Command::new("git")
        .current_dir(&repository_root)
        .args(["archive", "--format=tar", "--", revision])
        .stdout(Stdio::piped())
        .spawn()?;
    let extracted = {
        let mut tar = tar::Archive::new(archive.stdout.take().context("git archive has no stdout")?);
        tar.unpack(destination).and_then(|()| {
            // Git may still be writing padding after the archive's end marker.
            io::copy(&mut tar.into_inner(), &mut io::sink()).map(|_| ())
        })
    };
    let archived = archive.wait()?;
    extracted.with_context(|| format!("could not extract baseline {revision}"))?;
    if !archived.success() {
        return Err(anyhow!(
            "could not extract baseline {revision}; the release tag must exist locally"
        ));
    }
    Ok(destination.join(root.strip_prefix(&repository_root)?))
}

pub(super) fn successful(mut command: Command) -> Result<()> {
    let status = command.status()?;
    if !status.success() {
        return Err(anyhow!("{command:?} failed: {status}"));
    }
    Ok(())
}

pub(super) fn semver_check(before: &Path, after: &Path) -> Result<Option<Output>> {
    let output = Command::new("cargo")
        .args(["semver-checks", "check-release", "--current-rustdoc"])
        .arg(after)
        .arg("--baseline-rustdoc")
        .arg(before)
        .args(["--release-type", "minor", "--color", "never"])
        .output()?;
    io::stdout().write_all(&output.stdout)?;
    io::stderr().write_all(&output.stderr)?;
    match output.status.code() {
        Some(0) => Ok(None),
        // cargo-semver-checks 0.51+ distinguishes detected breaks from tool failures.
        Some(100) => Ok(Some(output)),
        _ => Err(anyhow!(
            "cargo-semver-checks failed without a completed compatibility verdict: {}",
            output.status
        )),
    }
}
