// Copyright 2026 Anthropic, PBC
// SPDX-License-Identifier: Apache-2.0

//! Bad input comes back through the C entry point as an error. A panic there
//! would abort the evaluator.

use std::ffi::{CStr, CString};
use std::io::{Read, Write};

use cargo_nix_plugin_core::ffi::{free_string, resolve_cargo_workspace};
use serde_json::json;

/// The error from resolving a workspace that locks one crate from a registry.
fn resolve_error(source: &str) -> String {
    let tmp = tempfile::tempdir().unwrap();
    let manifest = tmp.path().join("Cargo.toml");
    std::fs::write(&manifest, "[workspace]").unwrap();
    let lock = format!(
        "[[package]]\nname = 'leaf'\nversion = '1.0.0'\nsource = '{source}'\nchecksum = '{}'",
        "0".repeat(64)
    );
    std::fs::write(tmp.path().join("Cargo.lock"), lock).unwrap();
    let input = json!({
        "manifestPath": manifest,
        "cargoHome": tmp.path().join("home"),
        "target": {
            "name": "x86_64-unknown-linux-gnu", "os": "linux", "arch": "x86_64",
            "vendor": "unknown", "env": "gnu", "family": ["unix"], "pointer_width": "64",
            "endian": "little", "unix": true, "windows": false,
        },
    });
    let input = CString::new(input.to_string()).unwrap();
    let (mut out, mut err) = (std::ptr::null_mut(), std::ptr::null_mut());
    unsafe {
        let code = resolve_cargo_workspace(input.as_ptr(), &mut out, &mut err);
        assert_eq!(code, 1);
        let message = CStr::from_ptr(err).to_string_lossy().into_owned();
        free_string(err);
        message
    }
}

#[test]
fn a_registry_url_that_is_not_valid_is_an_error() {
    let err = resolve_error("sparse+http://127.0.0.1:1/a b/");
    assert!(err.contains("invalid uri character"), "{err}");
}

#[test]
fn an_index_requirement_that_is_not_semver_is_an_error() {
    let entry = json!({
        "name": "leaf", "vers": "1.0.0", "cksum": "0".repeat(64), "features": {},
        "deps": [{
            "name": "dep", "req": "not semver", "features": [],
            "optional": false, "default_features": true,
        }],
    })
    .to_string();
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let address = listener.local_addr().unwrap();
    std::thread::spawn(move || {
        for mut stream in listener.incoming().flatten() {
            let _ = stream.read(&mut [0u8; 4096]);
            let _ = write!(
                stream,
                "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{entry}",
                entry.len()
            );
        }
    });

    let err = resolve_error(&format!("sparse+http://{address}/"));
    assert!(err.contains("is not valid semver"), "{err}");
}
