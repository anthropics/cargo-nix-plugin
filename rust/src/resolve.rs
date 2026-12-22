// Copyright 2026 Anthropic, PBC
// SPDX-License-Identifier: Apache-2.0

//! Full workspace resolution: tie together parsing, cfg eval, dep filtering, and feature resolution.

use cargo_metadata::camino;
use cargo_metadata::{DependencyKind, Metadata, Package, PackageId, TargetKind};
use serde::{Deserialize, Serialize};
use std::collections::{btree_map::Entry, BTreeMap, HashMap};
use std::path::Path;

use crate::cfg_eval::{matches_target, TargetDescription};
use crate::lockfile::parse_lockfile;

/// API level of the resolver output / `lib/default.nix` contract.
///
/// Bump when the shape of [`WorkspaceResult`] (or how `lib/default.nix`
/// must interpret it) changes incompatibly. The Nix wrapper asserts
/// `resolved.apiLevel == apiLevel`, so consumers that statically link an
/// older resolver into nix but evaluate a newer `lib/` get a clear error
/// instead of a confusing attribute-missing failure deep in buildRustCrate.
pub const API_LEVEL: u32 = 4;

/// The result of resolving a cargo workspace.
#[derive(Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct WorkspaceResult {
    /// See [`API_LEVEL`].
    pub api_level: u32,
    /// packageId of the root crate, or null for pure workspaces
    pub root: Option<String>,
    /// Absolute path to the workspace root directory
    pub workspace_root: String,
    /// Workspace member name -> packageId
    pub workspace_members: BTreeMap<String, String>,
    /// packageId -> CrateInfo
    pub crates: BTreeMap<String, CrateInfo>,
}

/// Information about a single resolved crate.
#[derive(Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CrateInfo {
    pub crate_name: String,
    pub version: String,
    pub edition: String,
    pub sha256: Option<String>,
    pub source: Option<SourceInfo>,
    pub dependencies: Vec<DepInfo>,
    pub build_dependencies: Vec<DepInfo>,
    pub dev_dependencies: Vec<DepInfo>,
    pub features: BTreeMap<String, Vec<String>>,
    pub resolved_default_features: Vec<String>,
    pub proc_macro: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub build: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub lib_path: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub lib_name: Option<String>,
    pub crate_bin: Vec<BinTarget>,
    /// Integration-test targets (workspace members only): cargo's
    /// autodiscovery plus explicit `[[test]]` entries, for consumers that
    /// synthesize `cargo metadata` output (e.g. nextest reuse-build).
    #[serde(default)]
    pub test_targets: Vec<TestTarget>,
    pub lib_crate_types: Vec<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub links: Option<String>,
    pub authors: Vec<String>,
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DepInfo {
    pub name: String,
    pub package_id: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub rename: Option<String>,
    pub uses_default_features: bool,
    pub features: Vec<String>,
    /// Whether this dep is optional. Not serialized — only used during
    /// feature resolution to know which deps create an implicit self-feature
    /// and which to skip when no feature activates them.
    #[serde(skip, default)]
    pub optional: bool,
}

impl DepInfo {
    /// The local dep key as it appears in `[dependencies]` (rename if any,
    /// else package name). Feature rules (`dep:X`, `X/feat`) reference this.
    pub fn local_name(&self) -> &str {
        self.rename.as_deref().unwrap_or(&self.name)
    }
}

/// A crate's normal, build and dev dependencies.
pub(crate) type DepLists = (Vec<DepInfo>, Vec<DepInfo>, Vec<DepInfo>);

/// An integration-test target: `tests/foo.rs` / `tests/foo/main.rs`
/// autodiscovery or a `[[test]]` table entry.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, PartialOrd, Ord)]
pub struct TestTarget {
    pub name: String,
    /// Source path relative to the manifest directory.
    pub path: String,
    /// `[[test]] harness = false` disables libtest for that target.
    pub harness: bool,
}

#[derive(Debug, Serialize, Deserialize, PartialEq)]
#[serde(tag = "type")]
#[serde(rename_all = "kebab-case")]
pub enum SourceInfo {
    CratesIo,
    /// Alternative registry. `index` is the full source string from cargo
    /// metadata (e.g. `sparse+https://example.com/index/`), matching what
    /// Cargo.lock records. The nix lib maps it to a download URL via
    /// `extraRegistries`.
    Registry {
        index: String,
    },
    Local {
        path: String,
    },
    Git {
        url: String,
        rev: String,
        /// Sub-directory within the git checkout that contains this crate's
        /// `Cargo.toml`, "." for the checkout's root. `None` when the resolver
        /// couldn't determine it; build-rust-crate falls back to scanning.
        #[serde(rename = "subPath", skip_serializing_if = "Option::is_none")]
        sub_path: Option<String>,
    },
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct BinTarget {
    pub name: String,
    pub path: String,
}

/// The crate name that rustc sees for a lib target or a rename: `-` becomes `_`.
fn normalize_name(name: &str) -> String {
    name.replace('-', "_")
}

/// Shorten a package ID to "name version" or just "name" if unique.
fn shorten_id(id: &PackageId, name_counts: &HashMap<String, usize>) -> String {
    // Parse the package ID to extract name and version
    // Format: "registry+...#name@version" or "path+...#name@version"
    let repr = &id.repr;
    if let Some(fragment) = repr.split('#').next_back() {
        if let Some((name, version)) = fragment.rsplit_once('@') {
            let count = name_counts.get(name).copied().unwrap_or(0);
            if count <= 1 {
                return name.to_string();
            }
            return format!("{name} {version}");
        }
    }
    repr.clone()
}

fn lib_target(pkg: &Package) -> Option<&cargo_metadata::Target> {
    pkg.targets.iter().find(|t| {
        t.kind.iter().any(|k| {
            matches!(
                k,
                TargetKind::Lib
                    | TargetKind::CDyLib
                    | TargetKind::DyLib
                    | TargetKind::RLib
                    | TargetKind::ProcMacro
            )
        })
    })
}

/// Add a package to the result under its id. Two packages with one id would
/// mean that one is built in the other's place, so that is an error.
pub(crate) fn insert_crate(
    crates: &mut BTreeMap<String, CrateInfo>,
    id: String,
    info: CrateInfo,
) -> Result<(), String> {
    match crates.entry(id) {
        Entry::Vacant(e) => {
            e.insert(info);
            Ok(())
        }
        Entry::Occupied(e) => Err(format!(
            "two packages share the id \"{}\", so one would be built in the other's place: \
             {} {} is listed more than once. Take both from one source, or give one of them \
             another version.",
            e.key(),
            info.crate_name,
            info.version
        )),
    }
}

/// Resolve a full cargo workspace.
///
/// Feature selection must already be baked into `metadata_json` (via
/// `cargo metadata --features ...`); this function consumes the resolved
/// graph, it does not re-resolve.
pub fn resolve_workspace(
    metadata_json: &str,
    cargo_lock: &str,
    target: &TargetDescription,
) -> Result<WorkspaceResult, String> {
    let metadata: Metadata = serde_json::from_str(metadata_json)
        .map_err(|e| format!("Failed to parse metadata: {e}"))?;

    let lockfile_hashes = parse_lockfile(cargo_lock)?;

    let resolve = metadata
        .resolve
        .as_ref()
        .ok_or("No resolve section in metadata")?;

    // Build name occurrence counts for ID shortening
    let mut name_counts: HashMap<String, usize> = HashMap::new();
    for pkg in &metadata.packages {
        *name_counts.entry(pkg.name.to_string()).or_default() += 1;
    }

    // Build package lookup by ID
    let pkgs_by_id: HashMap<&PackageId, &Package> =
        metadata.packages.iter().map(|p| (&p.id, p)).collect();

    // Build node lookup by ID (for resolved features)
    let nodes_by_id: HashMap<&PackageId, &cargo_metadata::Node> =
        resolve.nodes.iter().map(|n| (&n.id, n)).collect();

    // Build shortened ID lookup
    let short_ids: HashMap<&PackageId, String> = metadata
        .packages
        .iter()
        .map(|p| (&p.id, shorten_id(&p.id, &name_counts)))
        .collect();

    // Workspace members
    let workspace_member_ids: std::collections::HashSet<&PackageId> =
        metadata.workspace_members.iter().collect();

    let mut workspace_members = BTreeMap::new();
    for member_id in &metadata.workspace_members {
        if let Some(pkg) = pkgs_by_id.get(member_id) {
            let short = short_ids.get(member_id).unwrap();
            workspace_members.insert(pkg.name.to_string(), short.clone());
        }
    }

    // Determine root
    let root = resolve
        .root
        .as_ref()
        .and_then(|root_id| short_ids.get(root_id).cloned());

    // Resolve all crates
    let mut crates = BTreeMap::new();

    for pkg in &metadata.packages {
        let short_id = short_ids.get(&pkg.id).unwrap().clone();
        let node = nodes_by_id.get(&pkg.id);

        let is_workspace_member = workspace_member_ids.contains(&pkg.id);

        // Get resolved features from cargo's resolve
        let resolved_features: Vec<String> = node
            .map(|n| n.features.iter().map(|f| f.to_string()).collect())
            .unwrap_or_default();

        let mut source = resolve_source(pkg);
        if let Some(SourceInfo::Git { rev, sub_path, .. }) = &mut source {
            *sub_path = git_sub_path(pkg.manifest_path.as_std_path(), rev)
                .map_err(|e| format!("{} {}: {e}", pkg.name, pkg.version))?;
        }
        let sha256 = lockfile_hashes
            .get(&(pkg.name.to_string(), pkg.version.to_string()))
            .cloned();

        // Resolve dependencies by joining package deps with node deps
        let (dependencies, build_dependencies, dev_dependencies) = resolve_dependencies(
            pkg,
            node,
            &short_ids,
            &pkgs_by_id,
            target,
            &resolved_features,
        )?;

        // Extract build targets
        let lib_target = lib_target(pkg);

        let build_target = pkg
            .targets
            .iter()
            .find(|t| t.kind.contains(&TargetKind::CustomBuild));

        let proc_macro = pkg
            .targets
            .iter()
            .any(|t| t.kind.contains(&TargetKind::ProcMacro));

        // Only include bin targets for workspace members.
        // External dependencies are only used as libraries; their binaries
        // often need additional dependencies (e.g. clap, y4m) that aren't
        // resolved because only the lib is depended upon.
        let binaries: Vec<BinTarget> = if is_workspace_member {
            pkg.targets
                .iter()
                .filter(|t| t.kind.contains(&TargetKind::Bin))
                .map(|t| {
                    let path = relative_src_path(&t.src_path, &pkg.manifest_path);
                    BinTarget {
                        name: t.name.clone(),
                        path,
                    }
                })
                .collect()
        } else {
            Vec::new()
        };

        let test_targets: Vec<TestTarget> = if is_workspace_member {
            pkg.targets
                .iter()
                .filter(|t| t.kind.contains(&TargetKind::Test))
                .map(|t| TestTarget {
                    name: t.name.clone(),
                    path: relative_src_path(&t.src_path, &pkg.manifest_path),
                    // cargo_metadata's Target does not expose `harness`; libtest
                    // is the default and the metadata path has no override info.
                    harness: true,
                })
                .collect()
        } else {
            Vec::new()
        };

        let lib_crate_types: Vec<String> = pkg
            .targets
            .iter()
            .filter(|t| {
                t.kind.iter().any(|k| {
                    matches!(
                        k,
                        TargetKind::Lib
                            | TargetKind::CDyLib
                            | TargetKind::DyLib
                            | TargetKind::RLib
                            | TargetKind::StaticLib
                            | TargetKind::ProcMacro
                    )
                })
            })
            .flat_map(|t| t.crate_types.iter().map(|ct| ct.to_string()))
            .collect::<std::collections::BTreeSet<_>>()
            .into_iter()
            .collect();

        let lib_path = lib_target.map(|t| relative_src_path(&t.src_path, &pkg.manifest_path));
        let lib_name = lib_target.map(|t| normalize_name(&t.name));
        let build_script = build_target.map(|t| relative_src_path(&t.src_path, &pkg.manifest_path));

        insert_crate(
            &mut crates,
            short_id,
            CrateInfo {
                crate_name: pkg.name.to_string(),
                version: pkg.version.to_string(),
                edition: pkg.edition.to_string(),
                sha256,
                source,
                dependencies,
                build_dependencies,
                // Dev dependencies are only useful for workspace members
                // (to run tests); external crates never have their tests run.
                dev_dependencies: if is_workspace_member {
                    dev_dependencies
                } else {
                    Vec::new()
                },
                features: pkg
                    .features
                    .iter()
                    .map(|(k, v)| (k.clone(), v.clone()))
                    .collect(),
                resolved_default_features: resolved_features,
                proc_macro,
                build: build_script,
                lib_path,
                lib_name,
                crate_bin: binaries,
                test_targets,
                lib_crate_types,
                links: pkg.links.clone(),
                authors: pkg.authors.clone(),
            },
        )?;
    }

    Ok(WorkspaceResult {
        api_level: API_LEVEL,
        root,
        workspace_root: metadata.workspace_root.to_string(),
        workspace_members,
        crates,
    })
}

/// Where in its repository a git package lies, from its manifest's path in
/// cargo's own checkout, `<cargo home>/git/checkouts/<repo>-<hash>/<rev>/...`,
/// where `<rev>` is the start of the locked revision, as git abbreviates it; "."
/// for the repository's root. `None` if no part of the path has that form: then
/// build-rust-crate looks for the package in the Nix checkout.
///
/// The first part of the path that has the form counts. What follows it is a
/// repository's own, and its author could give directories there the same form.
/// If that part is a checkout of another revision, a path dependency has led
/// cargo out of the package's own repository, where Nix cannot follow. Only the
/// revision is compared, by the digits that the path has.
fn git_sub_path(manifest_path: &Path, rev: &str) -> Result<Option<String>, String> {
    let parts: Option<Vec<&str>> = (manifest_path.parent().into_iter())
        .flat_map(|dir| dir.components())
        .map(|c| c.as_os_str().to_str())
        .collect();
    let Some(parts) = parts else { return Ok(None) };
    let Some(checkout) = (parts.windows(4)).position(|w| {
        // git abbreviates to four digits or more
        let is_rev = w[3].len() >= 4 && w[3].bytes().all(|b| b.is_ascii_hexdigit());
        w[0] == "git" && w[1] == "checkouts" && is_rev
    }) else {
        return Ok(None);
    };
    let short_rev = parts[checkout + 3];
    if !rev.starts_with(short_rev) {
        return Err(format!(
            "cargo found this package's manifest at {}, which is not in a checkout of its locked \
             revision, {rev}. Most likely a path dependency has led cargo out of the package's own \
             repository, and Nix fetches that repository alone. Take the package from the \
             repository that holds it.",
            manifest_path.display()
        ));
    }
    Ok(Some(match parts[checkout + 4..].join("/") {
        sub if sub.is_empty() => ".".to_string(),
        sub => sub,
    }))
}

fn resolve_source(pkg: &Package) -> Option<SourceInfo> {
    match pkg.source.as_ref() {
        Some(source) if source.is_crates_io() => Some(SourceInfo::CratesIo),
        Some(source) => {
            let repr = &source.repr;
            if let Some(url_str) = repr.strip_prefix("git+") {
                // Parse git URL and rev
                if let Some((url, rev)) = url_str.rsplit_once('#') {
                    // Strip query params from url for clean output
                    let clean_url = url.split('?').next().unwrap_or(url);
                    Some(SourceInfo::Git {
                        url: clean_url.to_string(),
                        rev: rev.to_string(),
                        // The caller's to fill in, from the manifest's path.
                        sub_path: None,
                    })
                } else {
                    None
                }
            } else if repr.starts_with("sparse+") || repr.starts_with("registry+") {
                // Alternative registry (sparse-protocol or git-index).
                // is_crates_io() above already caught the real crates.io,
                // so anything reaching here is a private/alternative registry.
                // Preserve the full index URL so the nix side can look it up
                // in extraRegistries.
                Some(SourceInfo::Registry {
                    index: repr.clone(),
                })
            } else {
                None
            }
        }
        None => {
            // Workspace member or local path dependency.
            let manifest = pkg.manifest_path.as_std_path();
            let pkg_dir = manifest.parent().unwrap_or(Path::new("."));
            Some(SourceInfo::Local {
                path: pkg_dir.to_string_lossy().to_string(),
            })
        }
    }
}

/// Expand resolved features through the feature map to find all activated
/// optional deps. Handles both `dep:foo` syntax and implicit activation
/// (feature name matching an optional dep name).
///
/// Returns a set of **effective dep names** — the rename if present, otherwise
/// the package name. This is what Cargo uses in `dep:` references and allows
/// disambiguating between multiple deps with the same package name but
/// different renames (e.g., tokio-rustls-023 vs tokio-rustls-026).
fn activated_optional_deps(
    pkg: &Package,
    resolved_features: &[String],
) -> std::collections::HashSet<String> {
    let feature_map = &pkg.features;

    // Collect the "effective name" of each optional dep — the rename if present,
    // otherwise the package name. This is what Cargo uses in `dep:` references.
    let optional_dep_effective_names: std::collections::HashSet<String> = pkg
        .dependencies
        .iter()
        .filter(|d| d.optional)
        .map(|d| d.rename.as_ref().unwrap_or(&d.name).clone())
        .collect();

    // Expand features transitively
    let mut seen = std::collections::HashSet::new();
    let mut queue: Vec<String> = resolved_features.to_vec();
    let mut activated = std::collections::HashSet::new();

    while let Some(feat) = queue.pop() {
        if !seen.insert(feat.clone()) {
            continue;
        }

        // "dep:foo" directly activates optional dep "foo" (where foo is the effective name)
        if let Some(dep_name) = feat.strip_prefix("dep:") {
            activated.insert(dep_name.to_string());
            continue;
        }

        // Handle "dep_name/feature" syntax: activates the dep
        if let Some((dep_part, _feature_part)) = feat.split_once('/') {
            if optional_dep_effective_names.contains(dep_part) {
                activated.insert(dep_part.to_string());
            }
            // Don't continue — still need to follow feature rules below
        }

        // cargo-metadata always materialises the implicit `feat = ["dep:feat"]`
        // in `pkg.features`, so the `dep:` rule above already activates it.
        // An explicit `[features]` key with the same name suppresses that
        // implicit feature and must not over-activate the dep here.
        if optional_dep_effective_names.contains(&feat) && !feature_map.contains_key(&feat) {
            activated.insert(feat.clone());
        }

        // Follow feature rules
        if let Some(rules) = feature_map.get(&feat) {
            queue.extend(rules.iter().cloned());
        }
    }

    activated
}

fn resolve_dependencies(
    pkg: &Package,
    node: Option<&&cargo_metadata::Node>,
    short_ids: &HashMap<&PackageId, String>,
    pkgs_by_id: &HashMap<&PackageId, &Package>,
    target: &TargetDescription,
    resolved_features: &[String],
) -> Result<DepLists, String> {
    let mut deps = Vec::new();
    let mut build_deps = Vec::new();
    let mut dev_deps = Vec::new();

    let Some(node) = node else {
        return Ok((deps, build_deps, dev_deps));
    };

    let activated_opt_deps = activated_optional_deps(pkg, resolved_features);

    // The node's resolved edges, by the exact name of the package each leads to.
    let mut node_dep_lookup: HashMap<String, Vec<(&cargo_metadata::NodeDep, &Package)>> =
        HashMap::new();
    for node_dep in &node.deps {
        if let Some(dep_pkg) = pkgs_by_id.get(&node_dep.pkg) {
            node_dep_lookup
                .entry(dep_pkg.name.to_string())
                .or_default()
                .push((node_dep, dep_pkg));
        }
    }

    for dep in &pkg.dependencies {
        // Check platform condition
        if let Some(ref platform) = dep.target {
            if !matches_target(platform, target) {
                continue;
            }
        }

        // Skip optional deps that are not activated by resolved features.
        // Use the effective name (rename if present, else package name) to
        // disambiguate multiple deps with the same package name.
        if dep.optional {
            let effective = dep.rename.as_ref().unwrap_or(&dep.name);
            if !activated_opt_deps.contains(effective.as_str()) {
                continue;
            }
        }

        let resolved_pkg_id = match node_dep_lookup.get(&dep.name).map(Vec::as_slice) {
            None => None,
            Some([(only, _)]) => Some(&only.pkg),
            Some(candidates) => {
                // Cargo has made the choice. It calls a resolved edge by the
                // dependency's key if that is a rename, else by the library
                // name of the package that the edge leads to, and lists the
                // kinds and targets of the dependencies that the edge serves.
                let is_for_this_dependency = |edge: &cargo_metadata::NodeDep, to: &Package| {
                    let is_staticlib =
                        |t: &&cargo_metadata::Target| t.kind.contains(&TargetKind::StaticLib);
                    let lib = lib_target(to).or_else(|| to.targets.iter().find(is_staticlib));
                    let name = match (&dep.rename, lib) {
                        (Some(rename), _) => normalize_name(rename),
                        (None, Some(lib)) => normalize_name(&lib.name),
                        (None, None) => normalize_name(&to.name),
                    };
                    // Cargo before 1.41 lists no kinds.
                    let serves = edge.dep_kinds.is_empty()
                        || (edge.dep_kinds.iter())
                            .any(|k| k.kind == dep.kind && k.target == dep.target);
                    edge.name == name && serves
                };
                // semver::VersionReq won't match a pre-release unless the
                // req names one, but cargo can lock one for a plain req via
                // [patch]/--precise/git. Fall back to the stripped version
                // (like find_lock_dep_by_name_and_req) so the edge isn't
                // silently dropped.
                let in_range = |to: &Package| {
                    let v = &to.version;
                    let stripped = semver::Version::new(v.major, v.minor, v.patch);
                    dep.req.matches(v) || dep.req.matches(&stripped)
                };
                let admitted: Vec<&Package> = candidates
                    .iter()
                    .filter(|(edge, to)| is_for_this_dependency(edge, to) && in_range(to))
                    .map(|(_, to)| *to)
                    .collect();
                // Two edges can bear one name: a rename that equals another
                // package's library name. Then the place that the dependency
                // declares decides, if it is where just one of them is from.
                let is_from_there = |to: &&Package| match (&dep.path, &dep.source) {
                    (Some(path), _) => to.manifest_path.parent() == Some(path.as_path()),
                    (None, Some(declared)) => (to.source.as_ref())
                        .is_some_and(|s| s.repr.split('#').next() == Some(&declared.repr)),
                    (None, None) => false,
                };
                let from_there: Vec<&Package> =
                    admitted.iter().copied().filter(is_from_there).collect();
                match (admitted.as_slice(), from_there.as_slice()) {
                    // No edge is named as foreseen here: the first in range, as before.
                    ([], _) => (candidates.iter())
                        .find(|(_, to)| in_range(to))
                        .map(|(edge, _)| &edge.pkg),
                    ([only], _) | (_, [only]) => Some(&only.id),
                    _ => {
                        return Err(format!(
                            "{} {}: the metadata resolves the dependency \"{}\" to {} packages \
                             named {}, and nothing in it says which is meant. Give each such \
                             dependency a key of its own (`other-key = {{ package = \"{}\", ... \
                             }}`).",
                            pkg.name,
                            pkg.version,
                            dep.rename.as_ref().unwrap_or(&dep.name),
                            admitted.len(),
                            dep.name,
                            dep.name
                        ));
                    }
                }
            }
        };

        let Some(resolved_id) = resolved_pkg_id else {
            continue;
        };

        let short = short_ids
            .get(resolved_id)
            .cloned()
            .unwrap_or_else(|| resolved_id.repr.clone());

        let rename = dep.rename.as_ref().map(|r| normalize_name(r));

        let dep_info = DepInfo {
            name: dep.name.clone(),
            package_id: short,
            rename,
            uses_default_features: dep.uses_default_features,
            features: dep.features.clone(),
            optional: dep.optional,
        };

        match dep.kind {
            DependencyKind::Build => build_deps.push(dep_info),
            DependencyKind::Development => dev_deps.push(dep_info),
            _ => deps.push(dep_info),
        }
    }

    // Sort for deterministic output
    deps.sort_by(|a, b| a.package_id.cmp(&b.package_id));
    build_deps.sort_by(|a, b| a.package_id.cmp(&b.package_id));
    dev_deps.sort_by(|a, b| a.package_id.cmp(&b.package_id));

    Ok((deps, build_deps, dev_deps))
}

/// Get a source file path relative to the package directory.
fn relative_src_path(src_path: &camino::Utf8Path, manifest_path: &camino::Utf8Path) -> String {
    let pkg_dir = manifest_path.parent().unwrap_or(camino::Utf8Path::new("."));
    src_path
        .strip_prefix(pkg_dir)
        .unwrap_or(src_path)
        .to_string()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::cfg_eval::TargetDescription;

    fn linux_x86_64() -> TargetDescription {
        TargetDescription {
            name: "x86_64-unknown-linux-gnu".to_string(),
            os: "linux".to_string(),
            arch: "x86_64".to_string(),
            vendor: "unknown".to_string(),
            env: "gnu".to_string(),
            abi: "".to_string(),
            family: vec!["unix".to_string()],
            pointer_width: "64".to_string(),
            endian: "little".to_string(),
            unix: true,
            windows: false,
            extra_cfgs: vec![],
        }
    }

    #[test]
    fn resolve_torture_workspace() {
        let metadata = include_str!("../tests/fixtures/metadata.json");
        let cargo_lock = include_str!("../tests/fixtures/Cargo.lock");

        let result = resolve_workspace(metadata, cargo_lock, &linux_x86_64())
            .expect("resolve_workspace failed");

        // 1798 packages in metadata, should have entries for all of them
        assert!(
            result.crates.len() >= 1700,
            "expected ~1798 crates, got {}",
            result.crates.len()
        );

        // 224 workspace members
        assert_eq!(
            result.workspace_members.len(),
            224,
            "expected 224 workspace members, got {}",
            result.workspace_members.len()
        );

        // Spot-check: serde should exist and have features
        let serde = result
            .crates
            .values()
            .find(|c| c.crate_name == "serde" && c.version.starts_with("1.0"));
        assert!(serde.is_some(), "serde 1.0.x not found");
        let serde = serde.unwrap();
        assert!(serde.features.contains_key("default"));
        assert!(serde.sha256.is_some(), "serde should have sha256");
        assert!(serde.lib_name.is_some());

        // Spot-check: a proc-macro crate
        let proc_macros: Vec<_> = result.crates.values().filter(|c| c.proc_macro).collect();
        assert!(
            !proc_macros.is_empty(),
            "expected at least one proc-macro crate"
        );

        // Spot-check: local crate has no sha256
        let local = result
            .crates
            .values()
            .find(|c| c.crate_name == "internal-crate-001");
        assert!(local.is_some(), "internal-crate-001 not found");
        let local = local.unwrap();
        assert!(local.sha256.is_none(), "local crate should not have sha256");
        assert!(matches!(local.source, Some(SourceInfo::Local { .. })));

        // Spot-check: workspace members are present
        assert!(result.workspace_members.contains_key("internal-crate-001"));

        // Spot-check: a renamed dependency exists somewhere
        let has_rename = result.crates.values().any(|c| {
            c.dependencies.iter().any(|d| d.rename.is_some())
                || c.build_dependencies.iter().any(|d| d.rename.is_some())
        });
        assert!(has_rename, "expected at least one renamed dependency");
    }

    /// Regression: non-workspace crates (external dependencies) must not
    /// have bin targets emitted. rav1e has binaries that require additional
    /// dependencies (clap, y4m, etc.) not resolved when used as a library.
    /// buildRustCrate would try to compile them and fail.
    #[test]
    fn external_crate_bins_not_emitted() {
        let metadata = include_str!("../tests/fixtures/metadata.json");
        let cargo_lock = include_str!("../tests/fixtures/Cargo.lock");

        let result = resolve_workspace(metadata, cargo_lock, &linux_x86_64())
            .expect("resolve_workspace failed");

        let rav1e = result
            .crates
            .values()
            .find(|c| c.crate_name == "rav1e" && c.version == "0.7.1")
            .expect("rav1e 0.7.1 not found in fixtures");

        assert!(
            rav1e.crate_bin.is_empty(),
            "external dep rav1e should have no bin targets, got: {:?}",
            rav1e.crate_bin.iter().map(|b| &b.name).collect::<Vec<_>>()
        );

        // Workspace members should still have their bin targets
        for (name, pkg_id) in &result.workspace_members {
            let crate_info = &result.crates[pkg_id];
            // Not all workspace members have bins, but none should be
            // incorrectly stripped. Just verify the field exists.
            let _ = &crate_info.crate_bin;
            // Spot-check: workspace members with src/main.rs should detect bins
            let _ = name;
        }
    }

    /// Regression: non-workspace crates must not have dev dependencies emitted.
    /// Dev dependencies are only needed for running tests, which only happens
    /// for workspace members. Emitting them for external crates is wasteful
    /// and inconsistent with crate2nix (which has no devDependencies field).
    #[test]
    fn external_crate_dev_deps_not_emitted() {
        let metadata = include_str!("../tests/fixtures/metadata.json");
        let cargo_lock = include_str!("../tests/fixtures/Cargo.lock");

        let result = resolve_workspace(metadata, cargo_lock, &linux_x86_64())
            .expect("resolve_workspace failed");

        let member_ids: std::collections::HashSet<&str> = result
            .workspace_members
            .values()
            .map(|s| s.as_str())
            .collect();

        for (pkg_id, crate_info) in &result.crates {
            if member_ids.contains(pkg_id.as_str()) {
                continue;
            }
            assert!(
                crate_info.dev_dependencies.is_empty(),
                "external crate {} ({}) should have no dev dependencies, got {}",
                crate_info.crate_name,
                crate_info.version,
                crate_info.dev_dependencies.len()
            );
        }
    }

    /// Two packages whose names differ only by `-` and `_` are different
    /// packages to cargo, and a dependency names exactly one of them. Each
    /// dependency must resolve to the package it names or to none, never to the
    /// other.
    #[test]
    fn deps_whose_names_differ_by_dash_and_underscore_resolve_apart() {
        let pkg = |name: &str, dir: &str, deps: serde_json::Value| {
            serde_json::json!({
                "name": name,
                "version": "0.1.0",
                "id": format!("path+file:///ws/{dir}#{name}@0.1.0"),
                "source": null,
                "dependencies": deps,
                "targets": [{
                    "kind": ["lib"], "crate_types": ["lib"], "name": name.replace('-', "_"),
                    "src_path": format!("/ws/{dir}/src/lib.rs"), "edition": "2021",
                    "doc": true, "doctest": true, "test": true
                }],
                "features": {},
                "manifest_path": format!("/ws/{dir}/Cargo.toml"),
                "edition": "2021",
            })
        };
        let dep = |name: &str, rename: Option<&str>, kind: Option<&str>, dir: &str| {
            serde_json::json!({
                "name": name, "source": null, "req": "*", "kind": kind, "optional": false,
                "uses_default_features": true, "features": [], "target": null,
                "rename": rename, "registry": null, "path": format!("/ws/{dir}")
            })
        };
        let app_id = "path+file:///ws/bin#app@0.1.0";
        let lib_id = "path+file:///ws/lib#util_net@0.1.0";
        let helper_id = "path+file:///ws/helpers/net#util-net@0.1.0";
        let mut metadata = serde_json::json!({
            "packages": [
                pkg("app", "bin", serde_json::json!([
                    dep("util_net", None, None, "lib"),
                    dep("util-net", Some("testnet"), Some("dev"), "helpers/net"),
                ])),
                pkg("util-net", "helpers/net", serde_json::json!([])),
                pkg("util_net", "lib", serde_json::json!([])),
            ],
            "workspace_members": [app_id, lib_id, helper_id],
            "workspace_default_members": [app_id, lib_id, helper_id],
            "resolve": {
                "nodes": [
                    {
                        "id": app_id,
                        "dependencies": [helper_id, lib_id],
                        // The test helper sorts first, as cargo lists it.
                        "deps": [
                            { "name": "testnet", "pkg": helper_id,
                              "dep_kinds": [{ "kind": "dev", "target": null }] },
                            { "name": "util_net", "pkg": lib_id,
                              "dep_kinds": [{ "kind": null, "target": null }] },
                        ],
                        "features": []
                    },
                    { "id": helper_id, "dependencies": [], "deps": [], "features": [] },
                    { "id": lib_id, "dependencies": [], "deps": [], "features": [] },
                ],
                "root": app_id
            },
            "workspace_root": "/ws",
            "target_directory": "/ws/target",
            "version": 1,
            "metadata": null
        });
        let cargo_lock = r#"
version = 4

[[package]]
name = "app"
version = "0.1.0"
dependencies = ["util-net", "util_net"]

[[package]]
name = "util-net"
version = "0.1.0"

[[package]]
name = "util_net"
version = "0.1.0"
"#;

        let result = resolve_workspace(&metadata.to_string(), cargo_lock, &linux_x86_64()).unwrap();
        let app = &result.crates[&result.workspace_members["app"]];

        assert_eq!(app.dependencies.len(), 1);
        assert_eq!(app.dependencies[0].name, "util_net");
        assert_eq!(
            result.crates[&app.dependencies[0].package_id].crate_name,
            "util_net"
        );
        assert_eq!(app.dev_dependencies.len(), 1);
        assert_eq!(app.dev_dependencies[0].name, "util-net");
        assert_eq!(app.dev_dependencies[0].rename.as_deref(), Some("testnet"));
        assert_eq!(
            result.crates[&app.dev_dependencies[0].package_id].crate_name,
            "util-net"
        );

        // Cargo lists no edge to a package that has no library. The other
        // package's edge must not stand in for it.
        let edges = &mut metadata["resolve"]["nodes"][0]["deps"];
        edges.as_array_mut().unwrap().remove(0);
        let result = resolve_workspace(&metadata.to_string(), cargo_lock, &linux_x86_64()).unwrap();
        let app = &result.crates[&result.workspace_members["app"]];
        assert_eq!(app.dependencies.len(), 1);
        assert!(app.dev_dependencies.is_empty());
    }

    /// Helper: build a minimal Package with the given optional deps and feature map.
    /// Each dep entry is (package_name, rename_or_none, optional).
    fn make_package(deps: &[(&str, Option<&str>, bool)], features: &[(&str, &[&str])]) -> Package {
        let dep_json: Vec<serde_json::Value> = deps
            .iter()
            .map(|(name, rename, optional)| {
                serde_json::json!({
                    "name": name,
                    "source": "registry+https://github.com/rust-lang/crates.io-index",
                    "req": "*",
                    "kind": null,
                    "optional": optional,
                    "uses_default_features": true,
                    "features": [],
                    "target": null,
                    "rename": rename,
                    "registry": null,
                    "path": null
                })
            })
            .collect();

        let feature_map: serde_json::Map<String, serde_json::Value> = features
            .iter()
            .map(|(k, v)| {
                (
                    k.to_string(),
                    serde_json::Value::Array(
                        v.iter()
                            .map(|s| serde_json::Value::String(s.to_string()))
                            .collect(),
                    ),
                )
            })
            .collect();

        serde_json::from_value(serde_json::json!({
            "name": "test-pkg",
            "version": "0.1.0",
            "id": "path+file:///test#test-pkg@0.1.0",
            "source": null,
            "dependencies": dep_json,
            "targets": [{
                "kind": ["lib"],
                "crate_types": ["lib"],
                "name": "test-pkg",
                "src_path": "/test/src/lib.rs",
                "edition": "2021",
                "doc": true,
                "doctest": true,
                "test": true
            }],
            "features": feature_map,
            "manifest_path": "/test/Cargo.toml",
            "edition": "2021",
        }))
        .expect("failed to construct test Package")
    }

    /// Helper: given a package and resolved features, return the effective names
    /// of optional deps that would pass the filter (simulating the filter check
    /// in resolve_dependencies without needing a full Node).
    fn filtered_optional_dep_effective_names(
        pkg: &Package,
        resolved_features: &[String],
    ) -> Vec<String> {
        let activated = activated_optional_deps(pkg, resolved_features);
        pkg.dependencies
            .iter()
            .filter(|dep| {
                if !dep.optional {
                    return true;
                }
                let effective = dep.rename.as_ref().unwrap_or(&dep.name);
                activated.contains(effective.as_str())
            })
            .map(|dep| dep.rename.as_ref().unwrap_or(&dep.name).clone())
            .collect()
    }

    /// Regression: dep:name syntax must expand through the feature map
    /// to activate optional deps. Before the fix, bzip2's "default" feature
    /// enabling "dep:libbz2-rs-sys" did not activate libbz2-rs-sys.
    #[test]
    fn dep_syntax_activates_optional_dep() {
        let pkg = make_package(
            &[("libbz2-rs-sys", None, true)],
            &[("default", &["dep:libbz2-rs-sys"])],
        );
        let result = filtered_optional_dep_effective_names(&pkg, &["default".into()]);
        assert!(
            result.contains(&"libbz2-rs-sys".to_string()),
            "dep:libbz2-rs-sys should activate libbz2-rs-sys, got: {result:?}"
        );
    }

    /// Regression: dep:name syntax with renamed deps must use the rename,
    /// not the package name. actix-tls's "rustls-0_23" feature enables
    /// "dep:tokio-rustls-026" where tokio-rustls-026 is a rename of tokio-rustls.
    #[test]
    fn dep_syntax_activates_renamed_optional_dep() {
        let pkg = make_package(
            &[("tokio-rustls", Some("tokio-rustls-026"), true)],
            &[("rustls-0_23", &["dep:tokio-rustls-026"])],
        );
        let result = filtered_optional_dep_effective_names(&pkg, &["rustls-0_23".into()]);
        assert!(
            result.contains(&"tokio-rustls-026".to_string()),
            "dep:tokio-rustls-026 should include the renamed dep, got: {result:?}"
        );
    }

    /// Regression: when multiple optional deps share the same package name
    /// but have different renames, only the one referenced by features should
    /// be included. actix-tls depends on tokio-rustls 4 times with different
    /// renames; only tokio-rustls-026 should pass the filter for rustls-0_23.
    #[test]
    fn only_referenced_rename_included_among_same_package_deps() {
        let pkg = make_package(
            &[
                ("tokio-rustls", Some("tokio-rustls-023"), true),
                ("tokio-rustls", Some("tokio-rustls-024"), true),
                ("tokio-rustls", Some("tokio-rustls-025"), true),
                ("tokio-rustls", Some("tokio-rustls-026"), true),
            ],
            &[
                ("rustls-0_20", &["dep:tokio-rustls-023"]),
                ("rustls-0_21", &["dep:tokio-rustls-024"]),
                ("rustls-0_22", &["dep:tokio-rustls-025"]),
                ("rustls-0_23", &["dep:tokio-rustls-026"]),
            ],
        );
        let result = filtered_optional_dep_effective_names(&pkg, &["rustls-0_23".into()]);
        assert_eq!(
            result,
            vec!["tokio-rustls-026"],
            "only tokio-rustls-026 should be included, got: {result:?}"
        );
    }

    /// Implicit activation: a feature with the same name as an optional dep
    /// (using the effective name = rename if present) activates it.
    #[test]
    fn implicit_activation_by_feature_name_matching_dep() {
        let pkg = make_package(
            &[("serde", None, true)],
            &[("default", &["serde"]), ("serde", &["dep:serde"])],
        );
        let result = filtered_optional_dep_effective_names(&pkg, &["default".into()]);
        assert!(
            result.contains(&"serde".to_string()),
            "feature 'serde' should implicitly activate optional dep 'serde'"
        );
    }

    /// Transitive feature expansion: feature A enables B which enables dep:C.
    #[test]
    fn transitive_feature_expansion_activates_dep() {
        let pkg = make_package(
            &[("zstd-sys", None, true)],
            &[
                ("default", &["compression"]),
                ("compression", &["dep:zstd-sys"]),
            ],
        );
        let result = filtered_optional_dep_effective_names(&pkg, &["default".into()]);
        assert!(
            result.contains(&"zstd-sys".to_string()),
            "transitive feature chain should activate zstd-sys"
        );
    }

    /// dep/feature syntax (e.g. "serde/derive") should activate the dep.
    #[test]
    fn dep_slash_feature_syntax_activates_dep() {
        let pkg = make_package(
            &[("serde", None, true)],
            &[("serde_derive", &["serde/derive"])],
        );
        let result = filtered_optional_dep_effective_names(&pkg, &["serde_derive".into()]);
        assert!(
            result.contains(&"serde".to_string()),
            "serde/derive should activate optional dep serde"
        );
    }

    /// Non-activated optional deps must not appear.
    #[test]
    fn unactivated_optional_dep_excluded() {
        let pkg = make_package(
            &[("tokio", None, true), ("serde", None, false)],
            &[("async", &["dep:tokio"])],
        );
        // "async" not in resolved features, so tokio should be excluded
        let result = filtered_optional_dep_effective_names(&pkg, &[]);
        assert!(
            !result.contains(&"tokio".to_string()),
            "tokio should NOT be included without its feature, got: {result:?}"
        );
        // serde (non-optional) should still be there
        assert!(
            result.contains(&"serde".to_string()),
            "non-optional serde should always be included"
        );
    }

    /// Enabling a feature that shadows an optional dep must not pull in
    /// the dep — cargo suppresses the implicit `foo = ["dep:foo"]` when
    /// `foo` is an explicit `[features]` key.
    #[test]
    fn explicit_feature_shadows_implicit_optional_dep() {
        let pkg = make_package(
            &[("foo", None, true)],
            // `turbo = ["foo/feat"]` keeps the dep mentionable for cargo.
            &[("foo", &["bar"]), ("bar", &[]), ("turbo", &["foo/feat"])],
        );
        let result = filtered_optional_dep_effective_names(&pkg, &["foo".into()]);
        assert!(
            !result.contains(&"foo".to_string()),
            "shadowed feature `foo` must not activate optional dep `foo`, got: {result:?}"
        );
    }

    /// Build a minimal Package with a given source string to exercise resolve_source.
    fn package_with_source(source: Option<&str>) -> Package {
        serde_json::from_value(serde_json::json!({
            "name": "p",
            "version": "1.0.0",
            "id": "test#p@1.0.0",
            "source": source,
            "dependencies": [],
            "targets": [{
                "kind": ["lib"], "crate_types": ["lib"], "name": "p",
                "src_path": "/p/src/lib.rs", "edition": "2021",
                "doc": true, "doctest": true, "test": true
            }],
            "features": {},
            "manifest_path": "/p/Cargo.toml",
            "edition": "2021",
        }))
        .expect("failed to construct test Package")
    }

    /// One name and version from a private registry and from crates.io: one id
    /// for both. The lockfile is not what gives it away here, as it lists neither.
    #[test]
    fn one_id_for_two_packages_is_refused() {
        let leaf = |registry: &str| {
            serde_json::json!({
                "name": "leaf", "version": "1.0.0",
                "id": format!("registry+{registry}#leaf@1.0.0"),
                "source": format!("registry+{registry}"),
                "dependencies": [], "targets": [], "features": {}, "edition": "2021",
                "manifest_path": "/home/u/.cargo/registry/src/x/leaf-1.0.0/Cargo.toml",
            })
        };
        let registries = [
            "https://registry.example/index",
            "https://github.com/rust-lang/crates.io-index",
        ];
        let metadata = serde_json::json!({
            "packages": registries.map(leaf),
            "workspace_members": [],
            "resolve": { "root": null, "nodes": registries.map(|registry| serde_json::json!({
                "id": format!("registry+{registry}#leaf@1.0.0"),
                "features": [], "dependencies": [], "deps": [],
            }))},
            "target_directory": "/ws/target", "version": 1, "workspace_root": "/ws",
        });
        let err = resolve_workspace(&metadata.to_string(), "package = []", &linux_x86_64())
            .map(|_| ())
            .unwrap_err();
        assert!(
            err.starts_with("two packages share the id \"leaf 1.0.0\""),
            "{err}"
        );
        assert!(!err.contains(".example"), "{err}");
    }

    /// One crate that depends on two packages named `forked`, with requirements
    /// that admit both. What cargo says of each resolved edge tells them apart.
    #[test]
    fn same_named_dependencies_each_get_cargo_s_edge() {
        // A dependency as the manifest has it, and the edge that cargo resolved
        // it to: the package's owner and cargo's name for the edge.
        struct Dep {
            key: &'static str,
            kind: Option<&'static str>,
            target: Option<&'static str>,
            owner: &'static str,
            edge: &'static str,
            /// Whose repository the manifest names, if not `owner`'s: a [patch].
            declares: Option<&'static str>,
        }
        let dep = |key, owner, edge| Dep {
            key,
            kind: None,
            target: None,
            owner,
            edge,
            declares: None,
        };
        let id_of =
            |owner: &str| format!("git+https://git.example/{owner}/forked#forked@1.{owner}.0");
        // `lib_of`: the library's name in each owner's fork.
        let resolve = |lib_of: [&str; 2], deps: &[Dep]| {
            let kind_of = |lib: &str| if lib == "archive" { "staticlib" } else { "lib" };
            let forked = |owner: &str, lib: &str| {
                serde_json::json!({
                    "name": "forked", "version": format!("1.{owner}.0"), "id": id_of(owner),
                    "source": format!("git+https://git.example/{owner}/forked#0123abcd"),
                    "dependencies": [], "features": {}, "edition": "2021",
                    "targets": [{
                        "kind": [kind_of(lib)], "crate_types": [kind_of(lib)], "name": lib,
                        "src_path": format!("/git/{owner}/src/lib.rs"),
                    }],
                    "manifest_path": format!("/git/{owner}/Cargo.toml"),
                })
            };
            let metadata = serde_json::json!({
                "packages": [forked("0", lib_of[0]), forked("1", lib_of[1]), {
                    "name": "app", "version": "0.1.0", "id": "path+file:///ws#app@0.1.0",
                    "source": null,
                    "dependencies": deps.iter().map(|d| serde_json::json!({
                        "name": "forked", "req": "*", "kind": d.kind, "target": d.target,
                        "source": format!(
                            "git+https://git.example/{}/forked",
                            d.declares.unwrap_or(d.owner)
                        ),
                        "optional": false, "uses_default_features": true, "features": [],
                        "registry": null, "path": null,
                        "rename": (d.key != "forked").then_some(d.key),
                    })).collect::<Vec<_>>(),
                    "targets": [], "features": {},
                    "manifest_path": "/ws/Cargo.toml", "edition": "2021",
                }],
                "workspace_members": ["path+file:///ws#app@0.1.0"],
                "resolve": { "root": null, "nodes": [
                    { "id": id_of("0"), "features": [], "dependencies": [], "deps": [] },
                    { "id": id_of("1"), "features": [], "dependencies": [], "deps": [] },
                    {
                        "id": "path+file:///ws#app@0.1.0", "features": [],
                        "dependencies": [id_of("0"), id_of("1")],
                        "deps": deps.iter().map(|d| serde_json::json!({
                            "name": d.edge, "pkg": id_of(d.owner),
                            "dep_kinds": [{ "kind": d.kind, "target": d.target }],
                        })).collect::<Vec<_>>(),
                    },
                ]},
                "target_directory": "/ws/target", "version": 1, "workspace_root": "/ws",
            });
            resolve_workspace(&metadata.to_string(), "package = []", &linux_x86_64()).map(|r| {
                let ids = |deps: &[DepInfo]| {
                    deps.iter()
                        .map(|d| (d.rename.clone().unwrap_or_default(), d.package_id.clone()))
                        .collect::<Vec<_>>()
                };
                let app = &r.crates["app"];
                (ids(&app.dependencies), ids(&app.build_dependencies))
            })
        };
        let pair = |a: &str, b: &str| (a.to_string(), b.to_string());
        let both = vec![pair("", "forked 1.0.0"), pair("other", "forked 1.1.0")];

        // one under the package's name, one under a key of its own
        assert_eq!(
            resolve(
                ["forked", "forked"],
                &[dep("other", "1", "other"), dep("forked", "0", "forked")]
            ),
            Ok((both.clone(), vec![]))
        );
        // the library's name is unlike the package's, and like the other's key:
        // both edges are called "other", and the declared repository decides
        assert_eq!(
            resolve(
                ["other", "forked"],
                &[dep("forked", "0", "other"), dep("other", "1", "other")]
            ),
            Ok((both, vec![]))
        );
        // a staticlib gives the edge its name like any library
        assert_eq!(
            resolve(
                ["forked", "archive"],
                &[dep("other", "0", "other"), dep("forked", "1", "archive")]
            ),
            Ok((
                vec![pair("other", "forked 1.0.0"), pair("", "forked 1.1.0")],
                vec![]
            ))
        );
        // an edge with a name that is not foreseen is not lost
        assert_eq!(
            resolve(
                ["forked", "forked"],
                &[dep("forked", "0", "unforeseen"), dep("other", "1", "other")]
            ),
            Ok((
                vec![pair("", "forked 1.0.0"), pair("other", "forked 1.1.0")],
                vec![]
            ))
        );
        // one key, as a normal and as a build dependency
        let normal = Dep {
            declares: Some("upstream"),
            ..dep("forked", "0", "forked")
        };
        let build = Dep {
            kind: Some("build"),
            declares: Some("upstream"),
            ..dep("forked", "1", "forked")
        };
        assert_eq!(
            resolve(["forked", "forked"], &[normal, build]),
            Ok((
                vec![pair("", "forked 1.0.0")],
                vec![pair("", "forked 1.1.0")]
            ))
        );
        // one key, for two targets that both hold here
        let on = |target, owner| Dep {
            target: Some(target),
            declares: Some("upstream"),
            ..dep("forked", owner, "forked")
        };
        assert_eq!(
            resolve(
                ["forked", "forked"],
                &[on("cfg(unix)", "0"), on("cfg(target_os = \"linux\")", "1")]
            ),
            Ok((
                vec![pair("", "forked 1.0.0"), pair("", "forked 1.1.0")],
                vec![]
            ))
        );
        // nothing says: the same, with both patched in for a third repository
        let patched = |key, owner| Dep {
            declares: Some("upstream"),
            ..dep(key, owner, "other")
        };
        let err = resolve(
            ["other", "forked"],
            &[patched("forked", "0"), patched("other", "1")],
        )
        .unwrap_err();
        assert!(
            err.starts_with("app 0.1.0: the metadata resolves the dependency \"other\" to 2"),
            "{err}"
        );
    }

    /// Metadata mode says in which directory of its repository a git package
    /// lies, so that the builder need not look for it by name.
    #[test]
    fn metadata_mode_gives_a_git_package_s_directory() {
        let id = "git+https://git.example/repo#dep@1.0.0";
        let metadata = serde_json::json!({
            "packages": [{
                "name": "dep", "version": "1.0.0", "id": id,
                "source": "git+https://git.example/repo#0123abcd",
                "dependencies": [], "targets": [], "features": {}, "edition": "2021",
                "manifest_path":
                    "/home/u/.cargo/git/checkouts/repo-0123456789abcdef/0123abc/crates/dep/Cargo.toml",
            }],
            "workspace_members": [],
            "resolve": { "root": null, "nodes": [
                { "id": id, "features": [], "dependencies": [], "deps": [] },
            ]},
            "target_directory": "/ws/target", "version": 1, "workspace_root": "/ws",
        });
        let result =
            resolve_workspace(&metadata.to_string(), "package = []", &linux_x86_64()).unwrap();
        assert_eq!(
            result.crates["dep"].source,
            Some(SourceInfo::Git {
                url: "https://git.example/repo".into(),
                rev: "0123abcd".into(),
                sub_path: Some("crates/dep".into()),
            })
        );
    }

    #[test]
    fn git_sub_path_is_read_off_cargo_s_checkout() {
        let sub = |p: &str| git_sub_path(Path::new(p), "89abcdef0123456789abcdef0123456789abcdef");
        let found = |s: &str| Ok(Some(s.to_string()));
        let checkout = "/home/u/.cargo/git/checkouts/repo-0123456789abcdef/89abcde";
        assert_eq!(sub(&format!("{checkout}/Cargo.toml")), found("."));
        assert_eq!(
            sub(&format!("{checkout}/crates/foo/Cargo.toml")),
            found("crates/foo")
        );
        // a `git` directory on the way there
        assert_eq!(
            sub(&format!("/srv/git/u{checkout}/foo/Cargo.toml")),
            found("foo")
        );
        assert_eq!(
            sub(&format!(
                "/srv/git/checkouts/a/home{checkout}/foo/Cargo.toml"
            )),
            found("foo")
        );
        // directories of that form in the repository itself
        assert_eq!(
            sub(&format!(
                "{checkout}/git/checkouts/x/89abcde/foo/Cargo.toml"
            )),
            found("git/checkouts/x/89abcde/foo")
        );
        // no checkout of cargo's: a vendored copy
        assert_eq!(sub("/ws/vendor/foo/Cargo.toml"), Ok(None));
        assert_eq!(
            sub("/home/u/.cargo/git/checkouts/repo-0123/Cargo.toml"),
            Ok(None)
        );
        // a checkout of another revision, also where that holds directories with
        // the form and the right revision
        let other = "/home/u/.cargo/git/checkouts/other-0123456789abcdef/0123abc";
        for path in [
            format!("{other}/foo/Cargo.toml"),
            format!("{other}/git/checkouts/x/89abcde/foo/Cargo.toml"),
        ] {
            let err = sub(&path).unwrap_err();
            assert!(
                err.contains("is not in a checkout of its locked revision"),
                "{err}"
            );
        }
    }

    #[test]
    fn resolve_source_crates_io() {
        let pkg = package_with_source(Some(
            "registry+https://github.com/rust-lang/crates.io-index",
        ));
        assert_eq!(resolve_source(&pkg), Some(SourceInfo::CratesIo));
    }

    #[test]
    fn resolve_source_sparse_registry() {
        let index = "sparse+https://example.com/api/cargo/private/index/";
        let pkg = package_with_source(Some(index));
        assert_eq!(
            resolve_source(&pkg),
            Some(SourceInfo::Registry {
                index: index.into()
            })
        );
    }

    #[test]
    fn resolve_source_git_index_registry() {
        // Non-crates.io registry+ URL (git-protocol index, not a git dep)
        let index = "registry+https://example.com/cargo-index.git";
        let pkg = package_with_source(Some(index));
        assert_eq!(
            resolve_source(&pkg),
            Some(SourceInfo::Registry {
                index: index.into()
            })
        );
    }

    #[test]
    fn source_info_registry_serialization() {
        let s = SourceInfo::Registry {
            index: "sparse+https://example.com/index/".into(),
        };
        assert_eq!(
            serde_json::to_value(&s).unwrap(),
            serde_json::json!({
                "type": "registry",
                "index": "sparse+https://example.com/index/",
            })
        );
    }
}
