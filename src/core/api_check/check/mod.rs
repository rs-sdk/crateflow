//! Supported API audits and compatibility checks, including their public dependency identities.
use std::{collections::BTreeSet, fs, path::Path};

use anyhow::{Context, Result};
use serde_json::Value;

use super::{Audit, Baseline, FeatureProfile, Incompatible, Reason, ReleaseRequest};

mod graph;
mod identity;
mod items;
mod rustdoc;
mod signature;
mod tooling;
mod util;
mod walk;

#[cfg(test)]
mod tests;

use self::{
    graph::boundary_graph,
    identity::identity_changes,
    rustdoc::{rustdoc_document, supported_document},
    signature::signature_changes,
    tooling::{
        archive_baseline, cargo_metadata, feature_args, find_package, manifest_package, planned_dependency_crate,
        semver_check, unstable_features,
    },
    util::required_str,
    walk::public_dependencies,
};

/// Check the manifest's supported feature profiles and public dependency policy.
/// Returns all detected violations, or `None` when every supported profile passes.
///
/// An item is experimental if its rustdoc text contains a line exactly equal to `**Unstable.**`
/// or starting with `**Unstable:**`, for example `**Unstable:** Since 2026-10-13.`.
/// Matching is case-sensitive and does not trim whitespace. These are checker conventions,
/// not Rust feature gates or compiler stability attributes.
///
/// Experimental items are excluded from the supported API, but supported APIs that expose
/// experimental types are reported as boundary violations. With recursive checking enabled,
/// the same rules apply to reachable workspace dependency members.
pub fn boundary(manifest: &Path) -> Result<Option<Incompatible>> {
    let manifest = manifest.canonicalize()?;
    let metadata = cargo_metadata(&manifest, &[])?;
    let package = manifest_package(&metadata, &manifest)?;
    let name = required_str(package, "name")?;
    let unstable = unstable_features(package)?;
    let output = tempfile::tempdir()?;
    let mut incompatible = Incompatible {
        package: name.to_owned(),
        manifest_path: manifest.clone(),
        baseline: None,
        issues: Vec::new(),
    };
    for (index, profile) in profiles(package)?.iter().enumerate() {
        let features = feature_args(profile, &package["features"], &unstable)?;
        let resolved = cargo_metadata(&manifest, &features)?;
        let document = rustdoc_document(
            &manifest,
            &features,
            &resolved,
            name,
            &output.path().join(format!("{index}.json")),
        )?;
        incompatible.record(
            profile,
            boundary_graph(&document, package, &resolved, &features, output.path(), false)?.reasons,
        );
    }
    Ok(incompatible.into_option())
}

/// Read public dependencies from rustdoc JSON and check an optional crate allowlist.
/// Returns every dependency path and all disallowed dependency names without printing them.
///
/// Unlike [`boundary`], this audits the full public API, including items whose docs contain
/// the `**Unstable.**` or `**Unstable:**` experimental markers.
pub fn audit(path: &Path, allowed: Option<&BTreeSet<String>>) -> Result<Audit> {
    let document = serde_json::from_reader(fs::File::open(path)?)?;
    let dependencies = public_dependencies(&document)?;
    let disallowed = dependencies
        .keys()
        .filter(|name| allowed.is_some_and(|allowed| !allowed.contains(*name)))
        .cloned()
        .collect();
    Ok(Audit {
        dependencies,
        disallowed,
    })
}

/// Compare a crateflow JSON request against its baseline and planned dependency updates.
/// Returns all detected incompatibilities, or `None` when the check passes.
///
/// Uses the experimental documentation markers and matching rules described in [`boundary`].
/// Marked items are excluded from supported API comparisons, including reachable workspace
/// dependency members when recursive checking is enabled. Supported APIs that expose
/// experimental types are still reported as boundary violations.
/// With [`ReleaseRequest::experimental`] enabled, the comparison includes marked
/// items and the declared experimental features, without stable boundary restrictions.
pub fn release(request: &ReleaseRequest, baseline_override: Option<&Path>) -> Result<Option<Incompatible>> {
    let baseline_override = baseline_override.map(Path::canonicalize).transpose()?;
    let package = request.package.as_str();
    let manifest = request.manifest_path.canonicalize()?;
    let metadata = cargo_metadata(&manifest, &[])?;
    let package_metadata = find_package(&metadata, package, &manifest)?;
    let root = Path::new(required_str(&metadata, "workspace_root")?);
    let supported_profiles = profiles(package_metadata)?;
    let unstable = &request.unstable_features;
    let dependencies = &request.dependencies;
    let baseline_dir = tempfile::tempdir()?;
    let baseline_root = match baseline_override.as_deref() {
        Some(path) => path.to_path_buf(),
        None => archive_baseline(root, &request.baseline_revision, baseline_dir.path())?,
    };
    let baseline_manifest = baseline_root.join(manifest.strip_prefix(root)?);
    let baseline_metadata = cargo_metadata(&baseline_manifest, &[])?;
    let baseline_package = find_package(&baseline_metadata, package, &baseline_manifest)?;
    let mut incompatible = Incompatible {
        package: package.to_owned(),
        manifest_path: manifest.clone(),
        baseline: Some(match baseline_override {
            Some(path) => Baseline::Checkout(path),
            None => Baseline::Revision(request.baseline_revision.clone()),
        }),
        issues: Vec::new(),
    };
    let baseline_supported = !baseline_package["metadata"]["api-check"].is_null();
    let baseline_profiles = if baseline_supported {
        profiles(baseline_package)?
    } else {
        Vec::new()
    };
    if baseline_supported {
        for profile in &baseline_profiles {
            if !supported_profiles.iter().any(|current| same_profile(profile, current)) {
                log::warn!("Supported feature profile removed: {profile:?}");
                incompatible.record(profile, [Reason::ProfileRemoved]);
            }
        }
    }
    for (profile_index, profile) in supported_profiles.iter().enumerate() {
        let mut selected = profile.clone();
        if request.experimental {
            selected.features.extend(unstable.iter().cloned());
        }
        let current_features = feature_args(
            &selected,
            &package_metadata["features"],
            if request.experimental { &[] } else { unstable },
        )?;
        log::info!("Checking {package}, features: {current_features:?}");
        let current_metadata = cargo_metadata(&manifest, &current_features)?;
        let current_json = baseline_dir.path().join(format!("current-{profile_index}.json"));
        let baseline_json = baseline_dir.path().join(format!("baseline-{profile_index}.json"));
        let document = rustdoc_document(&manifest, &current_features, &current_metadata, package, &current_json)?;
        let current_graph = boundary_graph(
            &document,
            package_metadata,
            &current_metadata,
            &current_features,
            baseline_dir.path(),
            request.experimental,
        )?;
        incompatible.record(profile, current_graph.reasons);
        if baseline_supported && !baseline_profiles.iter().any(|baseline| same_profile(baseline, profile)) {
            // A newly supported configuration has no prior compatibility promise, but must pass the boundary audit.
            continue;
        }
        let baseline_features = if request.experimental {
            let mut selected = profile.clone();
            let excluded = unstable_features(baseline_package)?;
            if excluded
                .iter()
                .any(|feature| package_metadata["features"].get(feature).is_none())
            {
                incompatible.record(profile, [Reason::ProfileRemoved]);
            }
            selected.features.extend(excluded);
            feature_args(&selected, &baseline_package["features"], &[])?
        } else {
            current_features.clone()
        };
        let baseline_metadata = cargo_metadata(&baseline_manifest, &baseline_features)?;
        let before = rustdoc_document(
            &baseline_manifest,
            &baseline_features,
            &baseline_metadata,
            package,
            &baseline_json,
        )?;
        let baseline_graph = boundary_graph(
            &before,
            baseline_package,
            &baseline_metadata,
            &baseline_features,
            baseline_dir.path(),
            request.experimental,
        )?;
        let mut exposed = baseline_graph.dependencies.clone();
        for (name, paths) in &current_graph.dependencies {
            exposed.entry(name.clone()).or_default().extend(paths.clone());
        }
        log::info!(
            "Public dependency crates: {}",
            exposed.keys().cloned().collect::<Vec<_>>().join(", ")
        );
        for dependency in dependencies {
            let name = dependency.name.as_str();
            let Some(crate_name) = planned_dependency_crate(&current_metadata, name)? else {
                continue;
            };
            if dependency.breaking
                || (request.experimental
                    && dependency.experimental_breaking
                    && (current_graph.experimental_dependencies.contains(crate_name)
                        || baseline_graph.experimental_dependencies.contains(crate_name)))
            {
                let Some(paths) = exposed.get(crate_name) else { continue };
                log::warn!(
                    "Breaking public dependency {name}: {}",
                    paths.iter().cloned().collect::<Vec<_>>().join(", ")
                );
                incompatible.record(
                    profile,
                    [Reason::BreakingDependency {
                        dependency: dependency.clone(),
                        crate_name: crate_name.to_owned(),
                        paths: paths.clone(),
                    }],
                );
            }
        }
        incompatible.record(
            profile,
            identity_changes(&exposed, &baseline_metadata, &current_metadata)?,
        );
        incompatible.record(
            profile,
            signature_changes(&baseline_graph.signatures, &current_graph.signatures),
        );
        for (name, (before, supported)) in &baseline_graph.documents {
            let Some((after, current_supported)) = current_graph.documents.get(name) else {
                log::warn!("Supported dependency API disappeared: {name}");
                incompatible.record(
                    profile,
                    [Reason::SupportedDependencyRemoved {
                        crate_name: name.clone(),
                    }],
                );
                continue;
            };
            fs::write(
                &baseline_json,
                serde_json::to_vec(&supported_document(before, supported)?)?,
            )?;
            fs::write(
                &current_json,
                serde_json::to_vec(&supported_document(after, current_supported)?)?,
            )?;
            log::info!("Comparing supported API of {name}");
            if let Some(output) = semver_check(&baseline_json, &current_json)? {
                incompatible.record(
                    profile,
                    [Reason::SemverCheck {
                        crate_name: name.clone(),
                        output,
                    }],
                );
            }
        }
    }
    Ok(incompatible.into_option())
}

fn profiles(package: &Value) -> Result<Vec<FeatureProfile>> {
    let profiles = package["metadata"]["api-check"]["profiles"]
        .as_array()
        .filter(|profiles| !profiles.is_empty())
        .context("package.metadata.api-check.profiles must describe the supported stable feature profiles")?;
    serde_json::from_value(Value::Array(profiles.clone())).context("Invalid package.metadata.api-check.profiles")
}

fn same_profile(before: &FeatureProfile, after: &FeatureProfile) -> bool {
    before.default_features == after.default_features
        && before.features.iter().collect::<BTreeSet<_>>() == after.features.iter().collect::<BTreeSet<_>>()
}
