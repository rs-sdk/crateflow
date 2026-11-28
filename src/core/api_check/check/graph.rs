//! Construction of the supported-API graph for a rustdoc document.
use std::{
    collections::{BTreeMap, BTreeSet},
    fs,
    path::Path,
};

use anyhow::{anyhow, Context, Result};
use serde_json::Value;

use super::super::Reason;
use super::{
    items::{item_key, item_path, public_names, resolve_item, type_definition, unstable},
    rustdoc::rustdoc_document,
    signature::item_signatures,
    tooling::{library_name, unstable_features},
    util::{opt_string_array, required_str, string_array},
    walk::{walk_items, walk_supported},
};

pub(super) struct SupportedGraph {
    pub(super) reasons: Vec<Reason>,
    pub(super) dependencies: BTreeMap<String, BTreeSet<String>>,
    pub(super) experimental_dependencies: BTreeSet<String>,
    pub(super) signatures: BTreeMap<String, Value>,
    pub(super) documents: BTreeMap<String, (Value, BTreeSet<String>)>,
}

pub(super) fn boundary_graph(
    document: &Value,
    package: &Value,
    metadata: &Value,
    features: &[String],
    output: &Path,
    experimental: bool,
) -> Result<SupportedGraph> {
    // An isolated consumer excludes workspace and dev-only feature unification from the library contract.
    let consumer = tempfile::tempdir()?;
    fs::copy(
        Path::new(required_str(metadata, "workspace_root")?).join("Cargo.lock"),
        consumer.path().join("Cargo.lock"),
    )?;
    fs::create_dir(consumer.path().join("src"))?;
    fs::write(consumer.path().join("src/lib.rs"), "")?;
    let selected = features
        .windows(2)
        .find(|args| args[0] == "--features")
        .map(|args| args[1].split(',').collect::<Vec<_>>())
        .unwrap_or_default();
    let manifest = consumer.path().join("Cargo.toml");
    let dependency_dir = Path::new(required_str(package, "manifest_path")?)
        .parent()
        .context("package manifest has no parent")?;
    fs::write(
        &manifest,
        format!(
            "[package]\nname = \"api-check-consumer\"\nversion = \"0.0.0\"\nedition = \"2024\"\n[workspace]\n[dependencies]\napi = {{ package = {}, path = {}, default-features = {}, features = {} }}\n",
            serde_json::to_string(required_str(package, "name")?)?,
            serde_json::to_string(&dependency_dir.to_string_lossy())?,
            !features.iter().any(|arg| arg == "--no-default-features"),
            serde_json::to_string(&selected)?,
        ),
    )?;
    // Only this temporary copied lock may change to incorporate the isolated consumer.
    let mut resolved = serde_json::to_value(cargo_metadata::MetadataCommand::new().manifest_path(&manifest).exec()?)?;
    resolved["workspace_members"] = metadata["workspace_members"].clone();
    resolved["target_directory"] = metadata["target_directory"].clone();
    api_graph(
        document,
        &package["metadata"]["api-check"],
        &resolved,
        experimental,
        |dependency| {
            let node = resolved_node(&resolved, dependency)?;
            let features = string_array(&node["features"])?;
            let mut args = vec!["--no-default-features".into()];
            if !features.is_empty() {
                args.extend(["--features".into(), features.join(",")]);
            }
            let name = required_str(dependency, "name")?;
            rustdoc_document(
                Path::new(required_str(dependency, "manifest_path")?),
                &args,
                &resolved,
                name,
                &output.join(format!("dependency-{}.json", library_name(dependency)?)),
            )
        },
    )
}

#[cfg(test)]
pub(super) fn supported_graph(
    document: &Value,
    policy: &Value,
    metadata: &Value,
    load: impl FnMut(&Value) -> Result<Value>,
) -> Result<SupportedGraph> {
    api_graph(document, policy, metadata, false, load)
}

fn api_graph(
    document: &Value,
    policy: &Value,
    metadata: &Value,
    experimental: bool,
    mut load: impl FnMut(&Value) -> Result<Value>,
) -> Result<SupportedGraph> {
    let read_list = |key: &str| opt_string_array(policy.get(key));
    let allowed_types = read_list("allowed-unstable-types")?;
    let allowed_crates = read_list("allowed-unstable-crates")?;
    let recursive = policy.get("recursive").map_or(Ok(false), |value| {
        value.as_bool().context("api-check.recursive must be a boolean")
    })?;
    let root = walk_items(document, &[document["root"].clone()], !experimental)?;
    let mut graph = SupportedGraph {
        reasons: root
            .unsupported
            .into_iter()
            .map(|path| Reason::ExperimentalType { path })
            .collect(),
        dependencies: root.dependencies.clone(),
        experimental_dependencies: BTreeSet::new(),
        signatures: item_signatures(document, &root.seen)?,
        documents: BTreeMap::from([(
            required_str(&document["index"][item_key(&document["root"])?], "name")?.to_owned(),
            (document.clone(), root.seen.clone()),
        )]),
    };
    let mut pending: Vec<_> = root.dependencies.into_iter().collect();
    let mut documents = BTreeMap::new();
    let mut seen = BTreeSet::new();
    while let Some((name, paths)) = pending.pop() {
        let Some(dependency) = workspace_library(metadata, &name)? else {
            // shortcut: third-party members are not expanded; extend loading if workspace-only plumbing becomes insufficient.
            continue;
        };
        if experimental {
            let excluded = unstable_features(dependency)?;
            let node = resolved_node(metadata, dependency)?;
            if string_array(&node["features"])?
                .iter()
                .any(|feature| excluded.contains(feature))
            {
                graph.experimental_dependencies.insert(name.clone());
            }
        }
        if !documents.contains_key(&name) {
            documents.insert(name.clone(), load(dependency)?);
        }
        let document = &documents[&name];
        let mut names = BTreeMap::new();
        public_names(document, &document["root"], String::new(), None, &mut names, None)?;
        let mut allowed_ids = BTreeSet::new();
        for path in allowed_types
            .iter()
            .filter(|path| path.starts_with(&format!("{name}::")))
        {
            allowed_ids.insert(resolve_item(document, &names, path)?);
        }
        let provisional = required_str(dependency, "version")?.starts_with("0.");
        let blanket = allowed_crates.contains(&name);
        let supported = if provisional || experimental {
            None
        } else {
            Some(walk_supported(document, &[document["root"].clone()])?.seen)
        };
        for path in paths {
            let id = resolve_item(document, &names, &path)?;
            if !seen.insert((name.clone(), id.clone())) {
                continue;
            }
            let item = &document["index"][&id];
            if !experimental
                && (unstable(item)
                    || (provisional && !blanket && !allowed_ids.contains(&id))
                    || supported.as_ref().is_some_and(|items| !items.contains(&id)))
            {
                log::warn!("Stable API exposes experimental plumbing item {path}");
                let crate_name = name.clone();
                graph.reasons.push(if unstable(item) {
                    Reason::ExperimentalDependencyItem { crate_name, path }
                } else if provisional && !blanket && !allowed_ids.contains(&id) {
                    Reason::UnlistedDependencyItem { crate_name, path }
                } else {
                    Reason::UnsupportedDependencyItem { crate_name, path }
                });
                continue;
            }
            if recursive {
                let walk = walk_items(document, &[Value::String(id)], !experimental)?;
                graph.reasons.extend(
                    walk.unsupported
                        .into_iter()
                        .map(|path| Reason::ExperimentalType { path }),
                );
                if !experimental && provisional && !blanket {
                    for id in &walk.seen {
                        let item = &document["index"][id];
                        if item["crate_id"] == 0 && type_definition(item) && !allowed_ids.contains(id) {
                            let path = names
                                .get(id)
                                .and_then(|paths| paths.first())
                                .cloned()
                                .unwrap_or_else(|| item_path(document, id));
                            log::warn!("Supported member of {name} exposes experimental plumbing type {path}");
                            graph.reasons.push(Reason::UnlistedDependencyType {
                                crate_name: name.clone(),
                                path,
                            });
                        }
                    }
                }
                graph.signatures.extend(item_signatures(document, &walk.seen)?);
                graph
                    .documents
                    .entry(name.clone())
                    .or_insert_with(|| (document.clone(), BTreeSet::new()))
                    .1
                    .extend(walk.seen);
                for (crate_name, paths) in &walk.dependencies {
                    graph
                        .dependencies
                        .entry(crate_name.clone())
                        .or_default()
                        .extend(paths.clone());
                }
                pending.extend(walk.dependencies);
            }
        }
    }
    Ok(graph)
}

fn resolved_node<'a>(metadata: &'a Value, dependency: &Value) -> Result<&'a Value> {
    metadata["resolve"]["nodes"]
        .as_array()
        .context("metadata has no resolved nodes")?
        .iter()
        .find(|node| node["id"] == dependency["id"])
        .context("public dependency has no resolved features")
}

fn workspace_library<'a>(metadata: &'a Value, name: &str) -> Result<Option<&'a Value>> {
    let members = metadata["workspace_members"]
        .as_array()
        .context("metadata has no workspace members")?;
    let mut matches = metadata["packages"]
        .as_array()
        .context("metadata has no packages")?
        .iter()
        .filter(|package| {
            members.contains(&package["id"]) && library_name(package).is_ok_and(|library| library == name)
        });
    let result = matches.next();
    if matches.next().is_some() {
        return Err(anyhow!("ambiguous workspace library {name}"));
    }
    Ok(result)
}
