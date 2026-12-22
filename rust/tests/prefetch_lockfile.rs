// Copyright 2026 Anthropic, PBC
// SPDX-License-Identifier: Apache-2.0

//! `cargo-nix-prefetch` reads a workspace's lockfile as the resolver does.

use std::path::Path;
use std::process::Command;

/// Run the tool in a directory, and return whether it succeeded and its stderr.
fn prefetch(dir: &Path, args: &[&str]) -> (bool, String) {
    let out = Command::new(env!("CARGO_BIN_EXE_cargo-nix-prefetch"))
        .current_dir(dir)
        .env("CARGO_HOME", dir.join("home"))
        .args(args)
        .output()
        .unwrap();
    (out.status.success(), String::from_utf8(out.stderr).unwrap())
}

#[test]
fn a_parse_error_does_not_quote_the_lockfile() {
    let tmp = tempfile::tempdir().unwrap();
    std::fs::write(tmp.path().join("Cargo.lock"), "password s3cret").unwrap();

    let (ok, err) = prefetch(tmp.path(), &[]);
    assert!(!ok && err.contains("line 1, column"), "{err}");
    assert!(!err.contains("s3cret"), "{err}");
}

#[test]
fn a_link_out_of_the_workspace_is_read_only_if_the_user_names_it() {
    let tmp = tempfile::tempdir().unwrap();
    let ws = tmp.path().join("ws");
    std::fs::create_dir(&ws).unwrap();
    std::fs::write(tmp.path().join("outside"), "version = 4").unwrap();
    std::os::unix::fs::symlink("../outside", ws.join("Cargo.lock")).unwrap();

    let (ok, err) = prefetch(&ws, &[]);
    assert!(!ok && err.contains("its real path is outside"), "{err}");

    let (ok, err) = prefetch(&ws, &["--lockfile", "../outside"]);
    assert!(ok, "{err}");
}
