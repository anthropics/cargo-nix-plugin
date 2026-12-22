// Copyright 2026 Anthropic, PBC
// SPDX-License-Identifier: Apache-2.0

//! Parse Cargo.lock for sha256 checksums and convert hex to SRI format.

use base64::{engine::general_purpose::STANDARD, Engine};
use serde::{de::DeserializeOwned, Deserialize};
use std::collections::{HashMap, HashSet};
use std::fmt::Display;
use std::path::{Path, PathBuf};

/// Parsed lockfile checksums: (name, version) -> SRI hash
pub type LockfileHashes = HashMap<(String, String), String>;

#[derive(Deserialize)]
struct CargoLock {
    package: Vec<LockPackage>,
}

#[derive(Deserialize)]
struct LockPackage {
    name: String,
    version: String,
    #[serde(default)]
    checksum: Option<String>,
}

/// Like `toml::from_str`, but the error carries position and message only, never a line of the file.
pub(crate) fn parse_toml<T: DeserializeOwned>(s: &str, what: impl Display) -> Result<T, String> {
    toml::from_str(s).map_err(|e| {
        let at = e.span().map_or_else(String::new, |span| {
            let before = &s.as_bytes()[..span.start.min(s.len())];
            let line = 1 + before.iter().filter(|&&b| b == b'\n').count();
            let tail = before.rsplit(|&b| b == b'\n').next().unwrap_or(before);
            let col = 1 + String::from_utf8_lossy(tail).chars().count();
            format!(" at line {line}, column {col}")
        });
        format!(
            "Failed to parse {what}: TOML parse error{at}: {}",
            e.message()
        )
    })
}

/// Read `path`, a manifest or lockfile of the source tree at `root`, unless
/// its real path lies outside that tree.
///
/// The tree's author decides what is in it, links included, and these reads
/// are not held to the paths that the evaluation itself may read. The refusal
/// has `ErrorKind::Other`, which the standard library gives to no error of
/// its own.
pub(crate) fn read_in_tree(root: &Path, path: &Path) -> std::io::Result<String> {
    let real = path.canonicalize()?;
    if !real.starts_with(canonical_dir(root)?) {
        return Err(std::io::Error::other(format!(
            "its real path is outside {}, and only files inside that are read",
            root.display()
        )));
    }
    std::fs::read_to_string(real)
}

/// `dir` canonicalized, where an empty path is the working directory.
pub(crate) fn canonical_dir(dir: &Path) -> std::io::Result<PathBuf> {
    Path::new(".").join(dir).canonicalize()
}

/// The source tree that a workspace or path dependency at `dir` is part of:
/// the whole store object if it is in the nix store, else `dir` itself.
pub(crate) fn source_tree(dir: &Path) -> PathBuf {
    let store_object = canonical_dir(dir).ok().and_then(|real| {
        // The prefix is not fixed, as a chroot store has its own.
        real.ancestors()
            .find(|p| {
                p.parent().is_some_and(|store| store.ends_with("nix/store"))
                    && p.file_name()
                        .is_some_and(|name| name.as_encoded_bytes().get(32) == Some(&b'-'))
            })
            .map(Path::to_path_buf)
    });
    store_object.unwrap_or_else(|| dir.to_path_buf())
}

/// Parse a Cargo.lock string and extract checksums by (name, version),
/// converting hex sha256 to SRI format.
///
/// Package ids and checksums go by name and version, without the source. A
/// lockfile with one name and version from two sources is therefore an
/// error: one of the two would be built in the other's place.
pub fn parse_lockfile(cargo_lock: &str) -> Result<LockfileHashes, String> {
    let lock: CargoLock = parse_toml(cargo_lock, "Cargo.lock")?;
    let mut hashes = LockfileHashes::new();
    let mut seen = HashSet::new();
    for pkg in &lock.package {
        if !seen.insert((&pkg.name, &pkg.version)) {
            return Err(format!(
                "Cargo.lock has {0} {1} more than once. Packages are told apart here by name and \
                 version, not by source, so one {0} would be built in the other's place. Take \
                 both from one source, which a [patch] section can do, or give one of them \
                 another version. A [replace] section always locks both: use [patch] instead.",
                pkg.name, pkg.version
            ));
        }
        if let Some(checksum) = &pkg.checksum {
            if !checksum.is_empty() && checksum != "<none>" {
                let sri = hex_to_sri(checksum).ok_or_else(|| {
                    format!(
                        "Failed to parse Cargo.lock: checksum for {} {} is not a hex sha256",
                        pkg.name, pkg.version
                    )
                })?;
                hashes.insert((pkg.name.clone(), pkg.version.clone()), sri);
            }
        }
    }
    Ok(hashes)
}

/// Convert a hex-encoded sha256 to SRI format (sha256-<base64>).
/// None unless `hex` is an even-length hex string.
pub fn hex_to_sri(hex: &str) -> Option<String> {
    let bytes = (0..hex.len())
        .step_by(2)
        .map(|i| u8::from_str_radix(hex.get(i..i + 2)?, 16).ok())
        .collect::<Option<Vec<u8>>>()?;
    Some(format!("sha256-{}", STANDARD.encode(&bytes)))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hex_to_sri_known_value() {
        let sri =
            hex_to_sri("087113bd50d9adce24850eed5d0476c7d199d532fce8fab5173650331e09033a").unwrap();
        assert_eq!(sri, "sha256-CHETvVDZrc4khQ7tXQR2x9GZ1TL86Pq1FzZQMx4JAzo=");
    }

    #[test]
    fn hex_to_sri_all_zeros() {
        let sri =
            hex_to_sri("0000000000000000000000000000000000000000000000000000000000000000").unwrap();
        assert_eq!(sri, "sha256-AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA=");
    }

    #[test]
    fn parse_lockfile_extracts_known_checksums() {
        let lock = r#"
version = 4

[[package]]
name = "abnf"
version = "0.13.0"
source = "registry+https://github.com/rust-lang/crates.io-index"
checksum = "087113bd50d9adce24850eed5d0476c7d199d532fce8fab5173650331e09033a"
dependencies = [
 "abnf-core",
]

[[package]]
name = "serde"
version = "1.0.210"
source = "registry+https://github.com/rust-lang/crates.io-index"
checksum = "c8e3592472072e6e22e0a54d5904d9febf8508f65fb8552499a1abc7d1078c3a"
"#;
        let hashes = parse_lockfile(lock).unwrap();
        assert_eq!(
            hashes.get(&("abnf".to_string(), "0.13.0".to_string())),
            Some(&"sha256-CHETvVDZrc4khQ7tXQR2x9GZ1TL86Pq1FzZQMx4JAzo=".to_string())
        );
        assert!(hashes.contains_key(&("serde".to_string(), "1.0.210".to_string())));
    }

    #[test]
    fn parse_lockfile_local_crates_have_no_entry() {
        let lock = r#"
version = 4

[[package]]
name = "my-local-crate"
version = "0.1.0"
dependencies = [
 "serde",
]

[[package]]
name = "serde"
version = "1.0.210"
source = "registry+https://github.com/rust-lang/crates.io-index"
checksum = "c8e3592472072e6e22e0a54d5904d9febf8508f65fb8552499a1abc7d1078c3a"
"#;
        let hashes = parse_lockfile(lock).unwrap();
        assert!(!hashes.contains_key(&("my-local-crate".to_string(), "0.1.0".to_string())));
        assert!(hashes.contains_key(&("serde".to_string(), "1.0.210".to_string())));
    }

    #[test]
    fn parse_lockfile_v3_format() {
        let lock = r#"
version = 3

[[package]]
name = "itoa"
version = "1.0.11"
source = "registry+https://github.com/rust-lang/crates.io-index"
checksum = "49f1f14873335454500d59611f1cf4a4b0f786f9ac11f4312a78e4cf2566695b"
"#;
        let hashes = parse_lockfile(lock).unwrap();
        assert!(hashes.contains_key(&("itoa".to_string(), "1.0.11".to_string())));
    }

    #[test]
    fn parse_lockfile_torture_workspace() {
        let lock = include_str!("../tests/fixtures/Cargo.lock");
        let hashes = parse_lockfile(lock).unwrap();
        assert!(
            hashes.len() > 1500,
            "expected many checksums, got {}",
            hashes.len()
        );
        assert!(hashes.contains_key(&("abnf".to_string(), "0.13.0".to_string())));
        assert!(!hashes.contains_key(&("internal-crate-001".to_string(), "0.1.0".to_string())));
    }

    #[test]
    fn an_empty_root_is_the_working_directory() {
        // Tests run in the package's directory.
        assert!(read_in_tree(Path::new(""), Path::new("Cargo.toml")).is_ok());
    }

    #[test]
    fn parse_lockfile_refuses_one_name_and_version_from_two_sources() {
        let package = |version: &str, source: &str| {
            format!("[[package]]\nname = \"leaf\"\nversion = \"{version}\"\n{source}\n")
        };
        let crates_io = "source = \"registry+https://github.com/rust-lang/crates.io-index\"";
        let private = "source = \"registry+https://registry.example/index\"";
        let fork = "source = \"git+https://git.example/fork/leaf#0123abcd\"";

        for (one, other) in [("", crates_io), (private, crates_io), (crates_io, fork)] {
            let err =
                parse_lockfile(&(package("1.0.0", one) + &package("1.0.0", other))).unwrap_err();
            assert!(
                err.starts_with("Cargo.lock has leaf 1.0.0 more than once"),
                "{err}"
            );
            assert!(!err.contains(".example"), "{err}");
        }
        // Two versions are two ids.
        parse_lockfile(&(package("1.0.0", crates_io) + &package("1.1.0", fork))).unwrap();
    }

    #[test]
    fn parse_lockfile_rejects_bad_input() {
        let err = parse_lockfile("MARKER is not a lockfile").unwrap_err();
        assert!(
            err.contains("line 1, column") && !err.contains("MARKER"),
            "{err}"
        );
        assert!(hex_to_sri("abc").is_none());
        let lock = "[[package]]\nname = \"a\"\nversion = \"1.0.0\"\nchecksum = \"zz\"\n";
        assert!(parse_lockfile(lock).is_err());
    }
}
