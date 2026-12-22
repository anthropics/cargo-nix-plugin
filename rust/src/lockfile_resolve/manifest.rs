// Copyright 2026 Anthropic, PBC
// SPDX-License-Identifier: Apache-2.0

//! Cargo.toml reading: workspace, member, and git-checkout manifests.
//!
//! Everything that turns on-disk TOML into [`WorkspaceMember`] /
//! [`ManifestDep`]. The parent module pairs the result with Cargo.lock.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::{Path, PathBuf};

use crate::lockfile::{canonical_dir, parse_toml, read_in_tree, source_tree};
use crate::resolve::{BinTarget, TestTarget};

/// Parsed workspace Cargo.toml — just what we need for workspace member info.
#[derive(Debug)]
pub(super) struct WorkspaceManifest {
    /// Workspace members' package names and their manifest directories.
    pub(super) members: Vec<WorkspaceMember>,
    /// The root package, if this is also a package (not a virtual workspace).
    pub(super) root_package: Option<WorkspaceMember>,
    /// Local `path = "..."` dependencies that are NOT in [workspace].members.
    /// Cargo.lock gives them `source = None` (same as members) but no path,
    /// so we must discover them by walking referrers' `[dependencies].path`
    /// fields. One per directory: several can bear one name.
    pub(super) path_deps: Vec<WorkspaceMember>,
}

impl WorkspaceManifest {
    /// The local package that Cargo.lock has as `name` at `version`, and whether
    /// it is a listed member. `only_one_locked` says that Cargo.lock has no other
    /// local package of the name.
    pub(super) fn find_local(
        &self,
        name: &str,
        version: &str,
        only_one_locked: bool,
    ) -> Result<Option<(&WorkspaceMember, bool)>, String> {
        let is_named = |m: &&WorkspaceMember| m.name == name;
        let listed: Vec<_> = self.members.iter().filter(is_named).collect();
        let others: Vec<_> = self.path_deps.iter().filter(is_named).collect();
        // A listed member is always locked, so the only entry of its name is its
        // own, and a lockfile that was written before the manifest's version
        // changed still resolves. Of any other directory that cannot be said: the
        // entry's own may be one that the walk did not reach.
        if let ([member], true) = (listed.as_slice(), only_one_locked) {
            return Ok(Some((member, true)));
        }
        let listed = listed.into_iter().map(|m| (m, true));
        let mut fits = listed
            .chain(others.into_iter().map(|m| (m, false)))
            .filter(|(m, _)| m.may_be_at(version));
        match (fits.next(), fits.next()) {
            (Some((one, _)), Some((other, _))) => Err(format!(
                "{} and {} could both be the local package {name} {version}, and Cargo.lock does not \
                 say which it means. Give one of them another name or version, or pass `metadata` \
                 (README, \"Explicit metadata\"), which records cargo's choice.",
                one.manifest_dir, other.manifest_dir
            )),
            (found, _) => Ok(found),
        }
    }
}

/// Fields from `[workspace.package]` that `foo.workspace = true` inherits.
/// Cargo also supports authors/description/license/etc. here but those don't
/// affect compilation; edition is the only one that changes rustc flags.
/// Version matters for intra-workspace dependency resolution.
#[derive(Debug, Clone, Default)]
pub(super) struct WorkspacePackage {
    pub(super) edition: Option<String>,
    pub(super) version: Option<String>,
}

#[derive(Debug, Clone)]
pub(super) struct WorkspaceMember {
    pub(super) name: String,
    pub(super) version: String,
    /// The manifest does not write its version out: `version.workspace = true`.
    pub(super) version_is_inherited: bool,
    pub(super) manifest_dir: String,
    /// Dependencies declared in the member's Cargo.toml (for dep kind/features).
    pub(super) dependencies: Vec<ManifestDep>,
    pub(super) build_dependencies: Vec<ManifestDep>,
    pub(super) dev_dependencies: Vec<ManifestDep>,
    pub(super) features: BTreeMap<String, Vec<String>>,
    pub(super) edition: String,
    pub(super) links: Option<String>,
    pub(super) proc_macro: bool,
    pub(super) build_script: Option<String>,
    pub(super) lib_path: Option<String>,
    pub(super) lib_name: Option<String>,
    pub(super) lib_crate_types: Vec<String>,
    pub(super) bin_targets: Vec<BinTarget>,
    pub(super) test_targets: Vec<TestTarget>,
    pub(super) authors: Vec<String>,
}

impl WorkspaceMember {
    /// Whether this can be the package that Cargo.lock has at `version`. An
    /// inherited version can be any: which workspace cargo takes it from depends
    /// on more than is looked at here.
    pub(super) fn may_be_at(&self, version: &str) -> bool {
        self.version_is_inherited || same_version(&self.version, version)
    }

    /// The directory that `path`, a dependency's in this manifest, names.
    pub(super) fn dir_at(&self, path: &str) -> PathBuf {
        normalize_path(&Path::new(&self.manifest_dir).join(path))
    }

    /// Whether `path`, a dependency's in this manifest, names `other`'s directory.
    pub(super) fn path_leads_to(&self, path: &str, other: &WorkspaceMember) -> bool {
        // By text, as cargo does: through a link, the same manifest's own
        // relative paths lead to other directories.
        self.dir_at(path) == normalize_path(Path::new(&other.manifest_dir))
    }
}

/// Whether a manifest's version is the locked one, as cargo reads it.
fn same_version(in_manifest: &str, locked: &str) -> bool {
    let parse = |v: &str| semver::Version::parse(v.trim()).ok();
    in_manifest == locked || (parse(locked).is_some() && parse(in_manifest) == parse(locked))
}

#[derive(Debug, Clone)]
pub(super) struct ManifestDep {
    pub(super) name: String,
    pub(super) package: Option<String>,
    pub(super) version_req: Option<String>,
    pub(super) optional: bool,
    pub(super) default_features: bool,
    pub(super) features: Vec<String>,
    pub(super) target: Option<String>,
    /// `path = "..."` relative to the manifest's dir. Used to discover
    /// non-member local crates (the lockfile doesn't record their path).
    pub(super) path: Option<String>,
}

/// Read and parse a TOML file of the source tree at `root`, with a
/// path-contextual error.
fn read_toml(root: &Path, path: &Path) -> Result<toml::Value, String> {
    let s =
        read_in_tree(root, path).map_err(|e| format!("Failed to read {}: {e}", path.display()))?;
    parse_toml(&s, path.display())
}

/// The tree that a local package's directory belongs to: the workspace, or, for
/// a member or `path` dependency that is named outside of it, the directory.
fn tree_of<'a>(workspace_root: &'a Path, dir: &'a Path) -> &'a Path {
    // Joining also makes an empty (relative) root absolute.
    let cwd = std::env::current_dir().unwrap_or_default();
    let absolute = |p: &Path| normalize_path(&cwd.join(p));
    if absolute(dir).starts_with(absolute(workspace_root)) {
        workspace_root
    } else {
        dir
    }
}

/// Like [`read_toml`] for a manifest that need not be there: `None` if it
/// cannot be read, but still an error if it lies outside the tree.
fn read_toml_if_any(root: &Path, path: &Path) -> Result<Option<toml::Value>, String> {
    match read_in_tree(root, path) {
        Ok(s) => parse_toml(&s, path.display()).map(Some),
        Err(e) if e.kind() == std::io::ErrorKind::Other => {
            Err(format!("Failed to read {}: {e}", path.display()))
        }
        Err(_) => Ok(None),
    }
}

/// Parse `[workspace.dependencies]` and `[workspace.package]`.
fn parse_workspace_tables(
    workspace_table: Option<&toml::Value>,
    workspace_root: &Path,
) -> (HashMap<String, ManifestDep>, WorkspacePackage) {
    let workspace_deps: HashMap<String, ManifestDep> = workspace_table
        .and_then(|w| w.get("dependencies"))
        .map(|d| {
            parse_manifest_deps(Some(d), &HashMap::new())
                .into_iter()
                .map(|mut dep| {
                    // [workspace.dependencies] paths are workspace-root relative;
                    // member [dependencies] paths are member-dir relative. Anchor
                    // these now so the path_deps walk can `referrer_dir.join(p)`
                    // either kind (Path::join ignores the LHS for an absolute RHS).
                    if let Some(p) = &dep.path {
                        dep.path = Some(workspace_root.join(p).to_string_lossy().into_owned());
                    }
                    (dep.name.clone(), dep)
                })
                .collect()
        })
        .unwrap_or_default();
    let ws_pkg_table = workspace_table.and_then(|w| w.get("package"));
    let toml_str = |key| {
        ws_pkg_table
            .and_then(|p| p.get(key))
            .and_then(|v| v.as_str())
            .map(String::from)
    };
    let ws_pkg = WorkspacePackage {
        edition: toml_str("edition"),
        version: toml_str("version"),
    };
    (workspace_deps, ws_pkg)
}

/// Does anything in this manifest say `workspace = true`?
fn inherits(toml: &toml::Value) -> bool {
    toml.as_table().is_some_and(|table| {
        table.get("workspace").and_then(|w| w.as_bool()) == Some(true)
            || table.values().any(inherits)
    })
}

/// Nearest ancestor Cargo.toml with a `[workspace]` table, returning its
/// `([workspace.dependencies], [workspace.package])`. A path-dep in another
/// workspace resolves its `{ workspace = true }` entries against that
/// workspace, not ours; matches cargo's `find_root`. Empty on no match, so
/// the caller falls through to "bare dep".
///
/// A manifest that is missing or doesn't parse is passed over, but one that we
/// refuse to read is an error, as inherited fields would be lost without it.
fn find_workspace_for(
    dir: &Path,
) -> Result<(HashMap<String, ManifestDep>, WorkspacePackage), String> {
    let read = |root: &Path| {
        let path = root.join("Cargo.toml");
        match read_in_tree(&source_tree(root), &path) {
            Ok(s) => Ok(toml::from_str::<toml::Value>(&s).ok()),
            Err(e) if e.kind() == std::io::ErrorKind::Other => {
                Err(format!("Failed to read {}: {e}", path.display()))
            }
            Err(_) => Ok(None),
        }
    };
    // Path::parent of a relative path does not go above the working directory.
    let dir = normalize_path(&std::env::current_dir().unwrap_or_default().join(dir));
    let mut probe = Some(dir.as_path());
    while let Some(d) = probe {
        if let Some(toml) = read(d)? {
            // A `package.workspace = "..."` pointer wins over the upward
            // walk (cargo's find_root short-circuits on it).
            if let Some(ws_ptr) = toml
                .get("package")
                .and_then(|p| p.get("workspace"))
                .and_then(|v| v.as_str())
            {
                let ws_root = normalize_path(&d.join(ws_ptr));
                if let Some(ws_toml) = read(&ws_root)? {
                    return Ok(parse_workspace_tables(ws_toml.get("workspace"), &ws_root));
                }
            }
            if let Some(ws) = toml.get("workspace") {
                return Ok(parse_workspace_tables(Some(ws), d));
            }
        }
        probe = d.parent();
    }
    Ok((HashMap::new(), WorkspacePackage::default()))
}

/// Parse the workspace root Cargo.toml and all member Cargo.toml files.
///
/// With `allow_external_path_deps`, a path dependency may be reached through a
/// link out of the workspace.
pub(super) fn parse_workspace(
    workspace_root: &Path,
    allow_external_path_deps: bool,
) -> Result<WorkspaceManifest, String> {
    let root_toml = read_toml(
        &source_tree(workspace_root),
        &workspace_root.join("Cargo.toml"),
    )?;

    let mut members = Vec::new();
    let mut root_package = None;

    let workspace_table = root_toml.get("workspace");

    // [workspace.dependencies] / [workspace.package] — inheritance sources
    // for `foo = { workspace = true }` and `edition.workspace = true`.
    let (workspace_deps, ws_pkg) = parse_workspace_tables(workspace_table, workspace_root);

    // Check if root is a package
    if let Some(pkg) = root_toml.get("package") {
        let member =
            parse_member_manifest(&root_toml, pkg, workspace_root, &workspace_deps, &ws_pkg)?;
        root_package = Some(member.clone());
        members.push(member);
    }

    // Workspace members
    let member_globs = workspace_table
        .and_then(|w| w.get("members"))
        .and_then(|m| m.as_array());
    // Cargo subtracts `[workspace].exclude` after expanding member globs.
    // Match cargo's `WorkspaceRootConfig::is_excluded`: a prefix check
    // against the literal exclude paths, no glob expansion.
    let exclude_dirs: Vec<PathBuf> = workspace_table
        .and_then(|w| w.get("exclude"))
        .and_then(|e| e.as_array())
        .into_iter()
        .flatten()
        .filter_map(|v| v.as_str())
        .map(|p| workspace_root.join(p))
        .collect();
    let is_excluded = |dir: &Path| exclude_dirs.iter().any(|ex| dir.starts_with(ex));
    for glob_str in member_globs
        .into_iter()
        .flatten()
        .filter_map(|v| v.as_str())
    {
        for member_dir in expand_glob(workspace_root, glob_str) {
            let member_manifest = member_dir.join("Cargo.toml");
            if is_excluded(&member_manifest) || !member_manifest.exists() {
                continue;
            }
            let member_toml = read_toml(
                &source_tree(tree_of(workspace_root, &member_dir)),
                &member_manifest,
            )?;
            let Some(pkg) = member_toml.get("package") else {
                continue;
            };
            let member =
                parse_member_manifest(&member_toml, pkg, &member_dir, &workspace_deps, &ws_pkg)?;
            members.push(member);
        }
    }

    // Discover non-member path dependencies by walking `path = "..."` edges
    // outward from members; Cargo.lock records no path for them.
    let mut path_deps: Vec<WorkspaceMember> = Vec::new();
    // Each directory counts once, and is visited once. By its real path: links
    // can give one directory any number of names, and `members` can list it more
    // than once ("crates/*" and "crates/a").
    let real = |dir: &Path| std::fs::canonicalize(dir).unwrap_or_else(|_| normalize_path(dir));
    let mut seen: HashSet<PathBuf> = HashSet::new();
    members.retain(|m| seen.insert(real(Path::new(&m.manifest_dir))));
    let mut names: HashSet<String> = HashSet::new();
    if let Some(second) = members.iter().find(|m| !names.insert(m.name.clone())) {
        return Err(format!(
            "two workspace members are named {}, the second in {}. Rename one.",
            second.name, second.manifest_dir
        ));
    }
    // Queue of (referrer_dir, dep_path) edges to visit.
    let mut queue: Vec<(PathBuf, String)> = Vec::new();
    let enqueue = |q: &mut Vec<_>, m: &WorkspaceMember| {
        for d in m
            .dependencies
            .iter()
            .chain(&m.build_dependencies)
            .chain(&m.dev_dependencies)
        {
            if let Some(p) = &d.path {
                q.push((PathBuf::from(&m.manifest_dir), p.clone()));
            }
        }
    };
    for m in &members {
        enqueue(&mut queue, m);
    }
    let canonical_ws_root =
        canonical_dir(workspace_root).unwrap_or_else(|_| workspace_root.to_path_buf());
    while let Some((referrer_dir, rel)) = queue.pop() {
        // Lexical normalize (not canonicalize): `manifest_dir` must share a
        // textual prefix with `workspace_root` for lib/default.nix's
        // removePrefix. The out-of-tree check canonicalizes separately.
        let dir = normalize_path(&referrer_dir.join(&rel));
        if !seen.insert(real(&dir)) {
            continue;
        }
        let manifest = dir.join("Cargo.toml");
        // Missing manifest: leave for the main loop to error if referenced.
        let dep_canon = std::fs::canonicalize(&dir).unwrap_or_else(|_| dir.clone());
        let tree = if allow_external_path_deps && !dep_canon.starts_with(&canonical_ws_root) {
            &dir
        } else {
            tree_of(workspace_root, &dir)
        };
        let Some(toml) = read_toml_if_any(&source_tree(tree), &manifest)? else {
            continue;
        };
        let Some(pkg) = toml.get("package") else {
            continue;
        };
        // A path-dep in another workspace resolves its `{workspace = true}`
        // entries against that workspace's tables; find_root them so we can
        // follow its transitive path deps. In-workspace deps hit our own
        // tables, so the common case is unchanged.
        let (dep_ws_deps, dep_ws_pkg) = if dep_canon.starts_with(&canonical_ws_root) {
            (workspace_deps.clone(), ws_pkg.clone())
        } else {
            match find_workspace_for(&dir) {
                Err(e) if inherits(&toml) => return Err(e),
                tables => tables.unwrap_or_default(),
            }
        };
        let m = parse_member_manifest(&toml, pkg, &dir, &dep_ws_deps, &dep_ws_pkg)?;
        // A second directory of a name counts, but what it names in turn is not
        // walked, as it never was: that could bring in what cargo does not lock.
        if names.insert(m.name.clone()) {
            enqueue(&mut queue, &m);
        }
        path_deps.push(m);
    }

    Ok(WorkspaceManifest {
        members,
        root_package,
        path_deps,
    })
}

/// Read a string-valued package field, honoring `field.workspace = true`.
///
/// `edition.workspace = true` is a table in TOML, not a string. Must be
/// resolved at eval time — the workspace root Cargo.toml is not in the
/// build sandbox (broke a member crate's edition-2024 let-chains).
fn inherit_pkg_str<'a>(
    pkg: &'a toml::Value,
    key: &str,
    ws_value: Option<&'a str>,
) -> Option<&'a str> {
    let v = pkg.get(key)?;
    // Direct string: `edition = "2024"`
    if let Some(s) = v.as_str() {
        return Some(s);
    }
    // Table form: `edition = { workspace = true }` / `edition.workspace = true`
    if v.get("workspace").and_then(|w| w.as_bool()) == Some(true) {
        return ws_value;
    }
    None
}

/// Parse a single member's Cargo.toml.
fn parse_member_manifest(
    toml: &toml::Value,
    pkg: &toml::Value,
    manifest_dir: &Path,
    workspace_deps: &HashMap<String, ManifestDep>,
    ws_pkg: &WorkspacePackage,
) -> Result<WorkspaceMember, String> {
    let name = pkg
        .get("name")
        .and_then(|v| v.as_str())
        .ok_or("package.name missing")?
        .to_string();
    let version = inherit_pkg_str(pkg, "version", ws_pkg.version.as_deref())
        .unwrap_or("0.0.0")
        .to_string();
    let version_is_inherited = pkg.get("version").is_some_and(|v| !v.is_str());
    // Cargo defaults an absent edition to 2015. Keep the existing fallback
    // for an edition field that is present but cannot be resolved.
    let edition = match pkg.get("edition") {
        None => "2015",
        Some(_) => inherit_pkg_str(pkg, "edition", ws_pkg.edition.as_deref()).unwrap_or("2021"),
    }
    .to_string();
    let links = pkg.get("links").and_then(|v| v.as_str()).map(String::from);
    let authors = toml_str_array(pkg.get("authors"));

    // Parse build script
    let build_script = match pkg.get("build") {
        Some(toml::Value::Boolean(true)) => Some("build.rs".to_string()),
        Some(toml::Value::Boolean(false)) => None,
        // "false" means no build script to the builder
        Some(toml::Value::String(s)) if s == "false" => Some("./false".to_string()),
        Some(toml::Value::String(s)) => Some(s.clone()),
        _ => {
            // Auto-detect: if build.rs exists, use it
            if manifest_dir.join("build.rs").exists() {
                Some("build.rs".to_string())
            } else {
                None
            }
        }
    };

    // Parse lib target
    let lib = toml.get("lib");
    let lib_crate_types =
        toml_str_array(lib.and_then(|l| l.get("crate-type").or_else(|| l.get("crate_type"))));
    // Cargo's TomlTarget::proc_macro() falls back through `proc-macro`,
    // the deprecated `proc_macro` underscore alias, then a "proc-macro"
    // entry in crate-type. Match that — a proc-macro built as a regular
    // lib silently fails to compile.
    let proc_macro = lib
        .and_then(|l| l.get("proc-macro").or_else(|| l.get("proc_macro")))
        .and_then(|v| v.as_bool())
        .unwrap_or_else(|| lib_crate_types.iter().any(|t| t == "proc-macro"));
    let lib_path = lib
        .and_then(|l| l.get("path"))
        .and_then(|v| v.as_str())
        .map(String::from);
    let lib_name = lib
        .and_then(|l| l.get("name"))
        .and_then(|v| v.as_str())
        .map(|n| n.replace('-', "_"));

    // Parse bin targets
    let bin_targets: Vec<BinTarget> = toml
        .get("bin")
        .and_then(|v| v.as_array())
        .map(|arr| {
            arr.iter()
                .filter_map(|item| {
                    let name = item.get("name")?.as_str()?;
                    let path = item.get("path")?.as_str()?;
                    Some(BinTarget {
                        name: name.to_string(),
                        path: path.to_string(),
                    })
                })
                .collect()
        })
        .unwrap_or_default();

    let test_targets = discover_test_targets(toml, pkg, manifest_dir);

    // Parse features
    let features: BTreeMap<String, Vec<String>> = toml
        .get("features")
        .and_then(|v| v.as_table())
        .map(|table| {
            table
                .iter()
                .map(|(k, v)| (k.clone(), toml_str_array(Some(v))))
                .collect()
        })
        .unwrap_or_default();

    // Parse dependencies
    let dependencies = parse_manifest_deps(toml.get("dependencies"), workspace_deps);
    let build_dependencies = parse_manifest_deps(toml.get("build-dependencies"), workspace_deps);
    let dev_dependencies = parse_manifest_deps(toml.get("dev-dependencies"), workspace_deps);

    // Also parse target-specific deps and merge into the main lists.
    let (mut all_deps, mut all_build_deps, mut all_dev_deps) =
        (dependencies, build_dependencies, dev_dependencies);
    if let Some(targets) = toml.get("target").and_then(|v| v.as_table()) {
        for (target_spec, target_table) in targets {
            let parse = |key: &str, out: &mut Vec<ManifestDep>| {
                let mut deps = parse_manifest_deps(target_table.get(key), workspace_deps);
                for d in &mut deps {
                    d.target = Some(target_spec.clone());
                }
                out.extend(deps);
            };
            parse("dependencies", &mut all_deps);
            parse("build-dependencies", &mut all_build_deps);
            parse("dev-dependencies", &mut all_dev_deps);
        }
    }

    Ok(WorkspaceMember {
        name,
        version,
        version_is_inherited,
        manifest_dir: manifest_dir.to_string_lossy().to_string(),
        dependencies: all_deps,
        build_dependencies: all_build_deps,
        dev_dependencies: all_dev_deps,
        features,
        edition,
        links,
        proc_macro,
        build_script,
        lib_path,
        lib_name,
        lib_crate_types,
        bin_targets,
        test_targets,
        authors,
    })
}

/// Cargo's integration-test target autodiscovery (`autotests` on:
/// `tests/*.rs`, `tests/<dir>/main.rs`) merged with `[[test]]` entries;
/// an explicit entry with `test = false` is dropped, and one whose name
/// matches a discovered target overrides it.
fn discover_test_targets(
    toml: &toml::Value,
    pkg: &toml::Value,
    manifest_dir: &Path,
) -> Vec<TestTarget> {
    let mut by_name: BTreeMap<String, TestTarget> = BTreeMap::new();
    let autotests = pkg
        .get("autotests")
        .and_then(|v| v.as_bool())
        .unwrap_or(true);
    let entries = if autotests {
        std::fs::read_dir(manifest_dir.join("tests")).ok()
    } else {
        None
    };
    for e in entries.into_iter().flatten().flatten() {
        let path = e.path();
        let Some(fname) = path.file_name().and_then(|n| n.to_str()) else {
            continue;
        };
        let target = if fname.ends_with(".rs") && path.is_file() {
            Some((fname.trim_end_matches(".rs"), format!("tests/{fname}")))
        } else if path.join("main.rs").is_file() {
            Some((fname, format!("tests/{fname}/main.rs")))
        } else {
            None
        };
        if let Some((name, path)) = target {
            by_name.insert(
                name.to_string(),
                TestTarget {
                    name: name.to_string(),
                    path,
                    harness: true,
                },
            );
        }
    }
    for item in toml
        .get("test")
        .and_then(|v| v.as_array())
        .into_iter()
        .flatten()
    {
        let Some(name) = item.get("name").and_then(|v| v.as_str()) else {
            continue;
        };
        if item.get("test").and_then(|v| v.as_bool()) == Some(false) {
            by_name.remove(name);
            continue;
        }
        let discovered = by_name.remove(name);
        let path = item
            .get("path")
            .and_then(|v| v.as_str())
            .map(String::from)
            .or_else(|| discovered.as_ref().map(|d| d.path.clone()))
            .unwrap_or_else(|| format!("tests/{name}.rs"));
        by_name.insert(
            name.to_string(),
            TestTarget {
                name: name.to_string(),
                path,
                harness: item
                    .get("harness")
                    .and_then(|v| v.as_bool())
                    .unwrap_or(true),
            },
        );
    }
    by_name.into_values().collect()
}

/// Parse a `[dependencies]` table from Cargo.toml.
///
/// `workspace_deps` is the root's `[workspace.dependencies]` table.
/// A member entry of the form `foo = { workspace = true }` inherits
/// version/default-features/features/package from there. The member can
/// add features (appended) and set optional; it cannot reinstate
/// default-features once the workspace turned them off.
fn parse_manifest_deps(
    deps: Option<&toml::Value>,
    workspace_deps: &HashMap<String, ManifestDep>,
) -> Vec<ManifestDep> {
    let Some(table) = deps.and_then(|v| v.as_table()) else {
        return Vec::new();
    };

    table
        .iter()
        .map(|(name, val)| match val {
            toml::Value::String(version) => ManifestDep {
                name: name.clone(),
                package: None,
                version_req: Some(version.clone()),
                optional: false,
                default_features: true,
                features: Vec::new(),
                target: None,
                path: None,
            },
            toml::Value::Table(t) => {
                let path = t.get("path").and_then(|v| v.as_str()).map(String::from);
                let package = t.get("package").and_then(|v| v.as_str()).map(String::from);
                let version_req = t.get("version").and_then(|v| v.as_str()).map(String::from);
                let optional = t.get("optional").and_then(|v| v.as_bool()).unwrap_or(false);
                let member_default_features = t
                    .get("default-features")
                    .or_else(|| t.get("default_features"))
                    .and_then(|v| v.as_bool());
                let member_features = toml_str_array(t.get("features"));

                // `workspace = true` — inherit from root. Per cargo's
                // `inner_dependency_inherit_with` (src/cargo/util/toml/mod.rs):
                // version/package from workspace only; features appended;
                // optional from member only; default-features merged below.
                if t.get("workspace").and_then(|v| v.as_bool()) == Some(true) {
                    if let Some(ws) = workspace_deps.get(name) {
                        let mut features = ws.features.clone();
                        features.extend(member_features);

                        // Member can only WIDEN defaults, never narrow
                        // (`inner_dependency_inherit_with`): member=false is
                        // ignored (warn; hard error in edition 2024).
                        let default_features = match member_default_features {
                            Some(true) => true,
                            Some(false) | None => ws.default_features,
                        };

                        return ManifestDep {
                            name: name.clone(),
                            package: ws.package.clone(),
                            version_req: ws.version_req.clone(),
                            optional,
                            default_features,
                            features,
                            target: None,
                            // Already anchored to the workspace root, so the
                            // path_deps walk finds vendored crates that aren't
                            // also [workspace].members.
                            path: ws.path.clone(),
                        };
                    }
                    // workspace = true but no entry — cargo errors. We
                    // fall through to treat it as a bare dep so the
                    // lockfile lookup can still proceed.
                }

                ManifestDep {
                    name: name.clone(),
                    package,
                    version_req,
                    optional,
                    default_features: member_default_features.unwrap_or(true),
                    features: member_features,
                    target: None,
                    path,
                }
            }
            _ => ManifestDep {
                name: name.clone(),
                package: None,
                version_req: None,
                optional: false,
                default_features: true,
                features: Vec::new(),
                target: None,
                path: None,
            },
        })
        .collect()
}

/// Extract a TOML array of strings, or empty if absent/wrong type.
fn toml_str_array(value: Option<&toml::Value>) -> Vec<String> {
    value
        .and_then(|v| v.as_array())
        .into_iter()
        .flatten()
        .filter_map(|v| v.as_str().map(String::from))
        .collect()
}

/// A git checkout scanned for Cargo packages. One checkout may host many
/// crates (workspace) — gitoxide ships ~36 `gix-*` crates from one repo.
/// We parse each member's manifest into the same `WorkspaceMember` shape
/// the local-workspace path uses so dep resolution is shared.
pub(super) struct GitCheckout {
    root: PathBuf,
    /// The root package and the root workspace's members. Only the fields
    /// `resolve_member_deps` reads are meaningful; `manifest_dir` is the absolute
    /// path within the checkout (used to derive `sub_path`).
    members: Vec<WorkspaceMember>,
    /// Every other manifest in the checkout that can be a package's.
    others: Vec<OtherManifest>,
}

/// A manifest somewhere in a checkout, and what it says of its package as far
/// as that is written out in it. `None`: it can be any.
#[derive(PartialEq, Eq, PartialOrd, Ord)]
struct OtherManifest {
    dir: PathBuf,
    name: Option<String>,
    version: Option<String>,
}

impl GitCheckout {
    pub(super) fn scan(root: &Path) -> Result<Self, String> {
        let root_toml = read_toml(root, &root.join("Cargo.toml"))
            .map_err(|e| format!("git checkout {}: {e}", root.display()))?;
        let workspace_table = root_toml.get("workspace");
        let (workspace_deps, ws_pkg) = parse_workspace_tables(workspace_table, root);

        let mut members = Vec::new();
        let mut push = |toml: &toml::Value, dir: &Path| -> Result<(), String> {
            if let Some(pkg) = toml.get("package") {
                members.push(parse_member_manifest(
                    toml,
                    pkg,
                    dir,
                    &workspace_deps,
                    &ws_pkg,
                )?);
            }
            Ok(())
        };

        // Root may itself be a package (non-virtual workspace, or no
        // workspace at all).
        push(&root_toml, root)?;

        let member_globs = workspace_table
            .and_then(|w| w.get("members"))
            .and_then(|m| m.as_array());
        for glob_str in member_globs
            .into_iter()
            .flatten()
            .filter_map(|v| v.as_str())
        {
            for member_dir in expand_glob(root, glob_str) {
                let manifest = member_dir.join("Cargo.toml");
                let Some(toml) = read_toml_if_any(root, &manifest)? else {
                    continue;
                };
                push(&toml, &member_dir)?;
            }
        }

        // Cargo looks for a git dependency's package beyond what the workspace
        // lists. Where it looks, in which order, and which manifests it rejects
        // is not re-enacted here. Every manifest in every real directory counts,
        // also where cargo may never look, unless it plainly cannot be a package's.
        let real = |dir: &Path| dir.canonicalize().unwrap_or_else(|_| dir.to_path_buf());
        // `members` can list one directory more than once (".", "crates/*").
        let mut member_dirs: HashSet<PathBuf> = HashSet::new();
        members.retain(|m| member_dirs.insert(real(Path::new(&m.manifest_dir))));
        // A root manifest with no package has been read, and need not be again.
        if root_toml.get("project").is_none() {
            member_dirs.insert(real(root));
        }
        let mut others = Vec::new();
        let any = |dir: &Path| OtherManifest {
            dir: dir.to_path_buf(),
            name: None,
            version: None,
        };
        // No link is followed, so each directory's real path is known without asking.
        let real_root = real(root);
        let mut dirs = vec![PathBuf::new()];
        while let Some(from_root) = dirs.pop() {
            let dir = normalize_path(&root.join(&from_root));
            for entry in std::fs::read_dir(&dir).into_iter().flatten().flatten() {
                let Ok(kind) = entry.file_type() else {
                    continue;
                };
                if kind.is_dir() {
                    dirs.push(from_root.join(entry.file_name()));
                }
                if kind.is_dir()
                    || entry.file_name() != "Cargo.toml"
                    || member_dirs.contains(&real_root.join(&from_root))
                {
                    continue;
                }
                let text = match read_in_tree(root, &entry.path()) {
                    Ok(text) => text,
                    // Out of the checkout or to nowhere, a link may lead somewhere
                    // else in cargo's own copy.
                    Err(_) if kind.is_symlink() => {
                        others.push(any(&dir));
                        continue;
                    }
                    // What is not UTF-8 is no manifest for cargo either.
                    Err(_) => continue,
                };
                match parse_toml::<toml::Value>(&text, "") {
                    Ok(toml) => {
                        // Cargo still reads the table's old name, [project].
                        if let Some(pkg) = toml.get("package").or_else(|| toml.get("project")) {
                            let str_at = |key| Some(pkg.get(key)?.as_str()?.to_string());
                            others.push(OtherManifest {
                                dir: dir.clone(),
                                name: str_at("name"),
                                version: match pkg.get("version") {
                                    None => Some("0.0.0".to_string()),
                                    Some(_) => str_at("version"),
                                },
                            });
                        }
                    }
                    // Cargo takes some TOML that does not fit a `toml::Value`.
                    Err(_) if toml::de::DeTable::parse(&text).is_ok() => others.push(any(&dir)),
                    Err(_) => {}
                }
            }
        }
        others.sort();

        Ok(Self {
            root: root.to_path_buf(),
            members,
            others,
        })
    }

    /// The member with that name and version, if no other manifest in the
    /// checkout can be that package's. If one can, cargo may have taken it: that
    /// is an error, not a guess. `source` is what to call the checkout's origin.
    pub(super) fn find(
        &self,
        name: &str,
        version: &str,
        source: &str,
    ) -> Result<&WorkspaceMember, String> {
        let mut members = self
            .members
            .iter()
            .filter(|m| m.name == name && m.may_be_at(version));
        let found = members.next();
        let other = members.next().map(|m| PathBuf::from(&m.manifest_dir));
        let other = other.or_else(|| {
            let can_be_it = |m: &&OtherManifest| {
                m.name.as_ref().is_none_or(|n| n == name)
                    && (m.version.as_ref()).is_none_or(|v| same_version(v, version))
            };
            self.others.iter().find(can_be_it).map(|m| m.dir.clone())
        });
        match (found, other) {
            (Some(one), Some(other)) => Err(format!(
                "git checkout {}: the manifests in {} and in {} could both be {name} \
                 {version}. Where cargo looks in a repository is not worked out here, so any \
                 other Cargo.toml counts. Remove or rename one of them in the repository, or pass \
                 `metadata` (README, \"Explicit metadata\"), which records cargo's choice.",
                self.root.display(),
                one.manifest_dir,
                other.display(),
            )),
            (Some(found), None) => Ok(found),
            (None, _) => Err(format!(
                "package {name} {version} not found in git checkout {} ({source}), at its root or \
                 among the members of a workspace there. If cargo finds it elsewhere in the \
                 repository, pass `metadata` (README, \"Explicit metadata\"), which records where.",
                self.root.display(),
            )),
        }
    }
}

/// Lexically normalize a path: collapse `.` and `..` without touching the
/// filesystem. Like Go's `path.Clean`. We need `ws/devdep/../inner` →
/// `ws/inner` so it textually prefixes `workspace_root` for relPath
/// extraction, but `canonicalize()` would also resolve symlinks and may
/// diverge from the (non-canonical) `workspace_root` string the Nix side
/// prefix-strips against.
fn normalize_path(p: &Path) -> PathBuf {
    use std::path::Component;
    let mut out = PathBuf::new();
    for c in p.components() {
        match c {
            Component::ParentDir => {
                if !out.pop() {
                    out.push(c);
                }
            }
            Component::CurDir => {}
            other => out.push(other),
        }
    }
    out
}

/// Expand a `[workspace].members` glob into directories that contain a
/// `Cargo.toml`.
///
/// Cargo accepts arbitrary `glob`-crate patterns; this matches what real
/// workspaces use — `crates/*`, partial-segment wildcards (`serde_*`),
/// and recursive `crates/**`. `?`/`[..]` are treated as literals: rare,
/// and the `Cargo.toml` filter makes a false negative harmless. `/` and
/// `\` both separate components so Windows-style patterns parse.
fn expand_glob(base: &Path, pattern: &str) -> Vec<PathBuf> {
    fn matches(pat: &str, name: &str) -> bool {
        if !pat.contains('*') {
            return pat == name;
        }
        // Linear-scan wildcard match: first part is a prefix, last a
        // suffix, the rest must appear in order.
        let parts: Vec<&str> = pat.split('*').collect();
        let (first, rest) = parts.split_first().unwrap();
        let (last, mids) = rest.split_last().unwrap();
        let Some(mut s) = name.strip_prefix(first) else {
            return false;
        };
        for m in mids {
            match s.find(m) {
                Some(i) => s = &s[i + m.len()..],
                None => return false,
            }
        }
        s.ends_with(last)
    }

    fn subdirs(dir: &Path) -> impl Iterator<Item = PathBuf> + '_ {
        std::fs::read_dir(dir)
            .into_iter()
            .flatten()
            .flatten()
            .filter(|e| e.file_type().is_ok_and(|t| t.is_dir()))
            .map(|e| e.path())
    }

    fn walk(dir: &Path, segs: &[&str], out: &mut Vec<PathBuf>) {
        match segs {
            [] => {
                if dir.join("Cargo.toml").exists() {
                    out.push(dir.to_path_buf());
                }
            }
            ["**", rest @ ..] => {
                walk(dir, rest, out); // `**` matches zero segments
                for sub in subdirs(dir) {
                    walk(&sub, segs, out); // keep `**` consuming
                }
            }
            [seg, rest @ ..] if seg.contains('*') => {
                for sub in subdirs(dir) {
                    if sub
                        .file_name()
                        .and_then(|n| n.to_str())
                        .is_some_and(|n| matches(seg, n))
                    {
                        walk(&sub, rest, out);
                    }
                }
            }
            [seg, rest @ ..] => walk(&dir.join(seg), rest, out),
        }
    }

    // Like cargo, fold `dir/..` away by its text, even if `dir` is a link.
    let mut segs: Vec<&str> = Vec::new();
    for seg in pattern.split(['/', '\\']).filter(|s| !s.is_empty()) {
        if seg == ".." {
            while segs.last() == Some(&".") {
                segs.pop();
            }
            if segs.last().is_some_and(|last| *last != "..") {
                segs.pop();
                continue;
            }
        }
        segs.push(seg);
    }
    let mut out = Vec::new();
    walk(base, &segs, &mut out);
    out.sort();
    out.dedup();
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tree_of_a_relative_workspace() {
        assert_eq!(tree_of(Path::new(""), Path::new("m")), Path::new(""));
        assert_eq!(tree_of(Path::new(""), Path::new("../m")), Path::new("../m"));
    }

    #[test]
    fn expand_glob_literal() {
        let tmp = std::env::temp_dir().join("cargo-nix-test-glob");
        let member = tmp.join("foo");
        let _ = std::fs::create_dir_all(&member);
        std::fs::write(member.join("Cargo.toml"), "[package]\nname = \"foo\"\n").ok();

        let result = expand_glob(&tmp, "foo");
        assert_eq!(result.len(), 1);
        assert_eq!(result[0], member);

        let _ = std::fs::remove_dir_all(&tmp);
    }

    /// Test-target discovery mirrors cargo: `tests/*.rs` and
    /// `tests/<dir>/main.rs` autodiscovered unless `autotests = false`,
    /// explicit `[[test]]` entries always, `test = false` dropped.
    #[test]
    fn parse_member_discovers_test_targets_like_cargo() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path();
        std::fs::create_dir_all(dir.join("src")).unwrap();
        std::fs::write(dir.join("src/lib.rs"), "").unwrap();
        std::fs::create_dir_all(dir.join("tests/multi")).unwrap();
        std::fs::write(dir.join("tests/flat.rs"), "").unwrap();
        std::fs::write(dir.join("tests/multi/main.rs"), "").unwrap();
        // A helper module dir without main.rs and a non-.rs file are ignored.
        std::fs::create_dir_all(dir.join("tests/common")).unwrap();
        std::fs::write(dir.join("tests/common/mod.rs"), "").unwrap();
        std::fs::write(dir.join("tests/data.txt"), "").unwrap();
        std::fs::create_dir_all(dir.join("t")).unwrap();
        std::fs::write(dir.join("t/explicit.rs"), "").unwrap();
        std::fs::write(dir.join("t/off.rs"), "").unwrap();
        std::fs::write(
            dir.join("Cargo.toml"),
            r#"
            [package]
            name = "p"
            version = "0.1.0"

            [[test]]
            name = "explicit"
            path = "t/explicit.rs"
            harness = false

            [[test]]
            name = "off"
            path = "t/off.rs"
            test = false
            "#,
        )
        .unwrap();
        let ws = parse_workspace(dir, false).unwrap();
        let root = ws.root_package.expect("root package");
        let mut got: Vec<(String, String, bool)> = root
            .test_targets
            .iter()
            .map(|t| (t.name.clone(), t.path.clone(), t.harness))
            .collect();
        got.sort();
        assert_eq!(
            got,
            vec![
                ("explicit".into(), "t/explicit.rs".into(), false),
                ("flat".into(), "tests/flat.rs".into(), true),
                ("multi".into(), "tests/multi/main.rs".into(), true),
            ]
        );

        // autotests = false keeps only the explicit table entries.
        std::fs::write(
            dir.join("Cargo.toml"),
            r#"
            [package]
            name = "p"
            version = "0.1.0"
            autotests = false

            [[test]]
            name = "explicit"
            path = "t/explicit.rs"
            "#,
        )
        .unwrap();
        let ws = parse_workspace(dir, false).unwrap();
        let names: Vec<String> = ws
            .root_package
            .unwrap()
            .test_targets
            .into_iter()
            .map(|t| t.name)
            .collect();
        assert_eq!(names, vec!["explicit".to_string()]);
    }

    /// An excluded crate matching `crates/*` must not become a member —
    /// its Cargo.toml may not even parse (vendored fixtures, generated
    /// code), and a name collision with a registry dep would misclassify
    /// the registry dep.
    #[test]
    fn parse_workspace_honours_exclude() {
        let tmp = tempfile::tempdir().unwrap();
        let mk = |rel: &str, name: &str| {
            let dir = tmp.path().join(rel);
            std::fs::create_dir_all(&dir).unwrap();
            std::fs::write(
                dir.join("Cargo.toml"),
                format!("[package]\nname = \"{name}\"\nversion = \"0.1.0\"\n"),
            )
            .unwrap();
        };
        mk("crates/a", "a");
        mk("crates/b", "b");
        mk("crates/excluded", "excluded");
        std::fs::write(
            tmp.path().join("Cargo.toml"),
            r#"
            [workspace]
            members = ["crates/*"]
            exclude = ["crates/excluded"]
            "#,
        )
        .unwrap();
        let ws = parse_workspace(tmp.path(), false).unwrap();
        let names: Vec<&str> = ws.members.iter().map(|m| m.name.as_str()).collect();
        assert!(names.contains(&"a"), "members = {names:?}");
        assert!(names.contains(&"b"), "members = {names:?}");
        assert!(
            !names.contains(&"excluded"),
            "[workspace].exclude must drop crates/excluded; members = {names:?}"
        );
    }

    /// A `[workspace.dependencies]` path dep referenced only via
    /// `workspace = true` must still be discovered by the path_deps walk
    /// even if it isn't also a `[workspace].members` entry.
    #[test]
    fn parse_workspace_inherits_path_dep_path() {
        let tmp = tempfile::tempdir().unwrap();
        std::fs::write(
            tmp.path().join("Cargo.toml"),
            r#"
            [workspace]
            members = ["app"]
            [workspace.dependencies]
            vendored = { path = "vendor/vendored" }
            "#,
        )
        .unwrap();
        let mk = |rel: &str, body: &str| {
            let dir = tmp.path().join(rel);
            std::fs::create_dir_all(&dir).unwrap();
            std::fs::write(dir.join("Cargo.toml"), body).unwrap();
        };
        // Member inherits via workspace = true; no direct path edge.
        mk(
            "app",
            "[package]\nname = \"app\"\nversion = \"0.1.0\"\n\
             [dependencies]\nvendored = { workspace = true }\n",
        );
        // Vendored crate is NOT in [workspace].members.
        mk(
            "vendor/vendored",
            "[package]\nname = \"vendored\"\nversion = \"0.1.0\"\n",
        );
        let ws = parse_workspace(tmp.path(), false).unwrap();
        assert!(
            ws.path_deps.iter().any(|m| m.name == "vendored"),
            "inherited path dep must be discoverable; path_deps = {:?}",
            ws.path_deps.iter().map(|m| &m.name).collect::<Vec<_>>()
        );
    }

    /// Patterns past `prefix/*` (`serde_*`, `tokio-*`, `crates/**`) must
    /// not silently produce an empty member set.
    #[test]
    fn expand_glob_partial_and_recursive() {
        let tmp = tempfile::tempdir().unwrap();
        let mk = |rel: &str| {
            let dir = tmp.path().join(rel);
            std::fs::create_dir_all(&dir).unwrap();
            std::fs::write(dir.join("Cargo.toml"), "[package]\nname = \"x\"\n").unwrap();
            dir
        };
        let foo_a = mk("crates/foo-a");
        let foo_b = mk("crates/foo-b");
        let _bar = mk("crates/bar"); // must NOT match `foo-*`
        let mut got = expand_glob(tmp.path(), "crates/foo-*");
        got.sort();
        assert_eq!(got, vec![foo_a.clone(), foo_b.clone()]);

        let nested = mk("crates/nested/deep");
        let mut got = expand_glob(tmp.path(), "crates/**");
        got.sort();
        assert!(
            got.contains(&foo_a) && got.contains(&foo_b) && got.contains(&nested),
            "crates/** must recurse, got {got:?}"
        );
    }

    /// Cargo's `TomlTarget::proc_macro()` checks three spellings — a
    /// member using any of them must not become a regular lib.
    #[test]
    fn parse_member_proc_macro_aliases() {
        let probe = |toml_str: &str| {
            let toml: toml::Value = toml::from_str(toml_str).unwrap();
            let pkg = toml.get("package").unwrap();
            parse_member_manifest(
                &toml,
                pkg,
                Path::new("/nonexistent"),
                &HashMap::new(),
                &WorkspacePackage::default(),
            )
            .unwrap()
            .proc_macro
        };
        assert!(probe(
            "[package]\nname = \"a\"\nversion = \"0.1.0\"\n[lib]\nproc-macro = true\n"
        ));
        assert!(probe(
            "[package]\nname = \"a\"\nversion = \"0.1.0\"\n[lib]\nproc_macro = true\n"
        ));
        assert!(probe(
            "[package]\nname = \"a\"\nversion = \"0.1.0\"\n[lib]\ncrate-type = [\"proc-macro\"]\n"
        ));
        assert!(!probe(
            "[package]\nname = \"a\"\nversion = \"0.1.0\"\n[lib]\ncrate-type = [\"cdylib\"]\n"
        ));
        assert!(!probe("[package]\nname = \"a\"\nversion = \"0.1.0\"\n"));
    }

    #[test]
    fn parse_member_uses_cargo_edition_defaults_and_inheritance() {
        let probe = |package_fields: &str, workspace_edition: Option<&str>| {
            let toml: toml::Value = toml::from_str(&format!(
                "[package]\nname = \"a\"\nversion = \"0.1.0\"\n{package_fields}\n"
            ))
            .unwrap();
            let pkg = toml.get("package").unwrap();
            parse_member_manifest(
                &toml,
                pkg,
                Path::new("/nonexistent"),
                &HashMap::new(),
                &WorkspacePackage {
                    edition: workspace_edition.map(String::from),
                    version: None,
                },
            )
            .unwrap()
            .edition
        };

        assert_eq!(probe("", None), "2015");
        assert_eq!(probe("edition = \"2021\"", None), "2021");
        assert_eq!(probe("edition.workspace = true", Some("2024")), "2024");
    }

    #[test]
    fn parse_manifest_deps_string_version() {
        let toml: toml::Value = toml::from_str(
            r#"
            [dependencies]
            serde = "1.0"
            "#,
        )
        .unwrap();
        let deps = parse_manifest_deps(toml.get("dependencies"), &HashMap::new());
        assert_eq!(deps.len(), 1);
        assert_eq!(deps[0].name, "serde");
        assert_eq!(deps[0].version_req, Some("1.0".into()));
        assert!(!deps[0].optional);
    }

    #[test]
    fn parse_manifest_deps_table_form() {
        let toml: toml::Value = toml::from_str(
            r#"
            [dependencies]
            tokio-rustls = { package = "tokio-rustls", version = "0.26", optional = true, default-features = false, features = ["ring"] }
            "#,
        )
        .unwrap();
        let deps = parse_manifest_deps(toml.get("dependencies"), &HashMap::new());
        assert_eq!(deps.len(), 1);
        assert_eq!(deps[0].name, "tokio-rustls");
        assert!(deps[0].optional);
        assert!(!deps[0].default_features);
        assert_eq!(deps[0].features, vec!["ring"]);
    }

    /// `foo = { workspace = true }` inherits version/package/default-features/
    /// features from [workspace.dependencies]. Member features append;
    /// optional comes from member only. Real-world: a workspace root
    /// declares aws-sdk-s3 with default-features=false to avoid the
    /// sigv4a → p256/ring chain; members inherit that.
    #[test]
    fn workspace_inheritance_basic() {
        let ws_deps: HashMap<String, ManifestDep> = parse_manifest_deps(
            Some(
                &toml::from_str(
                    r#"
                    aws-sdk-s3 = { version = "1.82", default-features = false, features = ["rt-tokio"] }
                    renamed = { package = "actual", version = "2" }
                    "#,
                )
                .unwrap(),
            ),
            &HashMap::new(),
        )
        .into_iter()
        .map(|d| (d.name.clone(), d))
        .collect();

        let member: toml::Value = toml::from_str(
            r#"
            [dependencies]
            aws-sdk-s3 = { workspace = true, features = ["extra"] }
            renamed = { workspace = true, optional = true }
            "#,
        )
        .unwrap();
        let deps = parse_manifest_deps(member.get("dependencies"), &ws_deps);

        let s3 = deps.iter().find(|d| d.name == "aws-sdk-s3").unwrap();
        assert!(!s3.default_features, "inherited false must stick");
        assert_eq!(s3.version_req, Some("1.82".into()));
        assert!(s3.features.contains(&"rt-tokio".to_string()));
        assert!(s3.features.contains(&"extra".to_string()));

        let renamed = deps.iter().find(|d| d.name == "renamed").unwrap();
        assert_eq!(renamed.package, Some("actual".into()));
        assert!(renamed.optional);
    }

    /// Cargo's actual default-features merge (src/cargo/util/toml/mod.rs
    /// inner_dependency_inherit_with): member can WIDEN but not narrow.
    /// (member=true, ws=false) → true. (member=false, ws=true) → true,
    /// member ignored with a warning (hard error in edition 2024).
    #[test]
    fn workspace_inheritance_default_features_merge() {
        let ws_deps: HashMap<String, ManifestDep> = parse_manifest_deps(
            Some(
                &toml::from_str(
                    r#"
                    ws-off = { version = "1", default-features = false }
                    ws-on  = { version = "1" }
                    "#,
                )
                .unwrap(),
            ),
            &HashMap::new(),
        )
        .into_iter()
        .map(|d| (d.name.clone(), d))
        .collect();

        let probe = |toml_str: &str| {
            parse_manifest_deps(
                toml::from_str::<toml::Value>(toml_str)
                    .unwrap()
                    .get("dependencies"),
                &ws_deps,
            )
            .pop()
            .unwrap()
            .default_features
        };
        // ws=false, member silent → false (the sigv4a case)
        assert!(!probe("[dependencies]\nws-off = { workspace = true }\n"));
        // ws=false, member=true → true (re-enable)
        assert!(probe(
            "[dependencies]\nws-off = { workspace = true, default-features = true }\n"
        ));
        // ws=true, member=false → true (member ignored per cargo)
        assert!(probe(
            "[dependencies]\nws-on = { workspace = true, default-features = false }\n"
        ));
    }

    /// 2024 or later".
    ///
    /// These fields cannot be fixed at build time by build-rust-crate:
    /// the workspace root Cargo.toml is not in the sandbox. Must be
    /// eval-time.
    #[test]
    fn workspace_package_inheritance() {
        let ws_pkg = WorkspacePackage {
            edition: Some("2024".into()),
            version: Some("7.7.7".into()),
        };

        // edition.workspace = true — must inherit 2024
        let toml: toml::Value = toml::from_str(
            r#"
            [package]
            name = "member-crate"
            edition.workspace = true
            version.workspace = true
            "#,
        )
        .unwrap();
        let pkg = toml.get("package").unwrap();
        let member =
            parse_member_manifest(&toml, pkg, Path::new("/tmp"), &HashMap::new(), &ws_pkg).unwrap();
        assert_eq!(
            member.edition, "2024",
            "edition.workspace=true must inherit"
        );
        assert_eq!(
            member.version, "7.7.7",
            "version.workspace=true must inherit"
        );

        // Explicit edition wins over workspace
        let toml: toml::Value = toml::from_str(
            r#"
            [package]
            name = "legacy-member"
            edition = "2018"
            version = "0.1.0"
            "#,
        )
        .unwrap();
        let pkg = toml.get("package").unwrap();
        let member =
            parse_member_manifest(&toml, pkg, Path::new("/tmp"), &HashMap::new(), &ws_pkg).unwrap();
        assert_eq!(
            member.edition, "2018",
            "explicit edition overrides workspace"
        );
        assert_eq!(member.version, "0.1.0");

        // edition.workspace = true with no [workspace.package].edition →
        // cargo errors. We fall back to 2021 (least surprising).
        let empty_ws = WorkspacePackage::default();
        let toml: toml::Value = toml::from_str(
            r#"
            [package]
            name = "orphan"
            edition.workspace = true
            "#,
        )
        .unwrap();
        let pkg = toml.get("package").unwrap();
        let member =
            parse_member_manifest(&toml, pkg, Path::new("/tmp"), &HashMap::new(), &empty_ws)
                .unwrap();
        assert_eq!(
            member.edition, "2021",
            "missing workspace.package.edition falls back to 2021"
        );
    }
}
