// Copyright 2026 Anthropic, PBC
// SPDX-License-Identifier: Apache-2.0

//! Read cargo's `[source]` replacement configuration so the lockfile
//! resolver hits the same registry mirror that `cargo` itself would.
//!
//! Cargo's source-replacement mechanism is documented at
//! <https://doc.rust-lang.org/cargo/reference/source-replacement.html>.
//! The shape we care about is:
//!
//! ```toml
//! [source.crates-io]
//! replace-with = "mirror"
//!
//! [source.mirror]
//! registry = "sparse+https://artifactory.example/api/cargo/crates/index/"
//! ```
//!
//! We follow the `replace-with` chain (cargo allows multiple hops) and
//! return the terminal source's `registry` URL. Only sparse/HTTP
//! registries are useful here — `local-registry` / `directory` / `git`
//! replacements are returned as-is and the caller decides what to do.
//!
//! A registry other than crates.io can be replaced the same way, by a
//! `[source.<any name>]` table whose `registry` is that registry's index URL:
//!
//! ```toml
//! [source.internal]
//! registry = "sparse+https://registry.example/index/"
//! replace-with = "internal-mirror"
//! ```

use std::path::Path;

/// Result of resolving a `[source.<name>]` replacement chain.
#[derive(Debug, PartialEq, Eq)]
pub enum SourceReplacement {
    /// Read crates.io's index: for crates-io's own chain, nothing replaces
    /// it ([`crates_io_replacement`] also says so of a chain that cannot be
    /// followed); for another registry's chain, it reached crates-io.
    None,
    /// Replaced with a registry at this index URL (may or may not have
    /// the `sparse+` prefix; caller normalizes).
    Registry(String),
    /// Replaced with a non-registry source (local-registry, directory,
    /// git). We can't fetch sparse-index metadata from these, but
    /// surfacing the kind lets callers produce a useful error.
    Unsupported { kind: &'static str },
    /// The chain cannot be followed to its end; cargo would stop with an
    /// error.
    Broken(BrokenChain),
}

/// Where a chain cannot be followed. It keeps the table's name and none of the
/// table's URLs. A name can itself be a URL, so a warning prints it through
/// `shown` in registry.rs.
#[derive(Debug, PartialEq, Eq)]
pub struct BrokenChain {
    /// The `[source.<table>]` table at fault.
    pub table: String,
    /// What is wrong with it, worded to follow the table's name.
    pub problem: &'static str,
}

/// Enumerate every `.cargo/config.toml` cargo would read, nearest (which
/// wins) first: walking up from `start`, then `$CARGO_HOME`. Callers
/// resolving crates-io take the first hit, but yielding *all* of them means
/// a workspace-local config without a `[source]` section doesn't shadow a
/// mirror configured in `$CARGO_HOME/config.toml`.
///
/// The legacy extensionless `.cargo/config` (deprecated since 1.39,
/// hard-warned since 1.79) is intentionally not consulted.
pub fn find_configs(start: &Path, cargo_home: &Path) -> Vec<std::path::PathBuf> {
    let mut out = Vec::new();
    // (the cargo home's file can also be an ancestor's: list it once, where it is nearer)
    let mut push_if_file = |p: std::path::PathBuf| {
        if !out.contains(&p) && p.is_file() {
            out.push(p);
        }
    };
    // Cargo walks env::current_dir() (always absolute) up to "/". A relative
    // `start` would bottom out at "" instead — Path::parent() doesn't know
    // about cwd — so absolutize first to get the same ancestor coverage.
    let start_abs = std::path::absolute(start).unwrap_or_else(|_| start.to_path_buf());
    let mut dir = Some(start_abs.as_path());
    while let Some(d) = dir {
        push_if_file(d.join(".cargo").join("config.toml"));
        dir = d.parent();
    }
    push_if_file(cargo_home.join("config.toml"));
    out
}

/// Parse a cargo config TOML string and resolve where `crates-io` is
/// redirected to, following `replace-with` chains. Also honours
/// `[registries.crates-io] index = "..."`, the config-file twin of
/// `$CARGO_REGISTRIES_CRATES_IO_INDEX`.
///
/// `env` is consulted for `CARGO_REGISTRIES_<NAME>_INDEX` overrides.
/// Threading it through (rather than reading `std::env::var` inline)
/// keeps this pure for tests and lets callers snapshot env once, the
/// way cargo's `GlobalContext` does.
pub fn crates_io_replacement(
    config: &str,
    env: &impl Fn(&str) -> Option<String>,
) -> SourceReplacement {
    let Ok(doc) = toml::from_str::<toml::Value>(config) else {
        return SourceReplacement::None;
    };

    // `[source.crates-io] replace-with` takes precedence over
    // `[registries.crates-io] index` in cargo, so resolve sources first.
    match resolve_source_chain(&doc, env, "crates-io") {
        // Count a chain that cannot be followed as no replacement, so that
        // discovery goes on to the next config file rather than failing.
        Some(SourceReplacement::Broken(_)) => return SourceReplacement::None,
        Some(r) => return r,
        None => {}
    }

    if let Some(url) = registry_index(&doc, "crates-io", env) {
        return SourceReplacement::Registry(url);
    }

    SourceReplacement::None
}

/// Look up `registries.<name>.index`, honouring cargo's
/// `$CARGO_REGISTRIES_<NAME>_INDEX` env override. The env key is
/// derived the way cargo's `ConfigKey::push` does it: hyphens become
/// underscores, then ASCII-uppercase.
fn registry_index(
    doc: &toml::Value,
    name: &str,
    env: &impl Fn(&str) -> Option<String>,
) -> Option<String> {
    let env_key = format!(
        "CARGO_REGISTRIES_{}_INDEX",
        name.replace('-', "_").to_uppercase()
    );
    if let Some(v) = env(&env_key).filter(|s| !s.is_empty()) {
        return Some(v);
    }
    doc.get("registries")
        .and_then(|r| r.get(name))
        .and_then(|c| c.get("index"))
        .and_then(|v| v.as_str())
        .map(str::to_owned)
}

/// How many sources a `replace-with` chain may run through.
const MAX_CHAIN: usize = 16;

/// The keys that make a `[source]` table something other than a registry.
const OTHER_KINDS: [&str; 3] = ["local-registry", "directory", "git"];

/// Resolve the `replace-with` chain that begins at `[source.<start>]`.
/// Returns `None` (rather than `SourceReplacement::None`) when no
/// `[source.<start>]` is configured at all, so that for crates-io the
/// caller can fall through to `[registries.crates-io]`.
fn resolve_source_chain(
    doc: &toml::Value,
    env: &impl Fn(&str) -> Option<String>,
    start: &str,
) -> Option<SourceReplacement> {
    let sources = doc.get("source").and_then(|s| s.as_table());
    let broken = |table: &str, problem| {
        Some(SourceReplacement::Broken(BrokenChain {
            table: table.to_owned(),
            problem,
        }))
    };

    // Follow the replace-with chain from `start`; `from` is the table
    // that named `current`. Cap the length so that a long chain stays
    // cheap to check for loops.
    let mut seen: Vec<&str> = Vec::new();
    let (mut from, mut current) = (start, start);
    loop {
        if seen.contains(&current) {
            let problem = "has a replace-with that leads back to an earlier source (a loop)";
            return broken(from, problem);
        }
        if seen.len() == MAX_CHAIN {
            let problem = "has a replace-with that makes the chain longer than 16 sources, \
                           the most cargo-nix follows";
            return broken(from, problem);
        }
        seen.push(current);
        // A chain from another registry stops at crates-io, without following
        // crates-io's own replace-with: the caller reads the crates.io index
        // it has already resolved.
        if current == "crates-io" && start != "crates-io" {
            return Some(SourceReplacement::None);
        }
        let Some(src) = sources
            .and_then(|s| s.get(current))
            .and_then(|s| s.as_table())
        else {
            // Chain points at a name with no `[source.<name>]` table.
            // `start` itself missing means "this config says nothing
            // about it". For any other name, do what cargo's
            // `SourceConfigMap::load` does and treat it as an
            // alt-registry name: resolve `registries.<name>.index`
            // (with the `CARGO_REGISTRIES_<NAME>_INDEX` env override).
            if current == start {
                return None;
            }
            let problem =
                "has a replace-with that names no [source] table and no [registries] index";
            return match registry_index(doc, current, env) {
                Some(url) => Some(SourceReplacement::Registry(url)),
                None => broken(from, problem),
            };
        };
        match src.get("replace-with") {
            Some(toml::Value::String(next)) => {
                (from, current) = (current, next);
                continue;
            }
            Some(_) => return broken(current, "has a replace-with that is not a string"),
            None => {}
        }
        // Terminal source. `start` itself with no replace-with means
        // "not replaced" — but it *is* a statement, so for crates-io
        // don't fall through to [registries].
        if current == start {
            return Some(SourceReplacement::None);
        }
        // These kinds are checked before `registry`: cargo refuses a table that
        // sets `registry` and one of them (merging two files can make such a
        // table), so it must not be read as a registry.
        for kind in OTHER_KINDS {
            if src.get(kind).is_some() {
                return Some(SourceReplacement::Unsupported { kind });
            }
        }
        if let Some(url) = src.get("registry").and_then(|v| v.as_str()) {
            return Some(SourceReplacement::Registry(url.to_string()));
        }
        let problem = "has no registry, directory, local-registry or git key";
        return broken(current, problem);
    }
}

/// Convenience: search every applicable config file (nearest first) and
/// return the first one that expresses a crates.io replacement.
///
/// Stopping at the first *hit* (rather than the first *file*) is what
/// makes this match cargo's merge semantics for our purposes: a
/// workspace-local `.cargo/config.toml` that only sets `[build]` no
/// longer shadows a mirror in `$CARGO_HOME/config.toml`.
pub fn discover_crates_io_replacement(
    workspace_root: &Path,
    cargo_home: &Path,
    env: &impl Fn(&str) -> Option<String>,
) -> SourceReplacement {
    for path in find_configs(workspace_root, cargo_home) {
        let Ok(s) = std::fs::read_to_string(&path) else {
            continue;
        };
        match crates_io_replacement(&s, env) {
            SourceReplacement::None => continue,
            hit => return hit,
        }
    }
    SourceReplacement::None
}

/// A `[source.<name>]` table, other than crates-io's, that names a
/// registry's index and replaces it.
#[derive(Debug, PartialEq, Eq)]
pub struct ReplacedRegistry {
    /// The table's name.
    pub name: String,
    /// Its `registry`: the index being replaced, as written.
    pub index: String,
    /// Where its `replace-with` chain ends.
    pub with: SourceReplacement,
}

/// Every [`ReplacedRegistry`] in `doc`. A replaced source that is not a
/// registry (such as a git source that `cargo vendor` replaces) is skipped.
pub fn registry_replacements(
    doc: &toml::Value,
    env: &impl Fn(&str) -> Option<String>,
) -> Vec<ReplacedRegistry> {
    let Some(sources) = doc.get("source").and_then(|s| s.as_table()) else {
        return Vec::new();
    };
    let registry_of =
        |src: &toml::Value| Some(slashless(src.get("registry")?.as_str()?).to_owned());
    sources
        .iter()
        .filter(|(name, src)| *name != "crates-io" && src.get("replace-with").is_some())
        .filter_map(|(name, src)| {
            let index = src.get("registry")?.as_str()?.to_owned();
            let broken = |table: &str, problem| {
                SourceReplacement::Broken(BrokenChain {
                    table: table.to_owned(),
                    problem,
                })
            };
            // cargo refuses two tables that name one registry, whether or not both replace it.
            let twin = sources
                .iter()
                .find(|(other, table)| *other != name && registry_of(table) == registry_of(src));
            let with = if let Some((twin, _)) = twin {
                broken(twin, "names the same registry, which cargo refuses")
            } else if OTHER_KINDS.iter().any(|kind| src.get(kind).is_some()) {
                let problem = "sets registry and also directory, local-registry or git, \
                               which cargo refuses";
                broken(name, problem)
            } else {
                resolve_source_chain(doc, env, name)?
            };
            Some(ReplacedRegistry {
                name: name.clone(),
                index,
                with,
            })
        })
        .collect()
}

/// `url` less one trailing slash.
pub(crate) fn slashless(url: &str) -> &str {
    url.strip_suffix('/').unwrap_or(url)
}

/// `over` merged onto `base`: tables key by key, `over`'s value winning
/// for anything else. (cargo joins arrays; nothing read here is one.)
fn merge_config(base: &mut toml::Value, over: toml::Value) {
    match (base, over) {
        (toml::Value::Table(base), toml::Value::Table(over)) => {
            for (key, value) in over {
                match base.get_mut(&key) {
                    Some(slot) => merge_config(slot, value),
                    None => {
                        base.insert(key, value);
                    }
                }
            }
        }
        (slot, value) => *slot = value,
    }
}

/// [`registry_replacements`] over every applicable config file, merged as
/// cargo merges them (the nearer file wins), so a chain may begin in one
/// file and end in another. A file that is not valid TOML is skipped, with
/// a warning (here alone, so that crates-io's discovery does not repeat it).
pub fn discover_registry_replacements(
    workspace_root: &Path,
    cargo_home: &Path,
    env: &impl Fn(&str) -> Option<String>,
) -> Vec<ReplacedRegistry> {
    let mut merged = toml::Value::Table(Default::default());
    for path in find_configs(workspace_root, cargo_home).into_iter().rev() {
        let Ok(text) = std::fs::read_to_string(&path) else {
            continue;
        };
        match toml::from_str(&text) {
            Ok(doc) => merge_config(&mut merged, doc),
            Err(_) => eprintln!(
                "cargo-nix: warning: ignoring {}, which is not valid TOML",
                path.display()
            ),
        }
    }
    registry_replacements(&merged, env)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Env lookup that always misses.
    fn no_env(_: &str) -> Option<String> {
        None
    }

    fn crates_io_replacement(cfg: &str) -> SourceReplacement {
        super::crates_io_replacement(cfg, &no_env)
    }

    #[test]
    fn no_source_section() {
        assert_eq!(crates_io_replacement(""), SourceReplacement::None);
        assert_eq!(
            crates_io_replacement("[build]\njobs = 4\n"),
            SourceReplacement::None
        );
    }

    #[test]
    fn simple_mirror() {
        let cfg = r#"
            [source.crates-io]
            replace-with = "mirror"
            [source.mirror]
            registry = "sparse+https://mirror.example/index/"
        "#;
        assert_eq!(
            crates_io_replacement(cfg),
            SourceReplacement::Registry("sparse+https://mirror.example/index/".into())
        );
    }

    #[test]
    fn chained_replace_with() {
        let cfg = r#"
            [source.crates-io]
            replace-with = "a"
            [source.a]
            replace-with = "b"
            [source.b]
            registry = "https://b.example/"
        "#;
        assert_eq!(
            crates_io_replacement(cfg),
            SourceReplacement::Registry("https://b.example/".into())
        );
    }

    #[test]
    fn vendored_directory_is_unsupported() {
        let cfg = r#"
            [source.crates-io]
            replace-with = "vendored"
            [source.vendored]
            directory = "vendor"
        "#;
        assert_eq!(
            crates_io_replacement(cfg),
            SourceReplacement::Unsupported { kind: "directory" }
        );
    }

    #[test]
    fn dangling_replace_with() {
        let cfg = r#"
            [source.crates-io]
            replace-with = "missing"
        "#;
        assert_eq!(crates_io_replacement(cfg), SourceReplacement::None);
    }

    /// Regression: cargo accepts `replace-with = "<name>"` where
    /// `<name>` is defined under `[registries]` rather than `[source]`
    /// (`SourceConfigMap::load` falls back to `SourceId::alt_registry`).
    /// We previously treated that as a dangling hop and fell through to
    /// upstream crates.io.
    #[test]
    fn replace_with_falls_through_to_registries_table() {
        let cfg = r#"
            [source.crates-io]
            replace-with = "artifactory"
            [registries.artifactory]
            index = "sparse+https://artifactory.example/api/cargo/crates-io/index/"
        "#;
        assert_eq!(
            crates_io_replacement(cfg),
            SourceReplacement::Registry(
                "sparse+https://artifactory.example/api/cargo/crates-io/index/".into()
            )
        );
    }

    /// `CARGO_REGISTRIES_<NAME>_INDEX` overrides `[registries.<name>].index`
    /// — same precedence cargo's config layer applies. The env key uses
    /// cargo's hyphen→underscore + uppercase mapping.
    #[test]
    fn replace_with_registries_honours_env_override() {
        let cfg = r#"
            [source.crates-io]
            replace-with = "my-mirror"
            [registries.my-mirror]
            index = "sparse+https://wrong.example/"
        "#;
        let env = |k: &str| {
            (k == "CARGO_REGISTRIES_MY_MIRROR_INDEX")
                .then(|| "sparse+https://right.example/".to_string())
        };
        assert_eq!(
            super::crates_io_replacement(cfg, &env),
            SourceReplacement::Registry("sparse+https://right.example/".into())
        );
    }

    /// The env override applies even when the `[registries.<name>]`
    /// table is absent entirely — cargo's `get_registry_index` reads
    /// `registries.<name>.index` through the unified config layer, so
    /// `CARGO_REGISTRIES_<NAME>_INDEX` alone is enough to define it.
    #[test]
    fn replace_with_env_only_registry() {
        let cfg = r#"
            [source.crates-io]
            replace-with = "artifactory"
        "#;
        let env = |k: &str| {
            (k == "CARGO_REGISTRIES_ARTIFACTORY_INDEX")
                .then(|| "sparse+http://mirror.local:8080/index/".to_string())
        };
        assert_eq!(
            super::crates_io_replacement(cfg, &env),
            SourceReplacement::Registry("sparse+http://mirror.local:8080/index/".into())
        );
    }

    #[test]
    fn cycle_terminates() {
        let cfg = r#"
            [source.crates-io]
            replace-with = "a"
            [source.a]
            replace-with = "crates-io"
        "#;
        // Just assert it doesn't hang; result is None.
        assert_eq!(crates_io_replacement(cfg), SourceReplacement::None);
    }

    #[test]
    fn registries_crates_io_index() {
        let cfg = r#"
            [registries.crates-io]
            index = "sparse+https://mirror.example/"
        "#;
        assert_eq!(
            crates_io_replacement(cfg),
            SourceReplacement::Registry("sparse+https://mirror.example/".into())
        );
    }

    #[test]
    fn source_replace_with_beats_registries_index() {
        let cfg = r#"
            [registries.crates-io]
            index = "sparse+https://wrong.example/"
            [source.crates-io]
            replace-with = "m"
            [source.m]
            registry = "sparse+https://right.example/"
        "#;
        assert_eq!(
            crates_io_replacement(cfg),
            SourceReplacement::Registry("sparse+https://right.example/".into())
        );
    }

    #[test]
    fn find_configs_walks_up_and_includes_cargo_home() {
        let tmp = tempdir();
        let nested = tmp.join("a/b/c");
        std::fs::create_dir_all(&nested).unwrap();
        std::fs::create_dir_all(tmp.join(".cargo")).unwrap();
        std::fs::write(tmp.join(".cargo/config.toml"), "").unwrap();

        let home = tempdir();
        std::fs::write(home.join("config.toml"), "").unwrap();

        let found = find_configs(&nested, &home);
        // The walk-up may also pick up `.cargo/config.toml` files from
        // ancestors outside our tempdir (e.g. the cargo vendoring config
        // that nixpkgs' cargoSetupHook writes at /build/.cargo). Assert
        // only on what we control: both expected entries present, in
        // order, with the workspace-local one first.
        let ws_cfg = tmp.join(".cargo/config.toml");
        let home_cfg = home.join("config.toml");
        let pos = |p: &std::path::Path| found.iter().position(|f| f == p).unwrap();
        assert_eq!(found.first(), Some(&ws_cfg), "found = {found:?}");
        assert!(pos(&ws_cfg) < pos(&home_cfg), "found = {found:?}");
    }

    /// Regression: a workspace-local config without a [source] section
    /// must not shadow a mirror configured further out.
    ///
    /// We can't rely on `$CARGO_HOME/config.toml` here because the
    /// walk-up to `/` may encounter unrelated configs first (the nix
    /// build sandbox places one at `/build/.cargo`). Instead we put the
    /// mirror one level *above* the workspace — still found by walk-up,
    /// still proves the "skip files that say nothing" behaviour.
    #[test]
    fn discover_skips_configs_without_source() {
        let tmp = tempdir();
        let ws = tmp.join("outer/ws");
        std::fs::create_dir_all(ws.join(".cargo")).unwrap();
        std::fs::write(ws.join(".cargo/config.toml"), "[build]\njobs = 4\n").unwrap();

        let outer = tmp.join("outer");
        std::fs::create_dir_all(outer.join(".cargo")).unwrap();
        std::fs::write(
            outer.join(".cargo/config.toml"),
            r#"
                [source.crates-io]
                replace-with = "m"
                [source.m]
                registry = "sparse+https://mirror.example/"
            "#,
        )
        .unwrap();

        assert_eq!(
            discover_crates_io_replacement(&ws, Path::new("/nonexistent-cargo-home"), &no_env),
            SourceReplacement::Registry("sparse+https://mirror.example/".into())
        );
    }

    const OWN: &str = "sparse+https://registry.example/index/";
    const HOP: &str = "sparse+https://hop.example/index/";
    const MIRROR: &str = "sparse+https://mirror.example/index/";

    fn mirror() -> SourceReplacement {
        SourceReplacement::Registry(MIRROR.to_owned())
    }

    fn broken(table: &str, problem: &'static str) -> SourceReplacement {
        SourceReplacement::Broken(BrokenChain {
            table: table.to_owned(),
            problem,
        })
    }

    /// Each replaced registry's index and where its chain ends.
    fn pairs(replaced: Vec<ReplacedRegistry>) -> Vec<(String, SourceReplacement)> {
        replaced.into_iter().map(|r| (r.index, r.with)).collect()
    }

    #[test]
    fn other_registries_replace_with() {
        let own = format!("[source.own]\nregistry = \"{OWN}\"\n");
        let mirror_source = format!("[source.mirror]\nregistry = \"{MIRROR}\"\n");
        // [source.s1] to [source.s<n>], each replaced with the next, the last with mirror
        let hops = |n: usize| -> String {
            (1..=n)
                .map(|i| match i == n {
                    true => format!("[source.s{i}]\nreplace-with = \"mirror\"\n"),
                    false => format!("[source.s{i}]\nreplace-with = \"s{}\"\n", i + 1),
                })
                .collect()
        };
        for (case, config, expected) in [
            (
                "ends at a [source] table",
                format!("{own}replace-with = \"mirror\"\n{mirror_source}"),
                vec![(OWN, mirror())],
            ),
            (
                "ends at a [registries] entry",
                format!("{own}replace-with = \"mirror\"\n[registries.mirror]\nindex = \"{MIRROR}\"\n"),
                vec![(OWN, mirror())],
            ),
            (
                "two hops: the registry between them is replaced too",
                format!("{own}replace-with = \"hop\"\n[source.hop]\nregistry = \"{HOP}\"\nreplace-with = \"mirror\"\n{mirror_source}"),
                vec![(HOP, mirror()), (OWN, mirror())],
            ),
            ("not replaced", format!("{own}{mirror_source}"), vec![]),
            (
                "crates-io's own table is not listed",
                format!("[source.crates-io]\nreplace-with = \"mirror\"\n{mirror_source}"),
                vec![],
            ),
            (
                "cargo vendor's git source is no registry",
                "[source.\"git+https://git.example/x\"]\ngit = \"https://git.example/x\"\nreplace-with = \"vendored\"\n[source.vendored]\ndirectory = \"vendor\"\n".to_owned(),
                vec![],
            ),
            (
                "ends at a table with both registry and directory (merged files can give one)",
                format!("{own}replace-with = \"mirror\"\n{mirror_source}directory = \"vendor\"\n"),
                vec![(OWN, SourceReplacement::Unsupported { kind: "directory" })],
            ),
            (
                "begins at such a table",
                format!("{own}directory = \"vendor\"\nreplace-with = \"mirror\"\n{mirror_source}"),
                vec![(
                    OWN,
                    broken(
                        "own",
                        "sets registry and also directory, local-registry or git, which cargo refuses",
                    ),
                )],
            ),
            (
                "another table names the same registry, replaced or not",
                format!("{own}replace-with = \"mirror\"\n{mirror_source}[source.twin]\nregistry = \"sparse+https://registry.example/index\"\n"),
                vec![(OWN, broken("twin", "names the same registry, which cargo refuses"))],
            ),
            (
                "stops at crates-io, whatever replaces that",
                format!("{own}replace-with = \"crates-io\"\n[source.crates-io]\nreplace-with = \"mirror\"\n{mirror_source}"),
                vec![(OWN, SourceReplacement::None)],
            ),
            (
                "names nothing",
                format!("{own}replace-with = \"missing\"\n"),
                vec![(
                    OWN,
                    broken(
                        "own",
                        "has a replace-with that names no [source] table and no [registries] index",
                    ),
                )],
            ),
            (
                "loops",
                format!("{own}replace-with = \"hop\"\n[source.hop]\nreplace-with = \"own\"\n"),
                vec![(
                    OWN,
                    broken(
                        "hop",
                        "has a replace-with that leads back to an earlier source (a loop)",
                    ),
                )],
            ),
            (
                "ends at a table with no location",
                format!("{own}replace-with = \"hop\"\n[source.hop]\n"),
                vec![(
                    OWN,
                    broken("hop", "has no registry, directory, local-registry or git key"),
                )],
            ),
            (
                "a replace-with that is not a string, at the start",
                format!("{own}replace-with = 1\n"),
                vec![(OWN, broken("own", "has a replace-with that is not a string"))],
            ),
            (
                "and further on",
                format!("{own}replace-with = \"hop\"\n[source.hop]\nregistry = \"{HOP}\"\nreplace-with = 1\n"),
                vec![
                    (HOP, broken("hop", "has a replace-with that is not a string")),
                    (OWN, broken("hop", "has a replace-with that is not a string")),
                ],
            ),
            (
                "16 sources are followed",
                format!("{own}replace-with = \"s1\"\n{}{mirror_source}", hops(14)),
                vec![(OWN, mirror())],
            ),
            (
                "17 are not",
                format!("{own}replace-with = \"s1\"\n{}{mirror_source}", hops(15)),
                vec![(
                    OWN,
                    broken(
                        "s15",
                        "has a replace-with that makes the chain longer than 16 sources, \
                         the most cargo-nix follows",
                    ),
                )],
            ),
        ] {
            let doc = toml::from_str(&config).unwrap();
            let expected: Vec<_> = expected
                .into_iter()
                .map(|(index, with)| (index.to_owned(), with))
                .collect();
            assert_eq!(pairs(registry_replacements(&doc, &|_| None)), expected, "{case}");
        }
    }

    #[test]
    fn crates_io_chain_that_cannot_be_followed_is_no_replacement() {
        for config in [
            "[source.crates-io]\nreplace-with = \"missing\"\n",
            "[source.crates-io]\nreplace-with = \"hop\"\n[source.hop]\nreplace-with = \"crates-io\"\n",
            "[source.crates-io]\nreplace-with = \"hop\"\n[source.hop]\n",
            "[source.crates-io]\nreplace-with = \"hop\"\n[source.hop]\nregistry = \"https://hop.example/\"\nreplace-with = 1\n",
        ] {
            assert_eq!(
                super::crates_io_replacement(config, &|_| None),
                SourceReplacement::None,
                "{config}"
            );
        }
    }

    #[test]
    fn find_configs_lists_a_cargo_home_above_the_workspace_once() {
        let tmp = tempfile::tempdir().unwrap();
        let home = tmp.path().join(".cargo");
        std::fs::create_dir_all(&home).unwrap();
        std::fs::create_dir_all(tmp.path().join("workspace")).unwrap();
        std::fs::write(home.join("config.toml"), "").unwrap();
        let found = find_configs(&tmp.path().join("workspace"), &home);
        let listed = found.iter().filter(|p| **p == home.join("config.toml"));
        assert_eq!(listed.count(), 1, "{found:?}");
    }

    #[test]
    fn discover_registry_replacements_merges_the_files() {
        let tmp = tempfile::tempdir().unwrap();
        let workspace = tmp.path().join("above/workspace");
        let write = |dir: &str, text: String| {
            std::fs::create_dir_all(tmp.path().join(dir)).unwrap();
            std::fs::write(tmp.path().join(dir).join("config.toml"), text).unwrap();
        };
        // The walk up continues past the temporary directory into the machine's own config
        // files: keep only OWN's entry, and use table names that no such file would.
        let discover = |env: &dyn Fn(&str) -> Option<String>| {
            let mut found =
                discover_registry_replacements(&workspace, &tmp.path().join("home"), &env);
            found.retain(|r| r.index == OWN);
            pairs(found)
        };

        // The chain begins above the workspace, where the walk up finds it though the
        // cargo home is elsewhere, and ends in the cargo home.
        write(
            "above/.cargo",
            format!("[source.test-own]\nregistry = \"{OWN}\"\nreplace-with = \"test-mirror\"\n"),
        );
        write(
            "home",
            format!("[registries.test-mirror]\nindex = \"{HOP}\"\n"),
        );
        let hop = SourceReplacement::Registry(HOP.to_owned());
        assert_eq!(discover(&|_| None), [(OWN.to_owned(), hop)]);

        // the nearer file's value wins
        write(
            "above/workspace/.cargo",
            format!("[registries.test-mirror]\nindex = \"{MIRROR}\"\n"),
        );
        assert_eq!(discover(&|_| None), [(OWN.to_owned(), mirror())]);

        // a file that is not TOML is passed over
        write("home", "not = [toml".to_owned());
        assert_eq!(discover(&|_| None), [(OWN.to_owned(), mirror())]);

        // the variable comes ahead of every file
        let from_env = "sparse+https://from-env.example/index/";
        let env =
            |k: &str| (k == "CARGO_REGISTRIES_TEST_MIRROR_INDEX").then(|| from_env.to_owned());
        let expected = SourceReplacement::Registry(from_env.to_owned());
        assert_eq!(discover(&env), [(OWN.to_owned(), expected)]);
    }

    fn tempdir() -> std::path::PathBuf {
        let p = std::env::temp_dir().join(format!(
            "cargo-nix-cfg-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&p).unwrap();
        p
    }
}
