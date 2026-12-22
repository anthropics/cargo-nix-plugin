// Copyright 2026 Anthropic, PBC
// SPDX-License-Identifier: Apache-2.0

//! Resolve a cargo workspace from Cargo.lock + registry index, without cargo metadata.
//!
//! This avoids downloading crate sources at eval time. Fields that require
//! reading the crate's `Cargo.toml` (edition, procMacro, libPath, etc.) are
//! left as `None`/default so that `buildRustCrate` can auto-detect them at
//! build time.

use std::collections::{hash_map::Entry, BTreeMap, HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::str::FromStr;

use crate::cfg_eval::{matches_target, TargetDescription};
use crate::feature_resolve::{self, DepFeatureInfo, PackageFeatureInfo};
use crate::lockfile::{parse_lockfile, parse_toml};
use crate::registry;
use crate::resolve::{insert_crate, CrateInfo, DepInfo, DepLists, SourceInfo, WorkspaceResult};

mod manifest;
use manifest::{parse_workspace, GitCheckout, ManifestDep, WorkspaceManifest, WorkspaceMember};

/// A parsed Cargo.lock package entry.
#[derive(Debug, Clone, serde::Deserialize)]
struct LockPackage {
    name: String,
    version: String,
    #[serde(default)]
    source: Option<String>,
    #[serde(default)]
    checksum: Option<String>,
    /// Dependency references as they appear in Cargo.lock: "name" or "name version".
    #[serde(default)]
    dependencies: Vec<String>,
}

/// Resolve a workspace using Cargo.lock + registry index (no cargo metadata).
///
/// `workspace_root` is the directory containing the workspace Cargo.toml.
/// `cargo_lock` is the contents of Cargo.lock.
/// `cargo_home` is the path to the cargo home directory (for registry index).
/// `crates_io_index` is the (already normalized) sparse index URL used for
/// crates whose lockfile source is crates.io — callers obtain it via
/// [`registry::resolve_crates_io_index`].
/// `replaced` says which other registries are read from another index —
/// callers obtain it via [`registry::resolve_registry_replacements`].
#[allow(clippy::too_many_arguments)]
pub fn resolve_from_lockfile(
    workspace_root: &Path,
    cargo_lock: &str,
    cargo_home: &Path,
    crates_io_index: &str,
    replaced: &registry::RegistryReplacements,
    target: &TargetDescription,
    root_features: &[String],
    no_default_features: bool,
    git_sources: &HashMap<String, PathBuf>,
    allow_external_path_deps: bool,
) -> Result<WorkspaceResult, String> {
    // 1. Parse Cargo.lock
    let lock_packages = parse_lock_packages(cargo_lock)?;
    replaced.warn_ignored(lock_packages.iter().filter_map(|p| p.source.as_deref()));
    let lockfile_hashes = parse_lockfile(cargo_lock)?;

    // 2. Parse workspace manifests
    let workspace = parse_workspace(workspace_root, allow_external_path_deps)?;

    // 3. Build package ID shortener: "name" if unique, else "name version".
    let short_id = ShortId::new(&lock_packages);

    // 4. Build the resolved crates
    let workspace_member_names: HashSet<String> =
        workspace.members.iter().map(|m| m.name.clone()).collect();
    // Canonical workspace root for the out-of-tree path-dep check.
    let canonical_ws_root = crate::lockfile::canonical_dir(workspace_root)
        .unwrap_or_else(|_| workspace_root.to_path_buf());

    // Lockfile source string → sparse index URL (None for local/git): crates.io
    // through `crates_io_index` for mirrors (#20), others through `replaced`.
    let source_to_index_url =
        |source: Option<&str>| registry::source_to_index_url(source, crates_io_index, replaced);

    // Workspace members never carry a `source` in Cargo.lock; registry/git
    // crates always do. Cargo.lock can hold both a member and an external
    // crate with the same name at different versions, so name alone is not
    // enough.
    let is_workspace_member =
        |pkg: &LockPackage| pkg.source.is_none() && workspace_member_names.contains(&pkg.name);

    // Prefetch every (registry, name) the lockfile mentions before the
    // serial loop — cold-cache eval goes from O(n·RTT) to ~O(n/workers·RTT).
    let prefetch_jobs: Vec<registry::PrefetchJob> = lock_packages
        .iter()
        .filter(|p| !is_workspace_member(p))
        .filter_map(|p| {
            Some(registry::PrefetchJob {
                url: source_to_index_url(p.source.as_deref())?,
                name: p.name.clone(),
                version: p.version.clone(),
            })
        })
        .collect();
    let prefetched = registry::prefetch_index(cargo_home, &prefetch_jobs)
        .map_err(|e| replaced.note_in(e, crates_io_index))?;

    // Per-checkout cache of parsed git workspace manifests, so N crates from
    // one git repo (gitoxide: 36) don't re-walk/re-parse N times.
    let mut git_checkouts: HashMap<PathBuf, GitCheckout> = HashMap::new();

    let mut crates = BTreeMap::new();
    let mut workspace_members = BTreeMap::new();

    for pkg in &lock_packages {
        let sid = short_id.get(&pkg.name, &pkg.version);
        let local = local_package(&workspace, pkg, &lock_packages)?;

        if let Some((member, true)) = local {
            // Use the workspace member info from parsed Cargo.toml
            workspace_members.insert(member.name.clone(), sid.clone());

            let (dependencies, build_dependencies, dev_dependencies) = resolve_member_deps(
                member,
                Some(&workspace),
                &pkg.dependencies,
                &lock_packages,
                &short_id,
                target,
                true,
            )?;

            insert_crate(
                &mut crates,
                sid,
                CrateInfo {
                    crate_name: member.name.clone(),
                    version: member.version.clone(),
                    edition: member.edition.clone(),
                    sha256: None,
                    source: Some(SourceInfo::Local {
                        path: member.manifest_dir.clone(),
                    }),
                    dependencies,
                    build_dependencies,
                    dev_dependencies,
                    features: member.features.clone(),
                    resolved_default_features: Vec::new(), // filled in below
                    proc_macro: member.proc_macro,
                    build: member.build_script.clone(),
                    lib_path: member.lib_path.clone(),
                    lib_name: member.lib_name.clone(),
                    crate_bin: member.bin_targets.clone(),
                    test_targets: member.test_targets.clone(),
                    lib_crate_types: member.lib_crate_types.clone(),
                    links: member.links.clone(),
                    authors: member.authors.clone(),
                },
            )?;
        } else {
            // External crate — use registry index
            let mut source_info = resolve_pkg_source(pkg);
            let sha256 = lockfile_hashes
                .get(&(pkg.name.clone(), pkg.version.clone()))
                .cloned();

            let index_url = source_to_index_url(pkg.source.as_deref());

            // Hard-fail on index lookup errors: silently continuing with
            // empty deps yields derivations that E0433 deep in the sandbox.
            let index_version = index_url
                .as_deref()
                .map(|url| {
                    prefetched
                        .get(&(url.to_owned(), pkg.name.clone()))
                        .and_then(|krate| registry::find_version(krate, &pkg.version))
                        .cloned()
                        .map_or_else(
                            || registry::lookup_version(cargo_home, url, &pkg.name, &pkg.version),
                            Ok,
                        )
                        .map_err(|e| {
                            format!(
                                "failed to look up {} {} in index '{}'{}: {e}",
                                pkg.name,
                                pkg.version,
                                registry::redacted(url),
                                replaced.note_for(pkg.source.as_deref())
                            )
                        })
                })
                .transpose()?;

            if let Some(version) = &index_version {
                replaced
                    .check_checksum(
                        pkg.source.as_deref(),
                        &version.checksum.to_string(),
                        pkg.checksum.as_deref(),
                    )
                    .map_err(|e| {
                        format!(
                            "cannot take {} {} from index '{}': {e}",
                            pkg.name,
                            pkg.version,
                            registry::redacted(index_url.as_deref().unwrap_or_default())
                        )
                    })?;
            }

            // Set when we parsed a Cargo.toml at eval time (git/path deps).
            // Registry crates stay None — buildRustCrate auto-detects those
            // fields at build time, but procMacro is needed at eval time for
            // lib/default.nix's cross-compile routing.
            let mut manifest_member: Option<WorkspaceMember> = None;
            let (dependencies, build_dependencies, features_btree) =
                if let Some(ref version) = index_version {
                    let (deps, build_deps) = resolve_index_deps(
                        version,
                        &lock_packages,
                        &short_id,
                        &pkg.dependencies,
                        target,
                    )
                    .map_err(|e| format!("{} {}, {e}", pkg.name, pkg.version))?;
                    let features = registry::features_for_version(version);
                    (deps, build_deps, features.into_iter().collect())
                } else if let Some(SourceInfo::Git { url, rev, .. }) = &source_info {
                    // Git dependency — read its Cargo.toml from the
                    // pre-fetched checkout the Nix wrapper handed us.
                    let key = format!("{url}#{rev}");
                    let shown_key = registry::redacted(&key);
                    let checkout_path = git_sources.get(&key).ok_or_else(|| {
                        format!(
                        "git source for {} {} not provided: expected gitSources.\"{shown_key}\" \
                             to point at a checkout (lib/default.nix should derive this \
                             automatically from Cargo.lock)",
                        pkg.name, pkg.version,
                    )
                    })?;
                    let checkout = match git_checkouts.entry(checkout_path.clone()) {
                        Entry::Occupied(e) => e.into_mut(),
                        Entry::Vacant(e) => e.insert(GitCheckout::scan(checkout_path)?),
                    };
                    let member = checkout.find(&pkg.name, &pkg.version, &shown_key)?;
                    let (deps, build_deps, _) = resolve_member_deps(
                        member,
                        None,
                        &pkg.dependencies,
                        &lock_packages,
                        &short_id,
                        target,
                        false,
                    )?;
                    // Re-derive source_info with the sub-path now that we
                    // know which sub-directory holds this crate.
                    let sub_path = member
                        .manifest_dir
                        .strip_prefix(&*checkout_path.to_string_lossy())
                        .map(|s| s.trim_start_matches('/'))
                        .map(|s| if s.is_empty() { "." } else { s })
                        .map(String::from);
                    source_info = Some(SourceInfo::Git {
                        url: url.clone(),
                        rev: rev.clone(),
                        sub_path,
                    });
                    manifest_member = Some(member.clone());
                    (deps, build_deps, member.features.clone())
                } else if pkg.source.is_none() {
                    // Local path dependency that is NOT a [workspace] member.
                    // `parse_workspace` discovered it by following `path = "..."`
                    // edges; the lockfile records no path for it.
                    let (member, _) = local.ok_or_else(|| {
                        format!(
                            "package {} {} has no `source` in Cargo.lock and is not a \
                             workspace member. It is likely a `path = \"...\"` dependency, \
                             but the search along such dependencies from {} found no \
                             directory with that name and version. It follows no [patch], and \
                             stops at a second directory of one name. If Cargo.lock is out \
                             of date, `cargo update --workspace` updates it. If the package \
                             lives outside the workspace src, it cannot be built (the Nix \
                             derivation only sees `src`). Else pass `metadata` (README, \
                             \"Explicit metadata\"), which records where it is.",
                            pkg.name,
                            pkg.version,
                            workspace_root.display(),
                        )
                    })?;
                    // Reject paths escaping the workspace src: the drv gets
                    // `src = <workspace>`, so ../sibling builds the wrong
                    // directory. Unless the caller opted in via
                    // `allowExternalPathDeps` and supplies src itself (a
                    // `buildRustCrateForPkgs` interceptor by crateName).
                    let dir = std::fs::canonicalize(&member.manifest_dir)
                        .unwrap_or_else(|_| PathBuf::from(&member.manifest_dir));
                    if !allow_external_path_deps && !dir.starts_with(&canonical_ws_root) {
                        return Err(format!(
                            "path dependency {} at {} is outside the workspace root {}. \
                             cargo-nix-plugin builds local crates from `src`; a path dep \
                             that points outside it has no source in the build sandbox. \
                             Either add it to [workspace].members and move it under the \
                             workspace, or vendor it.",
                            pkg.name,
                            dir.display(),
                            canonical_ws_root.display(),
                        ));
                    }
                    let (deps, build_deps, _) = resolve_member_deps(
                        member,
                        None,
                        &pkg.dependencies,
                        &lock_packages,
                        &short_id,
                        target,
                        false,
                    )?;
                    source_info = Some(SourceInfo::Local {
                        path: member.manifest_dir.clone(),
                    });
                    manifest_member = Some(member.clone());
                    (deps, build_deps, member.features.clone())
                } else {
                    return Err(format!(
                        "Cargo.lock gives {} {} a `source` that is neither a registry nor a git \
                         URL ending in #<commit>. Correct that entry.",
                        pkg.name, pkg.version,
                    ));
                };

            // For git and path deps we parsed the manifest ourselves — don't
            // leave edition/proc_macro/lib_path for build-time auto-detect.
            let path_member = manifest_member.as_ref();

            insert_crate(
                &mut crates,
                sid,
                CrateInfo {
                    crate_name: pkg.name.clone(),
                    version: pkg.version.clone(),
                    // These fields will be auto-detected at build time by buildRustCrate
                    edition: path_member.map(|m| m.edition.clone()).unwrap_or_default(),
                    sha256,
                    source: source_info,
                    dependencies,
                    build_dependencies,
                    dev_dependencies: Vec::new(), // Not needed for external crates
                    features: features_btree,
                    resolved_default_features: Vec::new(), // filled in below
                    proc_macro: path_member.map(|m| m.proc_macro).unwrap_or(false),
                    build: path_member.and_then(|m| m.build_script.clone()),
                    lib_path: path_member.and_then(|m| m.lib_path.clone()),
                    lib_name: path_member.and_then(|m| m.lib_name.clone()),
                    crate_bin: Vec::new(), // Not needed for external crates
                    test_targets: Vec::new(),
                    lib_crate_types: path_member
                        .map(|m| m.lib_crate_types.clone())
                        .unwrap_or_default(),
                    // Deliberately not `version.links`: mirrors back-fill it
                    // later, re-hashing dependents; the builder reads Cargo.toml.
                    links: path_member.and_then(|m| m.links.clone()),
                    authors: Vec::new(),
                },
            )?;
        }
    }

    // --- Feature resolution ---
    // Build PackageFeatureInfo for every crate from its CrateInfo.
    let mut feature_packages: HashMap<String, PackageFeatureInfo> = HashMap::new();
    for (pkg_id, info) in &crates {
        // Keyed by *local* dep name (raw, dash-preserved) — what `dep:X` and
        // `X/feat` rules reference. Dev-deps included: resolver v2 unifies
        // dev/normal within a unit, and a dev-only edge (e.g. ripgrep →
        // serde_derive) is otherwise unreachable.
        let deps_iter = info
            .dependencies
            .iter()
            .chain(&info.build_dependencies)
            .chain(&info.dev_dependencies);
        let optional_deps = deps_iter
            .clone()
            .filter(|d| d.optional)
            .map(|d| d.local_name().to_string())
            .collect();
        let all_deps: Vec<DepFeatureInfo> = deps_iter
            .map(|d| DepFeatureInfo {
                name: d.local_name().to_string(),
                package_id: d.package_id.clone(),
                uses_default_features: d.uses_default_features,
                features: d.features.clone(),
                optional: d.optional,
            })
            .collect();

        feature_packages.insert(
            pkg_id.clone(),
            PackageFeatureInfo {
                features: info.features.clone(),
                dependencies: all_deps,
                optional_deps,
            },
        );
    }

    // Roots: workspace members with requested features.
    //
    // root_features accepts two forms, mirroring `cargo build --workspace
    // --features …` at the workspace root:
    //   - "feat"      — seeded on every workspace member that defines it
    //   - "pkg/feat"  — seeded on workspace member `pkg` only
    // An unknown `pkg` is a hard error: previously the entry fell through
    // expand_features' optional-dep branch and was discarded silently,
    // leaving the target member with no features at all.
    let mut bare: Vec<String> = Vec::new();
    let mut scoped: BTreeMap<&str, Vec<String>> = BTreeMap::new();
    for entry in root_features {
        match entry.split_once('/') {
            Some((pkg, feat)) if workspace_members.contains_key(pkg) => {
                scoped.entry(pkg).or_default().push(feat.to_string());
            }
            Some((pkg, _)) => {
                return Err(format!(
                    "rootFeatures entry {entry:?}: {pkg:?} is not a workspace member. \
                     Use a bare feature name to enable it on every member, or the \
                     correct member name for package-scoped selection."
                ));
            }
            None => bare.push(entry.clone()),
        }
    }
    let root_packages: Vec<(String, Vec<String>)> = workspace_members
        .iter()
        .map(|(name, pkg_id)| {
            let mut features = bare.clone();
            if let Some(extra) = scoped.get(name.as_str()) {
                features.extend(extra.iter().cloned());
            }
            if !no_default_features {
                features.push("default".to_string());
            }
            (pkg_id.clone(), features)
        })
        .collect();

    let resolution = feature_resolve::resolve_features(&feature_packages, &root_packages);

    // Apply resolved features back to crates
    for (pkg_id, features) in &resolution.features {
        if let Some(info) = crates.get_mut(pkg_id) {
            info.resolved_default_features = features.iter().cloned().collect();
        }
    }

    // Drop inactive optional deps — the lockfile lists all of them for
    // version pinning, but buildRustCrate expects only active edges.
    //
    // KNOWN LIMITATION: resolver=2 splits feature sets by host/target
    // (FeaturesFor); we unify them (same as `cargo metadata`'s `.resolve`).
    // Conservative superset, so builds succeed; cost is occasional feature
    // over-enabling on build-dep instances. buildRustCrate can't express
    // duplicated nodes today.
    for (pkg_id, info) in crates.iter_mut() {
        let keep = |dep: &DepInfo| {
            !dep.optional
                || resolution
                    .active_optional_deps
                    .contains(&(pkg_id.clone(), dep.local_name().to_string()))
        };
        info.dependencies.retain(&keep);
        info.build_dependencies.retain(&keep);
        info.dev_dependencies.retain(&keep);
    }

    // Determine root
    let root = workspace
        .root_package
        .as_ref()
        .and_then(|p| workspace_members.get(&p.name).cloned());

    Ok(WorkspaceResult {
        api_level: crate::resolve::API_LEVEL,
        root,
        workspace_root: workspace_root.to_string_lossy().to_string(),
        workspace_members,
        crates,
    })
}

/// Compute short package IDs: "name" if unique in the lockfile, else
/// "name version". Shared between the main loop and dep resolution.
struct ShortId {
    name_counts: HashMap<String, usize>,
}

impl ShortId {
    fn new(packages: &[LockPackage]) -> Self {
        let mut name_counts: HashMap<String, usize> = HashMap::new();
        for pkg in packages {
            *name_counts.entry(pkg.name.clone()).or_default() += 1;
        }
        Self { name_counts }
    }

    fn get(&self, name: &str, version: &str) -> String {
        if self.name_counts.get(name).copied().unwrap_or(0) <= 1 {
            name.to_string()
        } else {
            format!("{name} {version}")
        }
    }
}

/// Parse Cargo.lock into structured package entries.
fn parse_lock_packages(cargo_lock: &str) -> Result<Vec<LockPackage>, String> {
    #[derive(serde::Deserialize)]
    struct Lock {
        /// An old spelling of one more package, which cargo still reads.
        root: Option<serde::de::IgnoredAny>,
        package: Vec<LockPackage>,
    }
    let lock: Lock = parse_toml(cargo_lock, "Cargo.lock")?;
    if lock.root.is_some() {
        return Err("Cargo.lock's [root] is not supported. Write it as [[package]].".into());
    }
    Ok(lock.package)
}

/// The local package that `pkg` is, if any, and whether it is a listed member.
fn local_package<'a>(
    workspace: &'a WorkspaceManifest,
    pkg: &LockPackage,
    lock_packages: &[LockPackage],
) -> Result<Option<(&'a WorkspaceMember, bool)>, String> {
    if pkg.source.is_some() {
        return Ok(None);
    }
    let mut locked = (lock_packages.iter()).filter(|p| p.source.is_none() && p.name == pkg.name);
    let only_one_locked = (locked.next(), locked.next()).1.is_none();
    workspace.find_local(&pkg.name, &pkg.version, only_one_locked)
}

/// Resolve dependencies for a workspace member (or git-sourced crate whose
/// manifest we parsed ourselves) using the lockfile. `workspace` is given for a
/// listed member, whose `path` dependencies are then checked. Another package's
/// may be unused, or inherited from a workspace that is not worked out here.
fn resolve_member_deps(
    member: &WorkspaceMember,
    workspace: Option<&WorkspaceManifest>,
    lock_dep_refs: &[String],
    lock_packages: &[LockPackage],
    short_id: &ShortId,
    target: &TargetDescription,
    with_dev_dependencies: bool,
) -> Result<DepLists, String> {
    let resolve_dep_list = |manifest_deps: &[ManifestDep]| -> Result<Vec<DepInfo>, String> {
        manifest_deps
            .iter()
            .filter(|dep| {
                // Filter by platform
                if let Some(ref target_str) = dep.target {
                    if let Ok(platform) = cargo_platform::Platform::from_str(target_str) {
                        return matches_target(&platform, target);
                    }
                }
                true
            })
            .filter_map(|dep| -> Option<Result<DepInfo, String>> {
                // Find the resolved version in the lockfile. Same
                // disambiguation need as the index path: a workspace
                // manifest can depend on two majors of one package
                // under different renames.
                let pkg_name = dep.package.as_deref().unwrap_or(&dep.name);
                let req = dep
                    .version_req
                    .as_deref()
                    .and_then(|r| semver::VersionReq::parse(r).ok())
                    .unwrap_or(semver::VersionReq::STAR);
                let resolved = match find_lock_dep_by_name_and_req(
                    pkg_name,
                    &req,
                    lock_dep_refs,
                    lock_packages,
                ) {
                    Ok(resolved) => resolved?,
                    Err(e) => {
                        return Some(Err(format!(
                            "{} {}, dependency \"{}\": {e}",
                            member.name, member.version, dep.name
                        )))
                    }
                };
                if let (Some(workspace), Some(path)) = (workspace, &dep.path) {
                    let is_there = match local_package(workspace, resolved, lock_packages) {
                        // A path that leaves the workspace and comes back to a member by
                        // the name of its directory leads nowhere in the store's copy.
                        Ok(Some((_, true))) if !member.dir_at(path).exists() => true,
                        Ok(Some((found, _))) => member.path_leads_to(path, found),
                        // A local package that was not found is its own entry's error.
                        Ok(None) => resolved.source.is_none(),
                        Err(e) => return Some(Err(e)),
                    };
                    if !is_there {
                        return Some(Err(format!(
                            "{} {}, dependency \"{}\": Cargo.lock's {} {} is not the package at \
                             the path {path}. Correct the manifest, or let cargo rewrite \
                             Cargo.lock.",
                            member.name, member.version, dep.name, resolved.name, resolved.version
                        )));
                    }
                }
                let sid = short_id.get(&resolved.name, &resolved.version);

                // Raw dep key; consumers normalize for --extern themselves.
                let rename = if dep.name != pkg_name {
                    Some(dep.name.clone())
                } else {
                    None
                };

                Some(Ok(DepInfo {
                    name: pkg_name.to_string(),
                    package_id: sid,
                    rename,
                    uses_default_features: dep.default_features,
                    features: dep.features.clone(),
                    optional: dep.optional,
                }))
            })
            .collect()
    };

    let deps = resolve_dep_list(&member.dependencies)?;
    let build_deps = resolve_dep_list(&member.build_dependencies)?;
    let dev_deps = if with_dev_dependencies {
        resolve_dep_list(&member.dev_dependencies)?
    } else {
        Vec::new()
    };

    Ok((deps, build_deps, dev_deps))
}

/// Resolve dependencies for an external crate using the registry index.
fn resolve_index_deps(
    index_version: &tame_index::IndexVersion,
    lock_packages: &[LockPackage],
    short_id: &ShortId,
    lock_dep_refs: &[String],
    target: &TargetDescription,
) -> Result<(Vec<DepInfo>, Vec<DepInfo>), String> {
    let mut deps = Vec::new();
    let mut build_deps = Vec::new();

    for index_dep in index_version.dependencies() {
        // Skip dev dependencies for external crates
        if index_dep.kind == Some(tame_index::krate::DependencyKind::Dev) {
            continue;
        }

        // Filter by platform
        if let Some(ref target_str) = index_dep.target {
            if let Ok(platform) = cargo_platform::Platform::from_str(target_str.as_str()) {
                if !matches_target(&platform, target) {
                    continue;
                }
            }
        }

        // The actual package name on the registry
        let pkg_name = index_dep.crate_name();
        #[allow(clippy::needless_borrow)]
        let pkg_name: &str = &pkg_name;

        // Find the resolved version in the lockfile. Must check the
        // semver requirement, not just the name: aws-smithy-types has
        // two renamed deps on the same package at different majors
        // (http-body-0-4 → http-body@^0.4, http-body-1-0 → http-body@^1).
        // Name-only matching returns the first of the two lockfile
        // entries for both, collapsing them to one version.
        //
        // Not `version_requirement()`, which panics on a malformed one.
        let req = semver::VersionReq::parse(&index_dep.req).map_err(|e| {
            format!(
                "dependency \"{}\": the index's requirement {:?} is not valid semver: {e}",
                index_dep.name, index_dep.req
            )
        })?;
        let resolved = find_lock_dep_by_name_and_req(pkg_name, &req, lock_dep_refs, lock_packages)
            .map_err(|e| format!("dependency \"{}\": {e}", index_dep.name))?;
        let Some(resolved) = resolved else {
            continue;
        };

        let sid = short_id.get(&resolved.name, &resolved.version);

        // Raw dep key (dashes preserved). Feature rules in Cargo.toml use
        // this form (`pki-types/std`, `dep:http-body-1-0`). Consumers
        // that need a rustc identifier normalize themselves — resolve.rs:508
        // and build-rust-crate/default.nix:49 both apply `-` → `_`.
        let rename = if index_dep.name.as_str() != pkg_name {
            Some(index_dep.name.to_string())
        } else {
            None
        };

        let dep_info = DepInfo {
            name: pkg_name.to_string(),
            package_id: sid,
            rename,
            uses_default_features: index_dep.default_features,
            features: index_dep.features().iter().map(|s| s.to_string()).collect(),
            optional: index_dep.is_optional(),
        };

        if index_dep.kind == Some(tame_index::krate::DependencyKind::Build) {
            build_deps.push(dep_info);
        } else {
            deps.push(dep_info);
        }
    }

    deps.sort_by(|a, b| a.package_id.cmp(&b.package_id));
    build_deps.sort_by(|a, b| a.package_id.cmp(&b.package_id));

    Ok((deps, build_deps))
}

/// Find a package in the lockfile by name AND semver requirement.
///
/// Name alone is ambiguous when a crate depends on multiple majors of one
/// package under different renames; only the req disambiguates.
///
/// Where the req admits packages from several sources (two forks, a fork and
/// the registry's own, two local directories), nothing here says which is
/// meant: the source that the manifest declares is not compared, since that
/// takes cargo's rules for `[patch]` and URLs. So that is an error.
fn find_lock_dep_by_name_and_req<'a>(
    name: &str,
    req: &semver::VersionReq,
    dep_refs: &[String],
    all_packages: &'a [LockPackage],
) -> Result<Option<&'a LockPackage>, String> {
    // A parseable version that doesn't satisfy `req` must NOT fall back to a
    // name match: it means cargo dropped this edge entirely (see test
    // `find_lock_dep_rejects_unsatisfiable_req` for the hyper-0-14 case).
    // Fallback is only for unparseable versions.
    let mut unparseable_fallback = None;
    let mut found: Option<&LockPackage> = None;
    for dep_ref in dep_refs {
        // Cargo.lock dep refs are `"name"`, `"name version"`, or
        // `"name version (source)"` — every entry in v1 lockfiles, only
        // ambiguous entries in v2+. The source suffix must not poison
        // the version comparison; use it as a tiebreaker when present.
        let mut parts = dep_ref.splitn(3, ' ');
        if parts.next() != Some(name) {
            continue;
        }
        let version = parts.next();
        let source = parts.next().map(|s| {
            let inner = s.strip_prefix('(').and_then(|s| s.strip_suffix(')'));
            without_commit(inner.unwrap_or(s))
        });
        let mut fits = all_packages.iter().filter(|p| {
            p.name == name
                && version.is_none_or(|v| p.version == v)
                && source.is_none_or(|s| p.source.as_deref().map(without_commit) == Some(s))
        });
        // Cargo ignores some such references, and follows those that only spell
        // the source's URL differently. A current lockfile has neither kind.
        let (Some(pkg), None) = (fits.next(), fits.next()) else {
            return Err(format!(
                "a reference to {name} in Cargo.lock does not fit exactly one package. \
                 Correct that line."
            ));
        };

        let Ok(v) = semver::Version::parse(&pkg.version) else {
            unparseable_fallback.get_or_insert(pkg);
            continue;
        };
        // semver::VersionReq won't match a pre-release unless the req names
        // one, but cargo locks to them (tokio 1.49.0+vendor.1 vs ^1.49).
        let stripped = semver::Version::new(v.major, v.minor, v.patch);
        if req.matches(&v) || req.matches(&stripped) {
            match found {
                None => found = Some(pkg),
                Some(first) if std::ptr::eq(first, pkg) => {}
                // From one registry or repository: the first listed, unless that
                // is in range only with its pre-release stripped.
                Some(first) if first.source.is_some() && first.source == pkg.source => {
                    if req.matches(&v) && !first.version.parse().is_ok_and(|v| req.matches(&v)) {
                        found = Some(pkg);
                    }
                }
                Some(first) => {
                    return Err(format!(
                        "{name} {} and {name} {} both satisfy the requirement \"{req}\" and come \
                         from different places. Cargo.lock does not say which of them this \
                         dependency means, and a guess could build the wrong one. If the \
                         manifest is yours, give the dependency a `version` that only one of \
                         them satisfies. Otherwise pass `metadata` (README, \"Explicit \
                         metadata\"), which records cargo's choice.",
                        first.version, pkg.version
                    ));
                }
            }
        }
    }
    Ok(found.or(unparseable_fallback))
}

/// A source as a reference spells it: a git source has no `#<commit>` there.
fn without_commit(source: &str) -> &str {
    match source.split_once('#') {
        Some((url, _)) if url.starts_with("git+") => url,
        _ => source,
    }
}

/// Determine the source info for a lockfile package.
fn resolve_pkg_source(pkg: &LockPackage) -> Option<SourceInfo> {
    let src = pkg.source.as_deref()?;
    if src == registry::CRATES_IO_GIT {
        Some(SourceInfo::CratesIo)
    } else if let Some(rest) = src.strip_prefix("git+") {
        let (url, rev) = rest.rsplit_once('#')?;
        let clean_url = url.split('?').next().unwrap_or(url);
        Some(SourceInfo::Git {
            url: clean_url.to_string(),
            rev: rev.to_string(),
            sub_path: None,
        })
    } else if src.starts_with("sparse+") || src.starts_with("registry+") {
        Some(SourceInfo::Registry {
            index: src.to_string(),
        })
    } else {
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_lock_packages_basic() {
        let lock = r#"
version = 4

[[package]]
name = "serde"
version = "1.0.210"
source = "registry+https://github.com/rust-lang/crates.io-index"
checksum = "c8e3592472072e6e22e0a54d5904d9febf8508f65fb8552499a1abc7d1078c3a"
dependencies = [
 "serde_derive",
]

[[package]]
name = "serde_derive"
version = "1.0.210"
source = "registry+https://github.com/rust-lang/crates.io-index"
checksum = "abcd1234"
dependencies = [
 "proc-macro2",
 "quote",
 "syn",
]

[[package]]
name = "my-crate"
version = "0.1.0"
dependencies = [
 "serde",
]
"#;
        let pkgs = parse_lock_packages(lock).unwrap();
        assert_eq!(pkgs.len(), 3);
        assert_eq!(pkgs[0].name, "serde");
        assert_eq!(pkgs[0].dependencies, vec!["serde_derive"]);
        assert!(pkgs[2].source.is_none()); // local crate
    }

    #[test]
    fn resolve_pkg_source_crates_io() {
        let pkg = LockPackage {
            name: "serde".into(),
            version: "1.0.210".into(),
            source: Some("registry+https://github.com/rust-lang/crates.io-index".into()),
            checksum: None,
            dependencies: vec![],
        };
        assert_eq!(resolve_pkg_source(&pkg), Some(SourceInfo::CratesIo));
    }

    #[test]
    fn resolve_pkg_source_git() {
        let pkg = LockPackage {
            name: "foo".into(),
            version: "0.1.0".into(),
            source: Some("git+https://github.com/user/foo.git?branch=main#abc123".into()),
            checksum: None,
            dependencies: vec![],
        };
        assert_eq!(
            resolve_pkg_source(&pkg),
            Some(SourceInfo::Git {
                url: "https://github.com/user/foo.git".into(),
                rev: "abc123".into(),
                sub_path: None,
            })
        );
    }

    #[test]
    fn a_url_that_contains_crates_ios_address_is_not_crates_io() {
        for source in [
            "sparse+https://proxy.example/github.com/rust-lang/crates.io-index/",
            "git+https://git.example/github.com/rust-lang/crates.io-index#abc123",
        ] {
            let pkg = LockPackage {
                name: "foo".into(),
                version: "0.1.0".into(),
                source: Some(source.into()),
                checksum: None,
                dependencies: vec![],
            };
            assert_ne!(resolve_pkg_source(&pkg).unwrap(), SourceInfo::CratesIo);
        }
    }

    /// Two renamed deps on the same package at different majors must each
    /// resolve to their own lockfile entry. aws-smithy-types does this:
    ///   http-body-0-4 = { package = "http-body", version = "^0.4.5" }
    ///   http-body-1-0 = { package = "http-body", version = "^1" }
    /// Name-only lookup collapsed both to whichever appeared first in the
    /// lockfile's dep list.
    #[test]
    fn find_lock_dep_disambiguates_by_version_req() {
        let packages = vec![
            LockPackage {
                name: "http-body".into(),
                version: "0.4.6".into(),
                source: None,
                checksum: None,
                dependencies: vec![],
            },
            LockPackage {
                name: "http-body".into(),
                version: "1.0.1".into(),
                source: None,
                checksum: None,
                dependencies: vec![],
            },
        ];
        let dep_refs = vec!["http-body 0.4.6".to_string(), "http-body 1.0.1".to_string()];

        let r04 = semver::VersionReq::parse("^0.4.5").unwrap();
        let r1 = semver::VersionReq::parse("^1").unwrap();

        let got04 = find_lock_dep_by_name_and_req("http-body", &r04, &dep_refs, &packages)
            .unwrap()
            .unwrap();
        let got1 = find_lock_dep_by_name_and_req("http-body", &r1, &dep_refs, &packages)
            .unwrap()
            .unwrap();

        assert_eq!(got04.version, "0.4.6");
        assert_eq!(got1.version, "1.0.1");
    }

    /// Pre-release versions in the lockfile must match their req.
    /// semver::VersionReq rejects pre-releases unless the req names one,
    /// but cargo locks to them freely. We strip pre/build for the check.
    #[test]
    fn find_lock_dep_matches_prerelease() {
        let packages = vec![LockPackage {
            name: "tokio".into(),
            version: "1.49.0+vendor.1".into(),
            source: None,
            checksum: None,
            dependencies: vec![],
        }];
        let dep_refs = vec!["tokio 1.49.0+vendor.1".to_string()];
        let req = semver::VersionReq::parse("^1.49").unwrap();

        let got = find_lock_dep_by_name_and_req("tokio", &req, &dep_refs, &packages).unwrap();
        assert_eq!(got.unwrap().version, "1.49.0+vendor.1");
    }

    /// `"name version (source)"` dep refs (every entry in v1 lockfiles)
    /// must not break the name+version comparison.
    #[test]
    fn find_lock_dep_strips_source_suffix() {
        let packages = vec![LockPackage {
            name: "serde".into(),
            version: "1.0.210".into(),
            source: Some("registry+https://github.com/rust-lang/crates.io-index".into()),
            checksum: None,
            dependencies: vec![],
        }];
        let dep_refs = vec![
            "serde 1.0.210 (registry+https://github.com/rust-lang/crates.io-index)".to_string(),
        ];
        let req = semver::VersionReq::parse("^1").unwrap();
        let got = find_lock_dep_by_name_and_req("serde", &req, &dep_refs, &packages).unwrap();
        assert_eq!(got.map(|p| p.version.as_str()), Some("1.0.210"));
    }

    #[test]
    fn a_reference_must_fit_exactly_one_package() {
        let lock = "[[package]]\nname = 'foo'\nversion = '1.0.0'\nsource = 'git+https://x#a'\n\
                    [[package]]\nname = 'foo'\nversion = '2.0.0'\nsource = 'git+https://x#a'\n";
        let packages = parse_lock_packages(lock).unwrap();
        for (reference, expected) in [
            ("foo", None),
            ("foo 1.0.0", Some("1.0.0")),
            ("foo 1.0.0 (git+https://x)", Some("1.0.0")),
            ("foo 1.0.0 (git+https://x#a)", Some("1.0.0")),
            ("foo 1.0.0 (git+https://x))", None),
            ("foo 1.0.0 (git+https://x/.)", None),
        ] {
            let refs = [reference.to_string()];
            let got =
                find_lock_dep_by_name_and_req("foo", &semver::VersionReq::STAR, &refs, &packages);
            let got = got.ok().map(|p| p.unwrap().version.as_str());
            assert_eq!(got, expected, "{reference}");
        }

        let err = parse_lock_packages(&lock.replacen("[[package]]", "[root]", 1)).unwrap_err();
        assert!(err.contains("[root]"), "{err}");
    }

    #[test]
    fn a_release_in_range_comes_before_a_pre_release_out_of_range() {
        let packages = parse_lock_packages(
            "[[package]]\nname = 'foo'\nversion = '1.0.0-rc'\nsource = 'git+https://x#a'\n\
             [[package]]\nname = 'foo'\nversion = '2.0.0'\nsource = 'git+https://x#a'\n",
        )
        .unwrap();
        let refs = ["foo 1.0.0-rc".to_string(), "foo 2.0.0".to_string()];
        for (req, expected) in [(">=1", "2.0.0"), ("=1.0.0-rc", "1.0.0-rc")] {
            let req = semver::VersionReq::parse(req).unwrap();
            let got = find_lock_dep_by_name_and_req("foo", &req, &refs, &packages);
            assert_eq!(got.unwrap().unwrap().version, expected);
        }
    }

    /// An index dep whose version req doesn't match any lockfile entry
    /// must return None — cargo dropped that edge. aws-smithy-http-client
    /// has both `hyper` (^1.6) and `hyper-0-14 = {package="hyper", ^0.14}`.
    /// When only hyper@1.8.1 is in the lockfile (0.14 never activated),
    /// the ^0.14 lookup must fail so we don't emit a spurious DepInfo with
    /// rename="hyper-0-14" → `--extern hyper_0_14=.../libhyper.rlib`
    /// (which shadows the `--extern hyper=` the code actually imports).
    #[test]
    fn find_lock_dep_rejects_unsatisfiable_req() {
        let packages = vec![LockPackage {
            name: "hyper".into(),
            version: "1.8.1".into(),
            source: None,
            checksum: None,
            dependencies: vec![],
        }];
        // Bare name — only one hyper in lockfile, so no version suffix
        let dep_refs = vec!["hyper".to_string()];

        // The legacy renamed dep — must NOT match 1.8.1
        let r014 = semver::VersionReq::parse("^0.14.26").unwrap();
        assert!(
            find_lock_dep_by_name_and_req("hyper", &r014, &dep_refs, &packages)
                .unwrap()
                .is_none(),
            "^0.14 must not fall back to hyper@1.8.1"
        );

        // The current dep — matches
        let r1 = semver::VersionReq::parse("^1.6.0").unwrap();
        assert_eq!(
            find_lock_dep_by_name_and_req("hyper", &r1, &dep_refs, &packages)
                .unwrap()
                .unwrap()
                .version,
            "1.8.1"
        );
    }

    /// Two packages of one name, both in range: among packages of one source
    /// the first listed is taken; between sources nothing is.
    #[test]
    fn find_lock_dep_refuses_a_choice_between_sources() {
        let forked = |version: &str, source: Option<&str>| LockPackage {
            name: "forked".into(),
            version: version.into(),
            source: source.map(Into::into),
            checksum: None,
            dependencies: vec![],
        };
        let crates_io = Some("registry+https://github.com/rust-lang/crates.io-index");
        let dep_refs = vec!["forked 1.0.0".to_string(), "forked 1.1.0".to_string()];
        let find = |req: &str, packages: &[LockPackage]| {
            let req = semver::VersionReq::parse(req).unwrap();
            find_lock_dep_by_name_and_req("forked", &req, &dep_refs, packages)
                .map(|found| found.map(|p| p.version.clone()))
        };

        let two_forks = [
            forked("1.0.0", Some("git+https://git.example/mac/forked#aaaa")),
            forked("1.1.0", Some("git+https://git.example/linux/forked#bbbb")),
        ];
        for req in [">=1.0, <2.0", "*"] {
            let err = find(req, &two_forks).unwrap_err();
            assert!(
                err.starts_with("forked 1.0.0 and forked 1.1.0 both satisfy"),
                "{err}"
            );
            assert!(!err.contains("git.example"), "{err}");
        }
        // Only one of them in range: no choice to make.
        assert_eq!(find("~1.1", &two_forks), Ok(Some("1.1.0".into())));
        assert_eq!(find("=1.0.0", &two_forks), Ok(Some("1.0.0".into())));

        assert!(find("1", &[forked("1.0.0", None), forked("1.1.0", crates_io)]).is_err());
        assert!(find("1", &[forked("1.0.0", None), forked("1.1.0", None)]).is_err());
        // One package that is listed twice is no choice.
        assert_eq!(
            find_lock_dep_by_name_and_req(
                "forked",
                &semver::VersionReq::STAR,
                &["forked 1.0.0".to_string(), "forked 1.0.0".to_string()],
                &[forked("1.0.0", None), forked("1.1.0", None)],
            )
            .map(|found| found.map(|p| p.version.as_str())),
            Ok(Some("1.0.0"))
        );
        assert_eq!(
            find(
                "1",
                &[forked("1.0.0", crates_io), forked("1.1.0", crates_io)]
            ),
            Ok(Some("1.0.0".into()))
        );
    }

    /// `edition.workspace = true` and `version.workspace = true` inherit
    /// from [workspace.package]. Real case: a workspace root sets
    /// edition = "2024", members inherit it and use 2024-only
    /// syntax (let chains). Without inheritance we fall
    /// through to "2021" and hit "let chains are only allowed in Rust
    /// End-to-end: a `git+` lockfile entry resolves its dependency edges,
    /// feature table, links and `sub_path` from a pre-fetched checkout.
    /// Models the gitoxide shape: one repo, virtual workspace, many member
    /// crates depending on each other via `workspace = true`.
    #[test]
    fn git_source_resolves_from_checkout() {
        let tmp = tempfile::tempdir().unwrap();

        // --- fake git checkout (as if builtins.fetchGit produced it) ---
        let checkout = tmp.path().join("checkout");
        std::fs::create_dir_all(checkout.join("crates/foo/src")).unwrap();
        std::fs::create_dir_all(checkout.join("crates/bar/src")).unwrap();
        std::fs::write(
            checkout.join("Cargo.toml"),
            r#"
[workspace]
members = ["crates/*"]
[workspace.dependencies]
bar = { path = "crates/bar", version = "0.1.0" }
"#,
        )
        .unwrap();
        std::fs::write(
            checkout.join("crates/foo/Cargo.toml"),
            r#"
[package]
name = "foo"
version = "0.1.0"
links = "foo_sys"
[dependencies]
bar = { workspace = true }
[features]
default = ["a"]
a = []
"#,
        )
        .unwrap();
        // bar is a proc-macro with a build script and non-default edition,
        // exercising eval-time manifest field forwarding (asserted below).
        std::fs::write(
            checkout.join("crates/bar/Cargo.toml"),
            r#"
[package]
name = "bar"
version = "0.1.0"
edition = "2018"
build = "build.rs"
[lib]
proc-macro = true
"#,
        )
        .unwrap();

        // --- consuming workspace ---
        let ws = tmp.path().join("ws");
        std::fs::create_dir_all(ws.join("src")).unwrap();
        std::fs::write(
            ws.join("Cargo.toml"),
            r#"
[package]
name = "consumer"
version = "0.1.0"
edition = "2021"
[dependencies]
foo = { git = "https://example.com/repo" }
"#,
        )
        .unwrap();

        let cargo_lock = r#"
version = 4
[[package]]
name = "consumer"
version = "0.1.0"
dependencies = ["foo"]
[[package]]
name = "foo"
version = "0.1.0"
source = "git+https://example.com/repo?branch=main#abc123"
dependencies = ["bar"]
[[package]]
name = "bar"
version = "0.1.0"
source = "git+https://example.com/repo?branch=main#abc123"
"#;

        let mut git_sources = HashMap::new();
        git_sources.insert(
            "https://example.com/repo#abc123".to_string(),
            checkout.clone(),
        );

        let target = TargetDescription {
            name: "x86_64-unknown-linux-gnu".into(),
            os: "linux".into(),
            arch: "x86_64".into(),
            vendor: "unknown".into(),
            env: "gnu".into(),
            abi: "".into(),
            family: vec!["unix".into()],
            pointer_width: "64".into(),
            endian: "little".into(),
            unix: true,
            windows: false,
            extra_cfgs: vec![],
        };

        let result = resolve_from_lockfile(
            &ws,
            cargo_lock,
            tmp.path(), // cargo_home — unused, no registry crates
            "sparse+https://index.crates.io/",
            &Default::default(),
            &target,
            &[],
            false,
            &git_sources,
            false,
        )
        .unwrap();

        let foo = &result.crates["foo"];
        // Dependency edge foo → bar came from the checkout's Cargo.toml,
        // resolved via [workspace.dependencies].
        assert_eq!(foo.dependencies.len(), 1, "foo → bar edge");
        assert_eq!(foo.dependencies[0].package_id, "bar");
        assert_eq!(foo.links.as_deref(), Some("foo_sys"));
        assert!(foo.features.contains_key("default"));
        match &foo.source {
            Some(SourceInfo::Git { url, rev, sub_path }) => {
                assert_eq!(url, "https://example.com/repo");
                assert_eq!(rev, "abc123");
                assert_eq!(sub_path.as_deref(), Some("crates/foo"));
            }
            other => panic!("expected Git source, got {other:?}"),
        }

        let bar = &result.crates["bar"];
        match &bar.source {
            Some(SourceInfo::Git { sub_path, .. }) => {
                assert_eq!(sub_path.as_deref(), Some("crates/bar"))
            }
            other => panic!("expected Git source, got {other:?}"),
        }
        // Manifest fields parsed from the git checkout must reach CrateInfo:
        // procMacro especially is consumed at eval time by lib/default.nix to
        // route proc-macro deps to the build platform under cross-compile.
        assert!(
            bar.proc_macro,
            "bar's [lib] proc-macro=true must be forwarded"
        );
        assert_eq!(bar.edition, "2018", "bar's edition must be forwarded");
        assert_eq!(
            bar.build.as_deref(),
            Some("build.rs"),
            "bar's build script must be forwarded"
        );

        // Feature resolution propagated through the git crate: consumer
        // pulls foo's default → "a".
        assert!(foo.resolved_default_features.contains(&"a".to_string()));
    }

    /// Dev-dependencies of workspace members participate in feature
    /// resolution. ripgrep's only edge to serde_derive is a dev-dep; if we
    /// skip dev-deps when seeding the feature resolver, serde_derive (and
    /// transitively syn/proc-macro2/quote) end up with `resolvedFeatures =
    /// []` and fail to compile with hundreds of E0432/E0433. The dev-dep
    /// itself is also dropped from the .buildTests drv because optional-dep
    /// pruning sees it as unreached.
    #[test]
    fn dev_deps_participate_in_feature_resolution() {
        let tmp = tempfile::tempdir().unwrap();
        let ws = tmp.path();
        std::fs::create_dir_all(ws.join("src")).unwrap();
        std::fs::create_dir_all(ws.join("devonly/src")).unwrap();
        std::fs::write(
            ws.join("Cargo.toml"),
            r#"
[workspace]
members = ["devonly"]
[package]
name = "root"
version = "0.1.0"
edition = "2021"
[dev-dependencies]
devonly = { path = "devonly", features = ["extra"] }
"#,
        )
        .unwrap();
        std::fs::write(
            ws.join("devonly/Cargo.toml"),
            r#"
[package]
name = "devonly"
version = "0.1.0"
[features]
default = ["a"]
a = []
extra = []
"#,
        )
        .unwrap();

        let cargo_lock = r#"
version = 4
[[package]]
name = "root"
version = "0.1.0"
dependencies = ["devonly"]
[[package]]
name = "devonly"
version = "0.1.0"
"#;

        let target = TargetDescription {
            name: "x86_64-unknown-linux-gnu".into(),
            os: "linux".into(),
            arch: "x86_64".into(),
            vendor: "unknown".into(),
            env: "gnu".into(),
            abi: "".into(),
            family: vec!["unix".into()],
            pointer_width: "64".into(),
            endian: "little".into(),
            unix: true,
            windows: false,
            extra_cfgs: vec![],
        };

        let result = resolve_from_lockfile(
            ws,
            cargo_lock,
            tmp.path(),
            "sparse+https://index.crates.io/",
            &Default::default(),
            &target,
            &[],
            false,
            &HashMap::new(),
            false,
        )
        .unwrap();

        let root = &result.crates["root"];
        assert_eq!(
            root.dev_dependencies.len(),
            1,
            "root → devonly dev-dep edge"
        );
        assert_eq!(root.dev_dependencies[0].package_id, "devonly");

        // Reached via dev-dep edge: root requested features=["extra"] plus
        // default-features=true → default → a. devonly is a workspace
        // member too so it's also seeded with ["default"], but "extra"
        // can ONLY arrive via root's dev-dep edge.
        let devonly = &result.crates["devonly"];
        for f in ["default", "a", "extra"] {
            assert!(
                devonly.resolved_default_features.contains(&f.to_string()),
                "devonly missing feature {f}: {:?}",
                devonly.resolved_default_features
            );
        }
    }

    fn linux_target() -> TargetDescription {
        TargetDescription {
            name: "x86_64-unknown-linux-gnu".into(),
            os: "linux".into(),
            arch: "x86_64".into(),
            vendor: "unknown".into(),
            env: "gnu".into(),
            abi: "".into(),
            family: vec!["unix".into()],
            pointer_width: "64".into(),
            endian: "little".into(),
            unix: true,
            windows: false,
            extra_cfgs: vec![],
        }
    }

    /// Against a fake index: an entry is fetched once even if it can't be
    /// cached, and a failed lookup doesn't show the login in the index URL.
    #[test]
    fn lookups_in_a_fake_index() {
        use std::io::{Read, Write};

        // A sparse index that knows `leaf 1.0.0` and nothing else.
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let requests = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let served = requests.clone();
        std::thread::spawn(move || {
            let line = format!(
                r#"{{"name":"leaf","vers":"1.0.0","deps":[],"cksum":"{}","features":{{}},"yanked":false}}"#,
                "0".repeat(64)
            );
            for stream in listener.incoming() {
                let mut stream = stream.unwrap();
                served.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                let _ = stream.read(&mut [0u8; 4096]);
                let _ = write!(
                    stream,
                    "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{line}",
                    line.len()
                );
            }
        });

        let tmp = tempfile::tempdir().unwrap();
        let ws = tmp.path().join("ws");
        std::fs::create_dir_all(ws.join("src")).unwrap();
        std::fs::write(ws.join("src/lib.rs"), "").unwrap();
        std::fs::write(
            ws.join("Cargo.toml"),
            "[package]\nname = \"root\"\nversion = \"0.1.0\"\nedition = \"2021\"\n\n\
             [dependencies]\nleaf = \"*\"\n",
        )
        .unwrap();
        let cargo_lock = r#"
version = 4

[[package]]
name = "leaf"
version = "9.9.9"
source = "registry+https://github.com/rust-lang/crates.io-index"

[[package]]
name = "root"
version = "0.1.0"
dependencies = ["leaf"]
"#;

        let cargo_home = tmp.path().join("cargo-home");
        std::fs::create_dir_all(&cargo_home).unwrap();
        std::fs::create_dir_all(tmp.path().join("elsewhere")).unwrap();
        std::os::unix::fs::symlink("../elsewhere", cargo_home.join("registry")).unwrap();
        let resolve = |cargo_lock: &str| {
            resolve_from_lockfile(
                &ws,
                cargo_lock,
                &cargo_home,
                &format!("sparse+http://bob:s3cret@127.0.0.1:{port}/"),
                &Default::default(),
                &linux_target(),
                &[],
                false,
                &HashMap::new(),
                false,
            )
        };

        resolve(&cargo_lock.replace("9.9.9", "1.0.0")).unwrap();
        assert_eq!(requests.load(std::sync::atomic::Ordering::SeqCst), 1);

        let err = resolve(cargo_lock).unwrap_err();
        let index = format!("sparse+http://***@127.0.0.1:{port}/");
        assert_eq!(
            err,
            format!(
                "failed to look up leaf 9.9.9 in index '{index}': \
                 version 9.9.9 of leaf not found in index '{index}' (after re-fetch)"
            )
        );
    }

    /// Write `files` (path, contents) below a fresh directory and resolve the
    /// workspace there against `cargo_lock`. For packages that need no registry.
    fn resolve_files(files: &[(&str, &str)], cargo_lock: &str) -> Result<WorkspaceResult, String> {
        resolve_dir(write_files(files).path(), cargo_lock)
    }

    fn write_files(files: &[(&str, &str)]) -> tempfile::TempDir {
        let tmp = tempfile::tempdir().unwrap();
        for (path, contents) in files {
            let path = tmp.path().join(path);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(path, contents).unwrap();
        }
        tmp
    }

    fn resolve_dir(dir: &Path, cargo_lock: &str) -> Result<WorkspaceResult, String> {
        resolve_from_lockfile(
            dir,
            cargo_lock,
            dir,
            "sparse+https://index.crates.io/",
            &Default::default(),
            &linux_target(),
            &[],
            false,
            &HashMap::new(),
            false,
        )
    }

    fn local_dir(result: &WorkspaceResult, id: &str) -> String {
        match &result.crates[id].source {
            Some(SourceInfo::Local { path }) => path.clone(),
            other => panic!("{id}: {other:?}"),
        }
    }

    #[test]
    fn a_path_dependency_is_not_taken_through_a_link_to_it() {
        let package = |name: &str, rest: &str| {
            format!("[package]\nname = '{name}'\nversion = '1.0.0'\n{rest}")
        };
        let tmp = write_files(&[
            (
                "Cargo.toml",
                &package("app", "[dependencies]\nmid.path = 'mid'\nz.path = 'z'"),
            ),
            ("mid/Cargo.toml", &package("mid", "")),
            (
                "z/Cargo.toml",
                &package("z", "[dev-dependencies]\nmid.path = 'link'"),
            ),
        ]);
        std::os::unix::fs::symlink("../mid", tmp.path().join("z/link")).unwrap();
        let lock = "[[package]]\nname = 'app'\nversion = '1.0.0'\ndependencies = ['mid', 'z']\n\
                    [[package]]\nname = 'mid'\nversion = '1.0.0'\n\
                    [[package]]\nname = 'z'\nversion = '1.0.0'\n";

        let err = resolve_dir(tmp.path(), lock).unwrap_err();
        assert!(err.contains("is not the package at the path mid"), "{err}");
    }

    #[test]
    fn a_path_to_a_member_can_leave_the_workspace_and_come_back() {
        let files = [
            (
                "Cargo.toml",
                "[package]\nname = 'app'\nversion = '1.0.0'\n[workspace]\nmembers = ['util']\n\
                 [dependencies]\nutil.path = '../name-outside-the-store/util'\n",
            ),
            (
                "util/Cargo.toml",
                "[package]\nname = 'util'\nversion = '1.0.0'\n",
            ),
        ];
        let lock = "[[package]]\nname = 'app'\nversion = '1.0.0'\ndependencies = ['util']\n\
                    [[package]]\nname = 'util'\nversion = '1.0.0'\n";

        let result = resolve_files(&files, lock).unwrap();
        assert_eq!(result.crates["app"].dependencies[0].package_id, "util");
    }

    /// Several local directories can bear one package name. Each lockfile entry
    /// gets the directory with its version, or an error.
    #[test]
    fn local_packages_of_one_name_are_told_apart_by_version() {
        let twin = |version: &str| format!("[package]\nname = \"twin\"\nversion = {version}\n");
        let app = "[package]\nname = \"app\"\nversion = \"0.1.0\"\n[dependencies]\n\
                   twin = { path = \"../twin\", version = \"2\" }\n\
                   old = { package = \"twin\", path = \"../vendor/twin\", version = \"1\" }\n";
        let locked = |versions: &[&str]| {
            let entry = |v: &&str| format!("[[package]]\nname = \"twin\"\nversion = \"{v}\"\n");
            let refs: Vec<_> = versions.iter().map(|v| format!("\"twin {v}\"")).collect();
            format!(
                "version = 4\n[[package]]\nname = \"app\"\nversion = \"0.1.0\"\n\
                 dependencies = [{}]\n{}",
                refs.join(", "),
                versions.iter().map(entry).collect::<String>()
            )
        };
        let resolve = |members: &str, member: &str, vendored: &str, versions: &[&str]| {
            resolve_files(
                &[
                    (
                        "Cargo.toml",
                        &format!("[workspace]\nmembers = [{members}]\n"),
                    ),
                    ("app/Cargo.toml", app),
                    ("twin/Cargo.toml", &twin(member)),
                    ("vendor/twin/Cargo.toml", &twin(vendored)),
                ],
                &locked(versions),
            )
        };
        let both = "\"app\", \"twin\"";

        // a member and a vendored older copy
        let result = resolve(both, "\"2.0.0\"", "\"1.0.0\"", &["1.0.0", "2.0.0"]).unwrap();
        assert!(local_dir(&result, "twin 2.0.0").ends_with("/twin"));
        assert!(!local_dir(&result, "twin 2.0.0").ends_with("/vendor/twin"));
        assert!(local_dir(&result, "twin 1.0.0").ends_with("/vendor/twin"));
        assert_eq!(result.workspace_members["twin"], "twin 2.0.0");
        // the same, neither of them listed; a version is compared as a version
        let result = resolve("\"app\"", "\" 2.0.0 \"", "\"1.0.0\"", &["1.0.0", "2.0.0"]).unwrap();
        assert!(local_dir(&result, "twin 1.0.0").ends_with("/vendor/twin"));

        // two directories alike, and one whose version is inherited, so that it
        // can be any
        for member in ["\"1.0.0\"", "{ workspace = true }"] {
            let err = resolve("\"app\"", member, "\"1.0.0\"", &["1.0.0"]).unwrap_err();
            assert!(
                err.contains("/vendor/twin could both be the local package twin 1.0.0"),
                "{err}"
            );
        }
        // one directory that is listed twice is one directory
        let result = resolve(
            "\"app\", \"twin\", \"./twin\", \"t*\"",
            "\"2.0.0\"",
            "\"1.0.0\"",
            &["1.0.0", "2.0.0"],
        )
        .unwrap();
        assert!(local_dir(&result, "twin 1.0.0").ends_with("/vendor/twin"));
        // a listed member is always locked, so the only entry is the member's,
        // also where the lockfile lags behind its version
        let result = resolve(both, "\"2.0.1\"", "\"2.0.0\"", &["2.0.0"]).unwrap();
        assert!(!local_dir(&result, "twin").ends_with("/vendor/twin"));
        // of an unlisted directory that cannot be said
        let err = resolve_files(
            &[
                (
                    "Cargo.toml",
                    "[package]\nname = \"app\"\nversion = \"0.1.0\"\n[dependencies]\n\
                     twin = { path = \"vendor/twin\" }\n",
                ),
                ("vendor/twin/Cargo.toml", &twin("\"2.0.1\"")),
            ],
            &locked(&["2.0.0"]),
        )
        .unwrap_err();
        assert!(
            err.starts_with("package twin 2.0.0 has no `source`"),
            "{err}"
        );
        // no directory has the locked version
        let err = resolve(both, "\"2.0.0\"", "\"1.0.0\"", &["2.0.0", "3.0.0"]).unwrap_err();
        assert!(
            err.starts_with("package twin 3.0.0 has no `source`"),
            "{err}"
        );
    }

    /// Two local packages of one name, with nothing in the manifest but their
    /// paths: either would do for either key. The error names the dependent.
    #[test]
    fn a_choice_between_local_packages_is_refused() {
        let twin = |version: &str| format!("[package]\nname = \"twin\"\nversion = \"{version}\"\n");
        let err = resolve_files(
            &[
                (
                    "Cargo.toml",
                    "[package]\nname = \"app\"\nversion = \"0.1.0\"\n[dependencies]\n\
                     new = { package = \"twin\", path = \"vendor/new\" }\n\
                     old = { package = \"twin\", path = \"vendor/old\" }\n",
                ),
                ("vendor/new/Cargo.toml", &twin("2.0.0")),
                ("vendor/old/Cargo.toml", &twin("1.0.0")),
            ],
            "version = 4\n\
             [[package]]\nname = \"app\"\nversion = \"0.1.0\"\n\
             dependencies = [\"twin 1.0.0\", \"twin 2.0.0\"]\n\
             [[package]]\nname = \"twin\"\nversion = \"1.0.0\"\n\
             [[package]]\nname = \"twin\"\nversion = \"2.0.0\"\n",
        )
        .unwrap_err();
        assert!(
            err.starts_with(
                "app 0.1.0, dependency \"new\": twin 1.0.0 and twin 2.0.0 both satisfy"
            ),
            "{err}"
        );
    }

    #[test]
    fn a_source_that_cannot_be_fetched_is_refused() {
        let app = "name = 'app'\nversion = '0.1.0'\n";
        for source in ["git+https://git.example/foo", "path+file:///foo"] {
            let err = resolve_files(
                &[("Cargo.toml", &format!("[package]\n{app}"))],
                &format!(
                    "[[package]]\n{app}\
                     [[package]]\nname = 'foo'\nversion = '1.0.0'\nsource = '{source}'\n"
                ),
            )
            .unwrap_err();
            assert!(err.starts_with("Cargo.lock gives foo 1.0.0 a"), "{err}");
        }
    }

    #[test]
    fn a_path_dependency_is_the_directory_that_it_names() {
        let files = [
            (
                "Cargo.toml",
                "[package]\nname = 'app'\nversion = '0.1.0'\n[dependencies]\n\
                 helper = { path = 'helper' }\ntwin = { path = 'real' }\n",
            ),
            (
                "helper/Cargo.toml",
                "[package]\nname = 'helper'\nversion = '0.1.0'\n[dependencies]\n\
                 twin = { path = '../real' }\n\
                 unused = { package = 'twin', path = 'decoy', optional = true }\n",
            ),
            (
                "real/Cargo.toml",
                "[package]\nname = 'twin'\nversion = '1.0.0'\n",
            ),
            (
                "helper/decoy/Cargo.toml",
                "[package]\nname = 'twin'\nversion = '1.0.1'\n",
            ),
        ];
        let resolve = |twin: &str| {
            resolve_files(
                &files,
                &format!(
                    "[[package]]\nname = 'app'\nversion = '0.1.0'\n\
                     dependencies = ['helper', 'twin']\n\
                     [[package]]\nname = 'helper'\nversion = '0.1.0'\ndependencies = ['twin']\n\
                     [[package]]\nname = 'twin'\n{twin}\n"
                ),
            )
        };

        let result = resolve("version = '1.0.0'").unwrap();
        assert!(local_dir(&result, "twin").ends_with("/real"));
        for elsewhere in [
            "version = '1.0.1'",
            "version = '1.0.0'\nsource = 'git+https://git.example/twin#abc123'",
        ] {
            let err = resolve(elsewhere).unwrap_err();
            assert!(err.contains("is not the package at the path"), "{err}");
        }
    }

    #[test]
    fn members_are_the_directories_that_cargo_takes() {
        let twin = |version: &str| format!("[package]\nname = 'twin'\nversion = '{version}'\n");
        let resolve = |root: &str, locked: &str| {
            resolve_files(
                &[
                    ("Cargo.toml", root),
                    ("real/Cargo.toml", &twin("1.0.0")),
                    ("decoy/Cargo.toml", &twin("1.0.1")),
                ],
                &format!("[[package]]\nname = 'twin'\nversion = '{locked}'\n"),
            )
        };

        for root in [
            "[workspace]\nmembers = ['*']".to_string(),
            twin("1.0.0") + "[workspace]\nmembers = ['decoy']",
        ] {
            let err = resolve(&root, "1.0.1").unwrap_err();
            assert!(
                err.starts_with("two workspace members are named twin"),
                "{err}"
            );
        }
        // the root package, listed again
        resolve(&(twin("1.0.0") + "[workspace]\nmembers = ['.']"), "1.0.0").unwrap();

        for root in [
            "[workspace]\nmembers = ['real', 'real/../decoy']\nexclude = ['decoy']",
            "[workspace]\nmembers = ['*']\nexclude = ['decoy/Cargo.toml']",
        ] {
            let result = resolve(root, "1.0.1").unwrap();
            assert!(local_dir(&result, "twin").ends_with("/real"));
        }
    }

    #[test]
    fn the_root_is_the_root_package_where_the_lockfile_lags_behind_its_version() {
        let tmp = tempfile::tempdir().unwrap();
        let (ws, checkout) = (tmp.path().join("ws"), tmp.path().join("checkout"));
        for dir in [&ws, &checkout] {
            write_crate(dir, "[package]\nname = 'app'\nversion = '2.0.0'\n");
        }
        let result = resolve_from_lockfile(
            &ws,
            "[[package]]\nname = 'app'\nversion = '1.0.0'\n\
             [[package]]\nname = 'app'\nversion = '2.0.0'\nsource = 'git+https://x#a'\n",
            tmp.path(),
            "sparse+https://index.crates.io/",
            &Default::default(),
            &linux_target(),
            &[],
            false,
            &HashMap::from([("https://x#a".to_string(), checkout)]),
            false,
        )
        .unwrap();
        assert_eq!(result.root.as_deref(), Some("app 1.0.0"));
    }

    /// A second directory of a name is kept, and the walk stops there.
    #[test]
    fn the_walk_does_not_go_on_from_a_second_directory_of_a_name() {
        let tmp = tempfile::tempdir().unwrap();
        let package = |name: &str, dependencies: &str| {
            format!(
                "[package]\nname = \"{name}\"\nversion = \"1.0.0\"\n[dependencies]\n{dependencies}"
            )
        };
        write_crate(
            tmp.path(),
            &package("app", "again = { package = \"app\", path = \"again\" }\n"),
        );
        write_crate(
            &tmp.path().join("again"),
            &package("app", "behind = { path = \"../behind\" }\n"),
        );
        write_crate(&tmp.path().join("behind"), &package("behind", ""));
        let found = parse_workspace(tmp.path(), false).unwrap().path_deps;
        assert_eq!(found.len(), 1);
        assert!(found[0].manifest_dir.ends_with("/again"));
    }

    /// Links can give one directory any number of names. It is visited once.
    #[test]
    fn a_directory_that_links_to_itself_is_walked_once() {
        let tmp = tempfile::tempdir().unwrap();
        write_crate(
            tmp.path(),
            "[package]\nname = \"app\"\nversion = \"0.1.0\"\n[dependencies]\n\
             ring = { path = \"ring\" }\n",
        );
        write_crate(
            &tmp.path().join("ring"),
            "[package]\nname = \"ring\"\nversion = \"1.0.0\"\n[dependencies]\n\
             one = { package = \"ring\", path = \"one\" }\n\
             two = { package = \"ring\", path = \"two\" }\n",
        );
        for link in ["one", "two"] {
            std::os::unix::fs::symlink(".", tmp.path().join("ring").join(link)).unwrap();
        }
        assert_eq!(
            parse_workspace(tmp.path(), false).unwrap().path_deps.len(),
            1
        );
    }

    fn write_crate(dir: &Path, manifest: &str) {
        std::fs::create_dir_all(dir.join("src")).unwrap();
        std::fs::write(dir.join("src/lib.rs"), "").unwrap();
        std::fs::write(dir.join("Cargo.toml"), manifest).unwrap();
    }

    /// A manifest or lockfile that is a symbolic link to a file outside its tree
    /// is refused before it is read, wherever it stands: workspace root, member,
    /// path dependency, git checkout. A link that stays inside is followed.
    #[test]
    fn links_out_of_the_tree_are_not_read() {
        use std::os::unix::fs::symlink;

        let package = |name: &str, deps: &str| {
            format!(
                "[package]\nname = \"{name}\"\nversion = \"0.1.0\"\nedition = \"2021\"\n\
                 [dependencies]\n{deps}\n"
            )
        };
        let lock = "[[package]]\nname = \"app\"\nversion = \"0.1.0\"\n";
        // `plant` lays out a workspace in `ws`, with `outside` beside it
        let resolve = |cargo_lock: &str, plant: &dyn Fn(&Path, &Path)| {
            let tmp = tempfile::tempdir().unwrap();
            let (ws, outside) = (tmp.path().join("ws"), tmp.path().join("outside"));
            write_crate(&outside, &package("s3cret", ""));
            std::fs::create_dir_all(&ws).unwrap();
            plant(&ws, &outside);
            resolve_from_lockfile(
                &ws,
                cargo_lock,
                &ws,
                "sparse+https://index.crates.io/",
                &Default::default(),
                &linux_target(),
                &[],
                false,
                &HashMap::from([(
                    "https://git.example/dep#0123abcd".to_string(),
                    ws.join("checkout"),
                )]),
                true,
            )
            .map(|r| r.crates.keys().cloned().collect::<Vec<_>>())
            .map_err(|e| e.replace(&*tmp.path().to_string_lossy(), ""))
        };
        let refused = |file: &str, tree: &str| {
            Err(format!(
                "Failed to read {file}: its real path is outside {tree}, and only files inside \
                 that are read"
            ))
        };

        assert_eq!(
            resolve(lock, &|ws, outside| {
                symlink(outside.join("Cargo.toml"), ws.join("Cargo.toml")).unwrap()
            }),
            refused("/ws/Cargo.toml", "/ws")
        );
        assert_eq!(
            resolve(lock, &|ws, outside| {
                write_crate(
                    ws,
                    &format!("[workspace]\nmembers = [\"m\"]\n{}", package("app", "")),
                );
                std::fs::create_dir_all(ws.join("m")).unwrap();
                symlink(outside.join("Cargo.toml"), ws.join("m/Cargo.toml")).unwrap();
            }),
            refused("/ws/m/Cargo.toml", "/ws")
        );
        // the member's directory is the link
        assert_eq!(
            resolve(lock, &|ws, outside| {
                write_crate(
                    ws,
                    &format!("[workspace]\nmembers = [\"m\"]\n{}", package("app", "")),
                );
                symlink(outside, ws.join("m")).unwrap();
            }),
            refused("/ws/m/Cargo.toml", "/ws")
        );
        assert_eq!(
            resolve(lock, &|ws, outside| {
                write_crate(ws, &package("app", "dep = { path = \"dep\" }"));
                std::fs::create_dir_all(ws.join("dep")).unwrap();
                symlink(outside.join("Cargo.toml"), ws.join("dep/Cargo.toml")).unwrap();
            }),
            refused("/ws/dep/Cargo.toml", "/ws")
        );
        // a path dependency outside the workspace is a tree of its own
        assert_eq!(
            resolve(lock, &|ws, outside| {
                write_crate(ws, &package("app", "dep = { path = \"../dep\" }"));
                let dep = ws.parent().unwrap().join("dep");
                std::fs::create_dir_all(&dep).unwrap();
                symlink(outside.join("Cargo.toml"), dep.join("Cargo.toml")).unwrap();
            }),
            refused("/dep/Cargo.toml", "/dep")
        );
        assert_eq!(
            resolve(
                &format!("{lock}dependencies = [\"dep\"]\n[[package]]\nname = \"dep\"\nversion = \"0.1.0\"\n"),
                &|ws, _| {
                    write_crate(ws, &package("app", "dep = { path = \"../dep\" }"));
                    write_crate(&ws.parent().unwrap().join("dep"), &package("dep", ""));
                }
            ),
            Ok(vec!["app".to_string(), "dep".to_string()])
        );
        // ... as is one behind a link, as `resolve` sets allow_external_path_deps
        let dep_lock = format!(
            "{lock}dependencies = [\"dep\"]\n[[package]]\nname = \"dep\"\nversion = \"0.1.0\"\n"
        );
        assert_eq!(
            resolve(&dep_lock, &|ws, outside| {
                write_crate(ws, &package("app", "dep = { path = \"dep\" }"));
                write_crate(outside, &package("dep", ""));
                symlink(outside, ws.join("dep")).unwrap();
            }),
            Ok(vec!["app".to_string(), "dep".to_string()])
        );
        // its own workspace's manifest is refused, not skipped
        assert_eq!(
            resolve(&dep_lock, &|ws, outside| {
                write_crate(ws, &package("app", "dep = { path = \"../libs/dep\" }"));
                let libs = ws.parent().unwrap().join("libs");
                write_crate(
                    &libs.join("dep"),
                    "[package]\nname = \"dep\"\nversion.workspace = true\nedition.workspace = true\n",
                );
                symlink(outside.join("Cargo.toml"), libs.join("Cargo.toml")).unwrap();
            }),
            refused("/libs/Cargo.toml", "/libs")
        );
        // ... unless nothing is inherited from it
        assert_eq!(
            resolve(&dep_lock, &|ws, outside| {
                write_crate(ws, &package("app", "dep = { path = \"../libs/dep\" }"));
                let libs = ws.parent().unwrap().join("libs");
                write_crate(&libs.join("dep"), &package("dep", ""));
                symlink(outside.join("Cargo.toml"), libs.join("Cargo.toml")).unwrap();
            }),
            Ok(vec!["app".to_string(), "dep".to_string()])
        );
        let git_lock = format!(
            "{lock}dependencies = [\"dep\"]\n[[package]]\nname = \"dep\"\nversion = \"0.1.0\"\n\
             source = \"git+https://git.example/dep#0123abcd\"\n"
        );
        let on_git = package("app", "dep = { git = \"https://git.example/dep\" }");
        assert_eq!(
            resolve(&git_lock, &|ws, outside| {
                write_crate(ws, &on_git);
                std::fs::create_dir_all(ws.join("checkout")).unwrap();
                symlink(outside.join("Cargo.toml"), ws.join("checkout/Cargo.toml")).unwrap();
            }),
            Err("git checkout /ws/checkout: ".to_string()
                + &refused("/ws/checkout/Cargo.toml", "/ws/checkout").unwrap_err())
        );
        assert_eq!(
            resolve(&git_lock, &|ws, outside| {
                write_crate(ws, &on_git);
                write_crate(&ws.join("checkout"), "[workspace]\nmembers = [\"dep\"]\n");
                std::fs::create_dir_all(ws.join("checkout/dep")).unwrap();
                symlink(
                    outside.join("Cargo.toml"),
                    ws.join("checkout/dep/Cargo.toml"),
                )
                .unwrap();
            }),
            refused("/ws/checkout/dep/Cargo.toml", "/ws/checkout")
        );

        // a root that is not spelt plainly
        {
            let tmp = tempfile::tempdir().unwrap();
            let (ws, outside) = (tmp.path().join("ws"), tmp.path().join("outside"));
            write_crate(&outside, &package("s3cret", ""));
            write_crate(
                &ws,
                &format!("[workspace]\nmembers = [\"m\"]\n{}", package("app", "")),
            );
            symlink(&outside, ws.join("m")).unwrap();
            let err = parse_workspace(&tmp.path().join("outside/../ws"), false).unwrap_err();
            assert!(err.contains("its real path is outside"), "{err}");
        }

        // inside the tree, and a workspace that is itself reached through a link
        assert_eq!(
            resolve(lock, &|ws, _| {
                write_crate(&ws.join("real"), &package("app", ""));
                symlink("real/Cargo.toml", ws.join("Cargo.toml")).unwrap();
                std::fs::create_dir_all(ws.join("src")).unwrap();
            }),
            Ok(vec!["app".to_string()])
        );
        assert_eq!(
            resolve(lock, &|ws, outside| {
                std::fs::remove_dir(ws).unwrap();
                write_crate(outside, &package("app", ""));
                symlink(outside, ws).unwrap();
            }),
            Ok(vec!["app".to_string()])
        );
    }

    /// The error for a git checkout that was not handed in names it by URL. A
    /// login in that URL is left out.
    #[test]
    fn a_missing_git_checkout_is_named_without_its_login() {
        let tmp = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(tmp.path().join("src")).unwrap();
        std::fs::write(tmp.path().join("src/lib.rs"), "").unwrap();
        std::fs::write(
            tmp.path().join("Cargo.toml"),
            "[package]\nname = \"root\"\nversion = \"0.1.0\"\nedition = \"2021\"\n\n\
             [dependencies]\ndep = { git = \"https://bob:s3cret@git.example/dep\" }\n",
        )
        .unwrap();
        let cargo_lock = "[[package]]\nname = \"dep\"\nversion = \"1.0.0\"\n\
                          source = \"git+https://bob:s3cret@git.example/dep#0123abcd\"\n\
                          [[package]]\nname = \"root\"\nversion = \"0.1.0\"\ndependencies = [\"dep\"]\n";
        let err = resolve_from_lockfile(
            tmp.path(),
            cargo_lock,
            tmp.path(),
            "sparse+https://index.crates.io/",
            &Default::default(),
            &linux_target(),
            &[],
            false,
            &HashMap::new(),
            false,
        )
        .unwrap_err();
        assert!(
            err.contains("gitSources.\"https://***@git.example/dep#0123abcd\""),
            "{err}"
        );
    }

    /// A `path = "..."` dependency that is NOT in [workspace].members must
    /// still get a Local source pointing at its subdir, with edition and
    /// transitive deps from its own Cargo.toml. Cargo.lock gives it
    /// `source = None` and no path; previously this fell through to
    /// source=None and built against the workspace root with artifacts:[].
    ///
    /// Fixture: sample-path-dep [dev-dep]→ devdep (path ./devdep)
    ///                                     └→ inner (path ../inner)
    /// Neither devdep nor inner is a [workspace] member.
    #[test]
    fn path_dep_non_member_gets_local_source() {
        let ws = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/sample-path-dep");
        let cargo_lock = std::fs::read_to_string(ws.join("Cargo.lock")).unwrap();
        let result = resolve_from_lockfile(
            &ws,
            &cargo_lock,
            &ws, // cargo_home — unused, no registry crates
            "sparse+https://index.crates.io/",
            &Default::default(),
            &linux_target(),
            &[],
            false,
            &HashMap::new(),
            false,
        )
        .unwrap();

        let devdep = &result.crates["devdep"];
        match &devdep.source {
            Some(SourceInfo::Local { path }) => {
                assert_eq!(Path::new(path), ws.join("devdep"))
            }
            other => panic!("devdep: expected Local source, got {other:?}"),
        }
        assert_eq!(
            devdep.edition, "2021",
            "edition read from devdep/Cargo.toml"
        );
        assert_eq!(
            devdep.dependencies.len(),
            1,
            "devdep → inner edge from devdep/Cargo.toml"
        );
        assert_eq!(devdep.dependencies[0].package_id, "inner");

        // Transitive: inner was reached via devdep's `path = "../inner"`,
        // joined onto devdep's dir and canonicalized back under ws.
        let inner = &result.crates["inner"];
        match &inner.source {
            Some(SourceInfo::Local { path }) => {
                assert_eq!(Path::new(path), ws.join("inner"))
            }
            other => panic!("inner: expected Local source, got {other:?}"),
        }

        // Not promoted to workspace members — they're deps, not roots.
        assert!(!result.workspace_members.contains_key("devdep"));
        assert!(!result.workspace_members.contains_key("inner"));
    }

    /// `leaf` is optional in [dependencies] AND required in
    /// [dev-dependencies]. The dev-dep edge must reach leaf with its own
    /// features even though the optional normal-dep edge is inactive.
    /// Ground truth: `cargo metadata` on this fixture resolves leaf to
    /// ["d","default","extra"] (see fixture Cargo.toml comment).
    #[test]
    fn feature_dev_dep_shadows_optional_normal_dep() {
        let ws = Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("tests/fixtures/feature-dev-shadows-optional");
        let cargo_lock = std::fs::read_to_string(ws.join("Cargo.lock")).unwrap();
        let result = resolve_from_lockfile(
            &ws,
            &cargo_lock,
            &ws,
            "sparse+https://index.crates.io/",
            &Default::default(),
            &linux_target(),
            &[],
            false,
            &HashMap::new(),
            false,
        )
        .unwrap();

        let leaf = &result.crates["leaf"];
        let mut got = leaf.resolved_default_features.clone();
        got.sort();
        assert_eq!(got, vec!["d", "default", "extra"], "leaf features");

        // The optional normal-dep edge stays inactive (with-leaf not set):
        // root.dependencies must NOT contain leaf, but dev_dependencies must.
        let root = &result.crates["root"];
        assert!(
            root.dependencies.iter().all(|d| d.name != "leaf"),
            "optional normal-dep edge leaked into dependencies"
        );
        assert!(
            root.dev_dependencies.iter().any(|d| d.name == "leaf"),
            "dev-dep edge dropped"
        );
    }

    /// A path dep outside the workspace src must fail loudly at resolve
    /// time: the drv sandbox only has `src`, so ../sibling would build
    /// nothing and emit artifacts:[].
    #[test]
    fn path_dep_outside_workspace_errors() {
        let tmp = tempfile::tempdir().unwrap();
        let ws = tmp.path().join("ws");
        let sibling = tmp.path().join("sibling");
        std::fs::create_dir_all(ws.join("src")).unwrap();
        std::fs::create_dir_all(sibling.join("src")).unwrap();
        std::fs::write(
            ws.join("Cargo.toml"),
            r#"
[package]
name = "root"
version = "0.1.0"
edition = "2021"
[dependencies]
sibling = { path = "../sibling" }
"#,
        )
        .unwrap();
        std::fs::write(
            sibling.join("Cargo.toml"),
            "[package]\nname = \"sibling\"\nversion = \"0.1.0\"\n",
        )
        .unwrap();
        let cargo_lock = r#"
version = 4
[[package]]
name = "root"
version = "0.1.0"
dependencies = ["sibling"]
[[package]]
name = "sibling"
version = "0.1.0"
"#;

        let err = resolve_from_lockfile(
            &ws,
            cargo_lock,
            tmp.path(),
            "sparse+https://index.crates.io/",
            &Default::default(),
            &linux_target(),
            &[],
            false,
            &HashMap::new(),
            false,
        )
        .unwrap_err();
        assert!(
            err.contains("sibling") && err.contains("outside the workspace root"),
            "error should name the crate and the reason: {err}"
        );
    }

    /// `rootFeatures = ["pkg/feat"]` enables `feat` on workspace member
    /// `pkg` only — not on every member, and not as an optional-dep rule
    /// on every member (the previous behaviour, which discarded it
    /// silently when no member had an optional dep named `pkg`).
    #[test]
    fn root_features_package_scoped_targets_named_member() {
        let tmp = tempfile::tempdir().unwrap();
        let ws = tmp.path();
        for d in ["a/src", "b/src"] {
            std::fs::create_dir_all(ws.join(d)).unwrap();
        }
        std::fs::write(
            ws.join("Cargo.toml"),
            "[workspace]\nmembers = [\"a\", \"b\"]\n",
        )
        .unwrap();
        std::fs::write(
            ws.join("a/Cargo.toml"),
            r#"
[package]
name = "a"
version = "0.1.0"
[features]
shared = []
"#,
        )
        .unwrap();
        std::fs::write(
            ws.join("b/Cargo.toml"),
            r#"
[package]
name = "b"
version = "0.1.0"
[features]
shared = []
only-b = []
"#,
        )
        .unwrap();
        let cargo_lock = r#"
version = 4
[[package]]
name = "a"
version = "0.1.0"
[[package]]
name = "b"
version = "0.1.0"
"#;

        let result = resolve_from_lockfile(
            ws,
            cargo_lock,
            ws,
            "sparse+https://index.crates.io/",
            &Default::default(),
            &linux_target(),
            &["shared".into(), "b/only-b".into()],
            true, // noDefaultFeatures — isolate the seeding under test
            &HashMap::new(),
            false,
        )
        .unwrap();

        let mut a = result.crates["a"].resolved_default_features.clone();
        a.sort();
        let mut b = result.crates["b"].resolved_default_features.clone();
        b.sort();
        // bare "shared" reaches both; scoped "b/only-b" reaches b only.
        assert_eq!(a, vec!["shared"], "a got: {a:?}");
        assert_eq!(b, vec!["only-b", "shared"], "b got: {b:?}");
    }

    /// `rootFeatures = ["pkg/feat"]` where `pkg` is not a workspace member
    /// must error rather than silently resolve to nothing.
    #[test]
    fn root_features_unknown_package_scoped_errors() {
        let ws =
            Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/sample-project-features");
        let cargo_lock = std::fs::read_to_string(ws.join("Cargo.lock")).unwrap();
        let err = resolve_from_lockfile(
            &ws,
            &cargo_lock,
            &ws,
            "sparse+https://index.crates.io/",
            &Default::default(),
            &linux_target(),
            &["nope/x".into()],
            false,
            &HashMap::new(),
            false,
        )
        .unwrap_err();
        assert!(
            err.contains("nope") && err.contains("workspace member"),
            "error should name the unknown package: {err}"
        );
    }

    /// Missing gitSources entry surfaces a clear error naming the key.
    #[test]
    fn git_source_missing_checkout_errors() {
        let key = "https://example.com/repo#abc123";
        let pkg = LockPackage {
            name: "foo".into(),
            version: "0.1.0".into(),
            source: Some("git+https://example.com/repo#abc123".into()),
            checksum: None,
            dependencies: vec![],
        };
        // Just exercise the source parse + key format, since the full
        // resolve needs a workspace on disk.
        match resolve_pkg_source(&pkg) {
            Some(SourceInfo::Git { url, rev, .. }) => {
                assert_eq!(format!("{url}#{rev}"), key)
            }
            other => panic!("{other:?}"),
        }
    }

    /// A git package is the root's or a member's manifest with the locked name and
    /// version, and its directory is always given. Cargo looks beyond those, so
    /// any other manifest in the repository that can be the package's is an error,
    /// not a guess.
    #[test]
    fn a_git_package_is_found_by_name_and_version_or_refused() {
        let tmp = tempfile::tempdir().unwrap();
        let ws = tmp.path().join("ws");
        let dep = |version: &str| {
            format!("[package]\nname = \"dep\"\nversion = {version}\nedition = \"2021\"\n")
        };
        write_crate(
            &ws,
            "[package]\nname = \"app\"\nversion = \"0.1.0\"\nedition = \"2021\"\n\
             [dependencies]\ndep = { git = \"https://git.example/dep\" }\n",
        );
        let cargo_lock =
            "[[package]]\nname = \"app\"\nversion = \"0.1.0\"\ndependencies = [\"dep\"]\n\
                          [[package]]\nname = \"dep\"\nversion = \"1.0.0\"\n\
                          source = \"git+https://git.example/dep#0123abcd\"\n";
        // `files`: (directory, manifest) to add to the checkout `name`
        let sub_path = |name: &str, files: &[(&str, &str)]| {
            let checkout = tmp.path().join(name);
            for (dir, manifest) in files {
                write_crate(&checkout.join(dir), manifest);
            }
            resolve_from_lockfile(
                &ws,
                cargo_lock,
                &ws,
                "sparse+https://index.crates.io/",
                &Default::default(),
                &linux_target(),
                &[],
                false,
                &HashMap::from([(
                    "https://git.example/dep#0123abcd".to_string(),
                    checkout.clone(),
                )]),
                false,
            )
            .map(|r| match &r.crates["dep"].source {
                Some(SourceInfo::Git { sub_path, .. }) => sub_path.clone().unwrap(),
                other => panic!("{other:?}"),
            })
            .map_err(|e| e.replace(&*checkout.to_string_lossy(), ""))
        };
        let members = "[workspace]\nmembers = [\"crates/*\"]\n\
                       [workspace.package]\nversion = \"1.0.0\"\n";
        let (v1, v2) = (dep("\"1.0.0\""), dep("\"2.0.0\""));
        let inheriting = dep("{ workspace = true }");

        // another version under the same name, before it and after it
        let versions = [
            ("", members),
            ("crates/aa", v2.as_str()),
            ("crates/dep", v1.as_str()),
            ("crates/zz", v2.as_str()),
        ];
        assert_eq!(
            sub_path("versions", &versions),
            Ok("crates/dep".to_string())
        );
        // at the root: said too, so that the builder does not search for it
        assert_eq!(sub_path("root", &[("", &v1)]), Ok(".".to_string()));
        // one directory that is listed more than once is one directory
        let listed_twice =
            format!("[workspace]\nmembers = [\".\", \"sub\", \"./sub\", \"s*\"]\n{v1}");
        assert_eq!(
            sub_path("listed-twice", &[("", &listed_twice), ("sub", &v2)]),
            Ok(".".to_string())
        );
        assert_eq!(
            sub_path("inherited", &[("", members), ("crates/dep", &inheriting)]),
            Ok("crates/dep".to_string())
        );

        // a member that is spelt with a dot; a link to its directory is not followed
        std::fs::create_dir_all(tmp.path().join("spelt")).unwrap();
        std::os::unix::fs::symlink("crates/dep", tmp.path().join("spelt/link")).unwrap();
        assert_eq!(
            sub_path(
                "spelt",
                &[
                    ("", "[workspace]\nmembers = [\"./crates/dep\"]\n"),
                    ("crates/dep", &v1)
                ]
            ),
            Ok("./crates/dep".to_string())
        );

        // the root's own manifest is a link within the checkout, and has no package
        std::fs::create_dir_all(tmp.path().join("linked-root/ws")).unwrap();
        std::fs::write(tmp.path().join("linked-root/ws/real.toml"), members).unwrap();
        std::os::unix::fs::symlink("ws/real.toml", tmp.path().join("linked-root/Cargo.toml"))
            .unwrap();
        assert_eq!(
            sub_path("linked-root", &[("crates/dep", &v1)]),
            Ok("crates/dep".to_string())
        );

        // manifests elsewhere that cannot be the package's
        let checkout = tmp.path().join("unlike");
        std::fs::create_dir_all(checkout.join("a-directory/Cargo.toml")).unwrap();
        std::fs::create_dir_all(checkout.join("latin-1")).unwrap();
        std::fs::write(checkout.join("latin-1/Cargo.toml"), b"# \xe9\n").unwrap();
        assert_eq!(
            sub_path(
                "unlike",
                &[
                    ("", members),
                    ("crates/dep", &v1),
                    ("other-version", &v2),
                    ("other-name", &v1.replace("dep", "other")),
                    ("no-package", "[workspace]\n"),
                    ("no-toml", "not = [toml"),
                ]
            ),
            Ok("crates/dep".to_string())
        );

        // manifests elsewhere that can: unlisted or excluded, wherever they lie
        for (name, dir, manifest) in [
            ("unlisted", "vendor/dep", v1.clone()),
            ("fixture", "crates/dep/tests/fixtures/dep", v1.clone()),
            ("hidden", ".cache/dep", v1.clone()),
            ("target", "target/package/dep-1.0.0", v1.clone()),
            ("spaced", "vendor/dep", dep("\" 1.0.0 \"")),
            ("inheriting", "vendor/dep", inheriting.clone()),
            (
                "project",
                "vendor/dep",
                v1.replace("[package]", "[project]"),
            ),
            // TOML for cargo, which does not convert what it does not use
            (
                "wide",
                "vendor/dep",
                format!("{v2}[unused]\nwide = 99999999999999999999\n"),
            ),
        ] {
            let err = sub_path(
                name,
                &[("", members), ("crates/dep", &v1), (dir, &manifest)],
            )
            .unwrap_err();
            let expected = format!(
                "git checkout : the manifests in /crates/dep and in /{dir} could both be dep 1.0.0."
            );
            assert!(err.starts_with(&expected), "{name}: {err}");
        }
        // two members alike; the root and a copy below it
        let err = sub_path(
            "members",
            &[("", members), ("crates/aa", &v1), ("crates/dep", &v1)],
        )
        .unwrap_err();
        assert!(err.contains("could both be dep 1.0.0"), "{err}");
        let err = sub_path("below-the-root", &[("", &v1), ("copy", &v1)]).unwrap_err();
        assert!(err.contains("could both be dep 1.0.0"), "{err}");
        // a root that calls its table [project], and a member
        let project_root = format!("{members}{}", v1.replace("[package]", "[project]"));
        let err =
            sub_path("project-root", &[("", &project_root), ("crates/dep", &v1)]).unwrap_err();
        assert!(err.contains("could both be dep 1.0.0"), "{err}");
        // a manifest that is a link, wherever it leads
        std::fs::create_dir_all(tmp.path().join("dangling/a")).unwrap();
        std::os::unix::fs::symlink(
            "../../elsewhere/Cargo.toml",
            tmp.path().join("dangling/a/Cargo.toml"),
        )
        .unwrap();
        let err = sub_path("dangling", &[("", &v1)]).unwrap_err();
        assert!(err.contains("and in /a could both be dep 1.0.0"), "{err}");

        // only outside the root's workspace: not found, as before
        let err = sub_path("outside", &[("", members), ("vendor/dep", &v1)]).unwrap_err();
        assert!(
            err.starts_with("package dep 1.0.0 not found in git checkout"),
            "{err}"
        );
    }
}
