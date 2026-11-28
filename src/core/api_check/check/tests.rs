//! Tests for the supported-API graph, signatures, and identities.
use std::{
    collections::{BTreeMap, BTreeSet},
    fs,
    path::{Path, PathBuf},
    process::Command,
};

use anyhow::Result;
use serde_json::{json, Value};

use super::{
    graph::supported_graph,
    identity::{compatibility_family, dependency_identities, identity_changes},
    signature::{item_signatures, signature_changes, type_signatures, unchanged_types},
    tooling::{archive_baseline, feature_args, find_package, library_name, planned_dependency_crate, successful},
    walk::{public_dependencies, walk_supported},
};
use crate::core::api_check::{FeatureProfile, Reason};

fn check_boundary(
    document: &Value,
    policy: &Value,
    metadata: &Value,
    load: impl FnMut(&Value) -> Result<Value>,
) -> Result<bool> {
    Ok(supported_graph(document, policy, metadata, load)?.reasons.is_empty())
}

#[test]
fn baseline_archives_preserve_nested_paths_and_file_metadata() -> Result<()> {
    let repository = tempfile::tempdir()?;
    let root = repository.path().canonicalize()?;
    let workspace = root.join("nested");
    fs::create_dir_all(workspace.join("src"))?;
    let source = PathBuf::from("src").join(format!("{}.rs", "a".repeat(120)));
    let contents = vec![b'x'; 1024 * 1024];
    fs::write(workspace.join(&source), &contents)?;
    fs::write(root.join("root.txt"), "repository root")?;
    fs::write(workspace.join("tool"), "#!/bin/sh\nexit 0\n")?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::{symlink, PermissionsExt};
        fs::set_permissions(workspace.join("tool"), fs::Permissions::from_mode(0o755))?;
        symlink("../root.txt", workspace.join("root-link"))?;
    }
    for args in [
        vec!["init", "-q"],
        vec!["add", "."],
        vec![
            "-c",
            "commit.gpgSign=false",
            "-c",
            "user.name=API",
            "-c",
            "user.email=api@example.com",
            "commit",
            "-qm",
            "baseline",
        ],
    ] {
        let mut git = Command::new("git");
        git.current_dir(&root).args(args);
        successful(git)?;
    }
    fs::write(workspace.join(&source), "working tree change")?;
    let destination = tempfile::tempdir()?;
    let baseline = archive_baseline(&workspace, "HEAD", destination.path())?;
    assert_eq!(baseline, destination.path().join("nested"));
    assert_eq!(fs::read(baseline.join(source))?, contents);
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        assert_ne!(fs::metadata(baseline.join("tool"))?.permissions().mode() & 0o111, 0);
        assert_eq!(fs::read_link(baseline.join("root-link"))?, Path::new("../root.txt"));
        assert_eq!(fs::read_to_string(baseline.join("root-link"))?, "repository root");
    }
    assert!(archive_baseline(&workspace, "does-not-exist", destination.path()).is_err());
    let invalid_destination = destination.path().join("file");
    fs::write(&invalid_destination, "cannot extract into a file")?;
    assert!(archive_baseline(&workspace, "HEAD", &invalid_destination).is_err());
    Ok(())
}

#[test]
fn named_exceptions_check_supported_dependency_members_recursively() -> Result<()> {
    let metadata = json!({
        "workspace_members": ["dep"],
        "packages": [{"id": "dep", "name": "public_dep", "version": "0.1.0",
            "targets": [{"name": "public_dep", "kind": ["lib"]}]}]
    });
    let root = json!({
        "root": 0, "includes_private": false, "format_version": 61,
        "external_crates": {"1": {"name": "public_dep"}},
        "paths": {"10": {"crate_id": 1, "path": ["public_dep", "Item"]}},
        "index": {
            "0": {"name": "api", "crate_id": 0, "visibility": "public", "inner": {"module": {"items": [1]}}},
            "1": {"name": "read", "crate_id": 0, "visibility": "public", "inner": {"function": {"sig": {"output": {"resolved_path": {"id": 10}}}}}}
        }
    });
    let dependency = json!({
        "root": 0, "includes_private": false, "format_version": 61, "external_crates": {},
        "paths": {"1": {"crate_id": 0, "path": ["public_dep", "Item"]}, "2": {"crate_id": 0, "path": ["public_dep", "Other"]}},
        "index": {
            "0": {"name": "public_dep", "crate_id": 0, "visibility": "public", "inner": {"module": {"items": [1, 2]}}},
            "1": {"name": "Item", "crate_id": 0, "visibility": "public", "inner": {"struct": {"kind": {"plain": {"fields": [3]}}, "impls": [4]}}},
            "2": {"name": "Other", "crate_id": 0, "visibility": "public", "inner": {"struct": {"kind": "unit", "impls": []}}},
            "3": {"name": "value", "crate_id": 0, "visibility": "public", "inner": {"struct_field": {"primitive": "bool"}}},
            "4": {"crate_id": 0, "inner": {"impl": {"items": [5], "trait": null}}},
            "5": {"name": "experimental", "crate_id": 0, "visibility": "public", "docs": "\n\n**Unstable:** Since 2026-10-13.", "inner": {"function": {"sig": {"output": {"resolved_path": {"id": 2}}}}}}
        }
    });
    let policy = json!({"recursive": true, "allowed-unstable-types": ["public_dep::Item"]});
    assert!(
        check_boundary(&root, &policy, &metadata, |_| Ok(dependency.clone()))?,
        "feature-unified experimental methods do not become supported members"
    );
    let mut leaked = dependency.clone();
    leaked["index"]["3"]["inner"]["struct_field"] = json!({"resolved_path": {"id": 2}});
    assert!(
        !check_boundary(&root, &policy, &metadata, |_| Ok(leaked.clone()))?,
        "a named type exception does not admit an unlisted type through a public field"
    );
    let mut direct = policy.clone();
    direct["recursive"] = json!(false);
    assert!(
        check_boundary(&root, &direct, &metadata, |_| Ok(leaked.clone()))?,
        "dependency member traversal is explicitly opt-in"
    );
    let mut leaked = dependency.clone();
    leaked["index"]["5"]["docs"] = Value::Null;
    assert!(
        !check_boundary(&root, &policy, &metadata, |_| Ok(leaked.clone()))?,
        "an ungated method returning an unlisted type is a supported API leak"
    );
    let mut blanket = policy.clone();
    blanket["allowed-unstable-crates"] = json!(["public_dep"]);
    assert!(
        check_boundary(&root, &blanket, &metadata, |_| Ok(leaked.clone()))?,
        "a whole-crate exception intentionally admits all of its own types"
    );
    let mut root = root;
    root["paths"]["10"]["path"] = json!(["public_dep", "Other"]);
    assert!(
        !check_boundary(&root, &policy, &metadata, |_| Ok(dependency.clone()))?,
        "a new direct type from an already allowed dependency is still rejected"
    );
    let typo = json!({"allowed-unstable-types": ["public_dep::Missing"]});
    assert!(
        check_boundary(&root, &typo, &metadata, |_| Ok(dependency.clone())).is_err(),
        "misspelled exceptions cannot silently grant permission"
    );
    let mut transitive_root = root;
    transitive_root["paths"]["10"]["path"] = json!(["public_dep", "Item"]);
    let mut transitive = dependency.clone();
    transitive["external_crates"] = json!({"1": {"name": "other_dep"}});
    transitive["paths"]["20"] = json!({"crate_id": 1, "path": ["other_dep", "Payload"]});
    transitive["index"]["3"]["inner"]["struct_field"] = json!({"resolved_path": {"id": 20}});
    let other = json!({
        "root": 0, "includes_private": false, "format_version": 61, "external_crates": {},
        "paths": {"1": {"crate_id": 0, "path": ["other_dep", "Payload"]}},
        "index": {
            "0": {"name": "other_dep", "crate_id": 0, "visibility": "public", "inner": {"module": {"items": [1]}}},
            "1": {"name": "Payload", "crate_id": 0, "visibility": "public", "inner": {"struct": {"kind": "unit", "impls": []}}}
        }
    });
    let mut metadata = metadata;
    metadata["workspace_members"] = json!(["dep", "other"]);
    metadata["packages"]
        .as_array_mut()
        .expect("test metadata has packages")
        .push(json!({
            "id": "other", "name": "other_dep", "version": "0.1.0", "targets": [{"name": "other_dep", "kind": ["lib"]}]
        }));
    assert!(
        !check_boundary(&transitive_root, &policy, &metadata, |package| {
            Ok(if package["name"] == "public_dep" {
                transitive.clone()
            } else {
                other.clone()
            })
        })?,
        "recursive checks cross dependency boundaries rather than stopping at the first allowed type"
    );
    let mut policy = policy;
    policy["allowed-unstable-types"] = json!(["public_dep::Item", "other_dep::Payload"]);
    assert!(
        check_boundary(&transitive_root, &policy, &metadata, |package| {
            Ok(if package["name"] == "public_dep" {
                transitive.clone()
            } else {
                other.clone()
            })
        })?,
        "each exposed provisional type needs its own explicit exception"
    );
    metadata["packages"][0]["version"] = json!("1.0.0");
    let mut hidden = dependency;
    hidden["index"]["0"]["inner"]["module"]["items"] = json!([6]);
    hidden["index"]["6"] = json!({
        "crate_id": 0, "visibility": "public", "docs": "\n\n**Unstable.**",
        "inner": {"use": {"name": "Item", "id": 1}}
    });
    assert!(
        !check_boundary(&transitive_root, &policy, &metadata, |_| Ok(hidden.clone()))?,
        "an experimental re-export in a stable dependency does not make its type supported through feature unification"
    );
    Ok(())
}

#[test]
fn public_graph_follows_associated_types_and_ignores_private_fields() -> Result<()> {
    let document = json!({
        "root": 0, "includes_private": false, "format_version": 61,
        "external_crates": {"1": {"name": "public_dep"}, "2": {"name": "private_dep"}},
        "paths": {"10": {"crate_id": 1, "path": ["public_dep", "Item"]}, "11": {"crate_id": 2, "path": ["private_dep", "Storage"]}},
        "index": {
            "0": {"crate_id": 0, "visibility": "public", "inner": {"module": {"items": [1]}}},
            "1": {"crate_id": 0, "visibility": "public", "inner": {"struct": {"kind": {"plain": {"fields": [2]}}, "impls": [3]}}},
            "2": {"crate_id": 0, "visibility": "default", "inner": {"struct_field": {"resolved_path": {"id": 11}}}},
            "3": {"crate_id": 0, "inner": {"impl": {"trait": {"id": 10}, "items": [4]}}},
            "4": {"crate_id": 0, "visibility": "default", "inner": {"assoc_type": {"type": {"resolved_path": {"id": 10}}}}}
        }
    });
    let exposed = public_dependencies(&document)?;
    assert!(
        exposed.contains_key("public_dep"),
        "associated types are public dependency commitments"
    );
    assert!(
        !exposed.contains_key("private_dep"),
        "private storage does not force dependency propagation"
    );
    let mut blanket = document;
    blanket["index"]["3"]["inner"]["impl"]["blanket_impl"] = json!({"generic": "T"});
    assert!(
        public_dependencies(&blanket)?.is_empty(),
        "external blanket impls do not bind the implementing crate to that trait's version"
    );
    Ok(())
}

fn function_api() -> Value {
    json!({
        "root": 0, "includes_private": false, "format_version": 61,
        "external_crates": {"1": {"name": "alloc"}},
        "paths": {"10": {"crate_id": 1, "path": ["alloc", "string", "String"]}, "11": {"crate_id": 1, "path": ["alloc", "vec", "Vec"]}},
        "index": {
            "0": {"name": "api", "crate_id": 0, "visibility": "public", "inner": {"module": {"items": [1]}}},
            "1": {"name": "read", "crate_id": 0, "visibility": "public", "inner": {"function": {"sig": {"inputs": [], "output": {"resolved_path": {"id": 10, "path": "String"}}}, "generics": {"params": [], "where_predicates": []}}}},
            "2": {"name": "experimental", "crate_id": 0, "visibility": "default", "inner": {"function": {"sig": {"inputs": [], "output": {"resolved_path": {"id": 11}}}}}}
        }
    })
}

#[test]
fn type_changes_are_detected_even_within_one_dependency() -> Result<()> {
    let before = function_api();
    let mut after = before.clone();
    after["index"]["2"]["inner"]["function"]["sig"]["output"] = json!({"primitive": "bool"});
    assert!(
        unchanged_types(&before, &after)?,
        "unreachable experimental functions are outside the stable contract"
    );
    after["index"]["1"]["inner"]["function"]["sig"]["output"] = json!({"resolved_path": {"id": 11, "path": "Vec"}});
    assert!(
        !unchanged_types(&before, &after)?,
        "String to Vec is a breaking return type even though both come from alloc"
    );
    Ok(())
}

#[test]
fn rustdoc_ids_and_source_aliases_do_not_define_type_identity() -> Result<()> {
    let before = function_api();
    let mut after = before.clone();
    after["paths"]["99"] = after["paths"]["10"].clone();
    after["index"]["1"]["inner"]["function"]["sig"]["output"] =
        json!({"resolved_path": {"id": 99, "path": "std::string::String"}});
    assert!(
        unchanged_types(&before, &after)?,
        "type identity uses resolved paths instead of session IDs or import spelling"
    );
    Ok(())
}

#[test]
fn generic_renames_preserve_bindings() -> Result<()> {
    let mut before = function_api();
    before["index"]["1"]["inner"]["function"] = json!({
        "sig": {"inputs": [["value", {"generic": "T"}]], "output": {"generic": "T"}},
        "generics": {"params": [
            {"name": "T", "kind": {"type": {"bounds": [], "default": null, "is_synthetic": false}}},
            {"name": "U", "kind": {"type": {"bounds": [], "default": null, "is_synthetic": false}}}
        ], "where_predicates": []}
    });
    let mut after = before.clone();
    after["index"]["1"]["inner"]["function"]["generics"]["params"][0]["name"] = json!("V");
    after["index"]["1"]["inner"]["function"]["generics"]["params"][1]["name"] = json!("W");
    after["index"]["1"]["inner"]["function"]["sig"]["inputs"][0][1] = json!({"generic": "V"});
    after["index"]["1"]["inner"]["function"]["sig"]["output"] = json!({"generic": "V"});
    assert!(unchanged_types(&before, &after)?);
    after["index"]["1"]["inner"]["function"]["sig"]["output"] = json!({"generic": "W"});
    assert!(
        !unchanged_types(&before, &after)?,
        "returning another binding changes the API"
    );
    Ok(())
}

#[test]
fn additive_exports_preserve_signatures_but_not_removed_names() -> Result<()> {
    let mut before = function_api();
    before["index"]["0"]["inner"]["module"]["items"] = json!([1, 3]);
    before["index"]["1"]["inner"]["function"]["sig"]["output"] = json!({"resolved_path": {"id": 3}});
    before["paths"]["3"] = json!({"crate_id": 0, "path": ["api", "LongName"]});
    before["index"]["3"] = json!({"name": "LongName", "crate_id": 0, "visibility": "public", "inner": {"struct": {"kind": {"plain": {"fields": [4]}}, "impls": [5]}}});
    before["index"]["4"] =
        json!({"name": "value", "crate_id": 0, "visibility": "public", "inner": {"struct_field": {"primitive": "u8"}}});
    before["index"]["5"] =
        json!({"crate_id": 0, "inner": {"impl": {"trait": null, "for": {"resolved_path": {"id": 3}}, "items": [6]}}});
    before["index"]["6"] = json!({"name": "get", "crate_id": 0, "visibility": "public", "inner": {"function": {"sig": {"inputs": [], "output": {"resolved_path": {"id": 3}}}}}});
    let mut after = before.clone();
    after["index"]["7"] = json!({"crate_id": 0, "visibility": "public", "inner": {"use": {"name": "S", "id": 3}}});
    for items in [json!([1, 3, 7]), json!([7, 1, 3])] {
        after["index"]["0"]["inner"]["module"]["items"] = items;
        assert!(
            unchanged_types(&before, &after)?,
            "export order does not change identity"
        );
    }
    let aliased = after.clone();
    after["index"]["0"]["inner"]["module"]["items"] = json!([1, 7]);
    assert!(
        !unchanged_types(&before, &after)?,
        "the original name is still required"
    );
    let mut after = aliased.clone();
    after["index"]["6"]["name"] = json!("renamed");
    assert!(
        !unchanged_types(&before, &after)?,
        "alias matching does not hide removed methods"
    );
    let mut after = aliased.clone();
    after["index"]["8"] = json!({"crate_id": 0, "visibility": "public", "inner": {"use": {"name": "cycle", "id": 0}}});
    after["index"]["0"]["inner"]["module"]["items"] = json!([8, 7, 1, 3]);
    assert!(unchanged_types(&before, &after)?, "cyclic module exports terminate");
    let mut after = aliased.clone();
    after["index"]["9"] = after["index"]["3"].clone();
    after["index"]["9"]["name"] = json!("Other");
    after["index"]["9"]["inner"]["struct"]["impls"] = json!([]);
    after["index"]["0"]["inner"]["module"]["items"] = json!([1, 3, 7, 9]);
    after["index"]["1"]["inner"]["function"]["sig"]["output"] = json!({"resolved_path": {"id": 9}});
    assert!(
        !unchanged_types(&before, &after)?,
        "different nominal return types remain incompatible"
    );
    after["index"]["7"]["inner"]["use"]["id"] = json!(9);
    assert!(
        !unchanged_types(&aliased, &after)?,
        "splitting previously identical aliases changes identity"
    );
    let mut before = aliased;
    before["index"]["0"]["inner"]["module"]["items"] = json!([3, 7]);
    before["index"]["3"]["inner"]["struct"]["impls"] = json!([]);
    let mut after = before.clone();
    after["index"]["9"] = after["index"]["3"].clone();
    after["index"]["9"]["name"] = json!("S");
    after["index"]["0"]["inner"]["module"]["items"] = json!([3, 9]);
    assert!(
        !unchanged_types(&before, &after)?,
        "aliases promise equal types even without signatures referring to them"
    );
    Ok(())
}

#[test]
fn experimental_aliases_are_not_stable_identity_promises() -> Result<()> {
    let mut before = function_api();
    before["index"]["0"]["inner"]["module"]["items"] = json!([1, 3, 4]);
    before["index"]["1"]["inner"]["function"]["sig"]["output"] = json!({"resolved_path": {"id": 3}});
    before["index"]["3"] = json!({"name": "LongName", "crate_id": 0, "visibility": "public", "inner": {"struct": {"kind": "unit", "impls": []}}});
    before["index"]["4"] = json!({"crate_id": 0, "visibility": "public", "docs": "**Unstable.**", "inner": {"use": {"name": "S", "id": 3}}});
    let mut after = before.clone();
    after["index"]["0"]["inner"]["module"]["items"] = json!([1, 3]);
    let stable_signatures =
        |document: &Value| item_signatures(document, &walk_supported(document, &[document["root"].clone()])?.seen);
    assert!(signature_changes(&stable_signatures(&before)?, &stable_signatures(&after)?).is_empty());
    assert!(
        !unchanged_types(&before, &after)?,
        "experimental checks retain the alias promise"
    );
    Ok(())
}

#[test]
#[ignore = "requires rustdoc JSON format 61"]
fn real_rustdoc_generic_renames_and_added_aliases_are_compatible() -> Result<()> {
    let directory = tempfile::tempdir()?;
    let document = |source: &str| -> Result<Value> {
        let source_path = directory.path().join("api.rs");
        fs::write(&source_path, source)?;
        let mut rustdoc = Command::new("rustdoc");
        rustdoc
            .env("RUSTC_BOOTSTRAP", "1")
            .args([
                "--edition",
                "2021",
                "--crate-name",
                "api",
                "--output-format",
                "json",
                "-Z",
                "unstable-options",
                "-o",
            ])
            .arg(directory.path())
            .arg(source_path);
        successful(rustdoc)?;
        Ok(serde_json::from_slice(&fs::read(directory.path().join("api.json"))?)?)
    };
    let source = r#"
pub struct LongName;
impl LongName { pub fn make<Input>(value: Input) -> Input { value } }
pub fn create() -> LongName { LongName }
pub fn identity<'a, Input, const LENGTH: usize>(value: &'a [Input; LENGTH]) -> &'a [Input; LENGTH] { value }
pub struct Wrapper<Input, const LENGTH: usize>(pub [Input; LENGTH]);
impl<Input, const LENGTH: usize> Wrapper<Input, LENGTH> { pub fn keep<Output>(&self, value: Output) -> Output { value } }
pub trait Example<Input> { fn get<Output>(value: Input, other: Output) -> Input; }
pub fn higher<F: for<'b> Fn(&'b u8)>(value: F) { let _ = value; }
"#;
    let before = document(source)?;
    let renamed = source
        .replace("'a", "'renamed")
        .replace("'b", "'other")
        .replace("Input", "RenamedInput")
        .replace("Output", "RenamedOutput")
        .replace("LENGTH", "SIZE");
    let after = document(&format!("pub use LongName as S;\n{renamed}"))?;
    let changes = signature_changes(&type_signatures(&before)?, &type_signatures(&after)?);
    assert!(changes.is_empty(), "{changes:#?}");
    Ok(())
}

#[test]
fn public_tuple_fields_and_bounds_are_checked() -> Result<()> {
    let mut before = function_api();
    before["index"]["0"]["inner"]["module"]["items"] = json!([3]);
    before["index"]["3"] = json!({"name": "Wrapper", "crate_id": 0, "visibility": "public", "inner": {"struct": {"kind": {"tuple": [4]}, "generics": {"params": [], "where_predicates": []}, "impls": []}}});
    before["index"]["4"] = json!({"name": "0", "crate_id": 0, "visibility": "public", "inner": {"struct_field": {"resolved_path": {"id": 10}}}});
    assert!(
        public_dependencies(&before)?.contains_key("alloc"),
        "tuple field types are public dependencies"
    );
    let mut after = before.clone();
    after["index"]["4"]["inner"]["struct_field"] = json!({"resolved_path": {"id": 11}});
    assert!(
        !unchanged_types(&before, &after)?,
        "changing a tuple field's type breaks its contract"
    );
    let mut after = before.clone();
    after["index"]["3"]["inner"]["struct"]["generics"]["where_predicates"] =
        json!([{"lifetime_predicate": {"lifetime": "'a", "outlives": ["'static"]}}]);
    assert!(
        !unchanged_types(&before, &after)?,
        "tightening generic bounds breaks the contract"
    );
    Ok(())
}

#[test]
fn fields_of_types_returned_from_private_modules_are_checked() -> Result<()> {
    let mut before = function_api();
    before["paths"]["3"] = json!({"crate_id": 0, "path": ["api", "hidden", "S"]});
    before["index"]["1"]["inner"]["function"]["sig"]["output"] = json!({"resolved_path": {"id": 3}});
    before["index"]["3"] = json!({"name": "S", "crate_id": 0, "visibility": "public", "inner": {"struct": {"kind": {"plain": {"fields": [4]}}, "generics": {"params": [], "where_predicates": []}, "impls": []}}});
    before["index"]["4"] = json!({"name": "x", "crate_id": 0, "visibility": "public", "inner": {"struct_field": {"resolved_path": {"id": 10}}}});
    let mut after = before.clone();
    after["index"]["4"]["inner"]["struct_field"] = json!({"resolved_path": {"id": 11}});
    assert!(
        !unchanged_types(&before, &after)?,
        "callers can access read().x even though hidden::S has no public name"
    );
    Ok(())
}

#[test]
fn profiles_cannot_enable_unstable_indirectly() {
    let features = json!({"default": ["bundle"], "bundle": ["unstable"], "unstable": []});
    let profile = FeatureProfile {
        default_features: true,
        features: Vec::new(),
    };
    assert!(
        feature_args(&profile, &features, &["unstable".into()]).is_err(),
        "stable profiles exclude the entire unstable feature closure"
    );
}

#[test]
fn signature_change_reports_keep_changed_and_removed_items() {
    let old = json!({"inputs": ["bool"], "output": "bool", "generics": {"params": []}});
    let new = json!({"inputs": ["u8"], "output": "bool", "generics": {"params": []}});
    let before = BTreeMap::from([
        ("api::changed".into(), old.clone()),
        ("api::removed".into(), old.clone()),
    ]);
    let after = BTreeMap::from([("api::changed".into(), new.clone())]);
    let changes = signature_changes(&before, &after);
    assert_eq!(changes.len(), 2);
    assert!(
        matches!(&changes[0], Reason::SignatureChanged { path, before, after: Some(after) }
        if path == "api::changed" && before == &old && after == &new)
    );
    assert!(
        matches!(&changes[1], Reason::SignatureChanged { path, before, after: None }
        if path == "api::removed" && before == &old)
    );
}

#[test]
fn ambiguous_public_dependency_origins_and_unknown_schemas_fail_closed() {
    let metadata = json!({"packages": [
        {"name": "foo", "version": "1.0.0", "targets": [{"kind": ["lib"], "name": "foo"}]},
        {"name": "foo", "version": "2.0.0", "targets": [{"kind": ["lib"], "name": "foo"}]}
    ]});
    assert!(
        dependency_identities(&metadata, "foo").is_err(),
        "identical rustdoc crate names cannot identify which major version a public type uses"
    );
    let mut document = function_api();
    document["format_version"] = json!(62);
    assert!(
        public_dependencies(&document).is_err(),
        "new schemas need review so new type-reference shapes cannot be silently skipped"
    );
}

#[test]
fn requested_manifest_selects_the_package_when_names_overlap() -> Result<()> {
    let directory = tempfile::tempdir()?;
    let old = directory.path().join("registry.toml");
    let current = directory.path().join("workspace.toml");
    fs::write(&old, "")?;
    fs::write(&current, "")?;
    let metadata = json!({"packages": [
        {"name": "foo", "version": "1.0.0", "manifest_path": old},
        {"name": "foo", "version": "2.0.0", "manifest_path": current}
    ]});
    assert_eq!(
        find_package(&metadata, "foo", &current)?["version"],
        "2.0.0",
        "a registry package cannot supply the workspace package's stable feature profiles"
    );
    Ok(())
}

#[test]
fn library_targets_include_explicit_crate_types_and_proc_macros() -> Result<()> {
    for kind in ["lib", "rlib", "dylib", "staticlib", "cdylib", "proc-macro"] {
        let package = json!({"targets": [{"kind": [kind], "name": "public_api"}]});
        assert_eq!(library_name(&package)?, "public_api", "{kind} is a library target");
    }
    assert!(
        library_name(&json!({"targets": [{"kind": ["bin"], "name": "application"}]})).is_err(),
        "binary-only packages do not have a library API"
    );
    Ok(())
}

#[test]
fn planned_dependencies_use_the_actual_library_target_name() -> Result<()> {
    let metadata = json!({"workspace_members": ["local"], "packages": [
        {"id": "registry", "name": "package-name", "targets": [{"kind": ["lib"], "name": "old_name"}]},
        {"id": "local", "name": "package-name", "targets": [{"kind": ["lib"], "name": "public_types"}]}
    ]});
    assert_eq!(
        planned_dependency_crate(&metadata, "package-name")?,
        Some("public_types"),
        "custom lib names cannot hide a planned public dependency break"
    );
    Ok(())
}

#[test]
fn local_dependency_identity_preserves_origin_but_normalizes_archives() -> Result<()> {
    let mut before = json!({"workspace_root": "/baseline", "packages": [
        {"name": "foo", "version": "1.0.0", "source": null, "manifest_path": "/baseline/foo/Cargo.toml", "targets": [{"kind": ["lib"], "name": "foo"}]}
    ]});
    let mut after = before.clone();
    after["workspace_root"] = json!("/current");
    after["packages"][0]["manifest_path"] = json!("/current/foo/Cargo.toml");
    assert_eq!(
        dependency_identities(&before, "foo")?,
        dependency_identities(&after, "foo")?,
        "temporary baseline archive directories do not change nominal identity"
    );
    before["packages"][0]["manifest_path"] = json!("/external/old/Cargo.toml");
    after["packages"][0]["manifest_path"] = json!("/external/new/Cargo.toml");
    assert_ne!(
        dependency_identities(&before, "foo")?,
        dependency_identities(&after, "foo")?,
        "distinct external path packages must not collapse to one workspace identity"
    );
    let paths = BTreeSet::from(["foo::Item".to_owned()]);
    let changes = identity_changes(&BTreeMap::from([("foo".into(), paths.clone())]), &before, &after)?;
    assert_eq!(changes.len(), 1);
    let Reason::DependencyIdentityChanged {
        crate_name,
        paths: reported_paths,
        before: old,
        after: new,
    } = &changes[0]
    else {
        panic!("expected an identity change");
    };
    assert_eq!(crate_name, "foo");
    assert_eq!(reported_paths, &paths);
    assert_eq!(old, &dependency_identities(&before, "foo")?);
    assert_eq!(new, &dependency_identities(&after, "foo")?);
    Ok(())
}

#[test]
fn removed_dependency_identity_is_incompatible_but_unknown_identity_is_an_error() -> Result<()> {
    let known = json!({"workspace_root": "/workspace", "packages": [
        {"name": "foo", "version": "1.0.0", "source": null, "manifest_path": "/workspace/foo/Cargo.toml", "targets": [{"kind": ["lib"], "name": "foo"}]}
    ]});
    let missing = json!({"workspace_root": "/workspace", "packages": []});
    let exposed = BTreeMap::from([("foo".into(), BTreeSet::from(["foo::Item".into()]))]);
    let changes = identity_changes(&exposed, &known, &missing)?;
    assert!(matches!(
        changes.as_slice(),
        [Reason::DependencyIdentityChanged { crate_name, before, after, .. }]
            if crate_name == "foo" && !before.is_empty() && after.is_empty()
    ));
    assert!(identity_changes(&exposed, &missing, &missing).is_err());
    assert!(identity_changes(&exposed, &missing, &known)?.is_empty());
    Ok(())
}

#[test]
fn dependency_identity_uses_cargos_compatibility_ranges() -> Result<()> {
    assert_eq!(
        compatibility_family("1.2.3")?,
        compatibility_family("1.4.0")?,
        "stable minor versions can unify"
    );
    assert_ne!(
        compatibility_family("0.2.3")?,
        compatibility_family("0.3.0")?,
        "pre-1.0 minor bumps change nominal identity"
    );
    assert_ne!(
        compatibility_family("0.0.3")?,
        compatibility_family("0.0.4")?,
        "0.0 patch versions are incompatible"
    );
    Ok(())
}
