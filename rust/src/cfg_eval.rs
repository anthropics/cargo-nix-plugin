// Copyright 2026 Anthropic, PBC
// SPDX-License-Identifier: Apache-2.0

//! Evaluate cfg() target expressions against a target description.

use cargo_platform::{Cfg, Ident, Platform};
use serde::{Deserialize, Serialize};

/// Description of a target platform for cfg() evaluation.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TargetDescription {
    pub name: String,
    pub os: String,
    pub arch: String,
    pub vendor: String,
    pub env: String,
    /// `target_abi` (e.g. `"eabihf"` for armv7-…-gnueabihf, `""` for most
    /// targets). rustc has emitted this since 1.78; cargo evaluates it for
    /// `[target.'cfg(target_abi = …)']`. Defaults to `""` for callers that
    /// predate the field.
    #[serde(default)]
    pub abi: String,
    pub family: Vec<String>,
    pub pointer_width: String,
    pub endian: String,
    pub unix: bool,
    pub windows: bool,
    /// Additional bare cfg names (e.g. `my_platform`) to set during
    /// `[target.'cfg(...)']` dependency resolution — equivalent to
    /// `RUSTFLAGS="--cfg foo"` at cargo-metadata time. Pair with passing the
    /// same `--cfg` via rustc opts so `#[cfg(foo)]` in source compiles too.
    #[serde(default)]
    pub extra_cfgs: Vec<String>,
}

/// Create a non-raw `Ident` from a string.
fn ident(name: &str) -> Ident {
    Ident {
        name: name.to_string(),
        raw: false,
    }
}

/// Build the list of `Cfg` values that rustc would report for this target.
pub fn target_cfgs(target: &TargetDescription) -> Vec<Cfg> {
    let mut cfgs = vec![
        Cfg::KeyPair(ident("target_os"), target.os.clone()),
        Cfg::KeyPair(ident("target_arch"), target.arch.clone()),
        Cfg::KeyPair(ident("target_vendor"), target.vendor.clone()),
        Cfg::KeyPair(ident("target_env"), target.env.clone()),
        Cfg::KeyPair(ident("target_pointer_width"), target.pointer_width.clone()),
        Cfg::KeyPair(ident("target_endian"), target.endian.clone()),
        Cfg::KeyPair(ident("target_abi"), target.abi.clone()),
    ];
    for fam in &target.family {
        cfgs.push(Cfg::KeyPair(ident("target_family"), fam.clone()));
    }
    if target.unix {
        cfgs.push(Cfg::Name(ident("unix")));
    }
    if target.windows {
        cfgs.push(Cfg::Name(ident("windows")));
    }
    let max_atomic = max_atomic_width(target);
    for width in ["8", "16", "32", "64", "128"] {
        if width.parse().is_ok_and(|w: u32| w <= max_atomic) {
            cfgs.push(Cfg::KeyPair(ident("target_has_atomic"), width.into()));
        }
        if max_atomic > 0 && width == target.pointer_width {
            cfgs.push(Cfg::KeyPair(ident("target_has_atomic"), "ptr".into()));
        }
    }
    for name in &target.extra_cfgs {
        cfgs.push(Cfg::Name(ident(name)));
    }
    cfgs
}

/// Widest atomic of the target in bits, 0 if it has none. Follows
/// `max_atomic_width` and `atomic_cas` in rustc's target specs.
fn max_atomic_width(target: &TargetDescription) -> u32 {
    let cpu = target.name.split('-').next().unwrap_or_default();
    let is_cpu = |prefixes: &[&str]| prefixes.iter().any(|p| cpu.starts_with(p));
    let pointer_width = target.pointer_width.parse().unwrap_or(0);

    match target.arch.as_str() {
        _ if ["mipsel-sony-psx", "xtensa-esp32s2-none-elf"].contains(&&*target.name) => 0,
        "avr" | "bpf" | "msp430" => 0,
        "aarch64" | "arm64ec" | "s390x" => 128,
        "x86_64" if target.windows || target.vendor == "apple" => 128,
        "x86" | "x86_64" | "wasm32" => 64,
        "arm" => {
            let is_old = is_cpu(&["armv4t", "armv5te", "thumbv4t", "thumbv5te", "thumbv6m"]);
            if is_old && target.name.contains("-none") {
                0
            } else if is_old
                || is_cpu(&["armv6k", "thumbv6", "thumbv7m", "thumbv7em", "thumbv8m"])
                || target.name == "arm-linux-androideabi"
            {
                32
            } else {
                64
            }
        }
        // RISC-V has atomics with the "a" extension, which "g" includes. Not by
        // `arch`, as lib/default.nix has no name for riscv32.
        _ => match (cpu.strip_prefix("riscv32")).or_else(|| cpu.strip_prefix("riscv64")) {
            Some(isa) if !isa.is_empty() && !isa.contains(['a', 'g']) => 0,
            _ => pointer_width,
        },
    }
}

/// Evaluate whether a Platform (cfg expression or named triple) matches the target.
pub fn matches_target(platform: &Platform, target: &TargetDescription) -> bool {
    let cfgs = target_cfgs(target);
    platform.matches(&target.name, &cfgs)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::str::FromStr;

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
    fn cfg_target_os_linux_matches() {
        let platform = Platform::from_str("cfg(target_os = \"linux\")").unwrap();
        assert!(matches_target(&platform, &linux_x86_64()));
    }

    #[test]
    fn cfg_windows_does_not_match_linux() {
        let platform = Platform::from_str("cfg(windows)").unwrap();
        assert!(!matches_target(&platform, &linux_x86_64()));
    }

    #[test]
    fn cfg_unix_matches_linux() {
        let platform = Platform::from_str("cfg(unix)").unwrap();
        assert!(matches_target(&platform, &linux_x86_64()));
    }

    #[test]
    fn cfg_all_matches() {
        let platform =
            Platform::from_str("cfg(all(target_os = \"linux\", target_arch = \"x86_64\"))")
                .unwrap();
        assert!(matches_target(&platform, &linux_x86_64()));
    }

    #[test]
    fn cfg_all_partial_mismatch() {
        let platform =
            Platform::from_str("cfg(all(target_os = \"linux\", target_arch = \"aarch64\"))")
                .unwrap();
        assert!(!matches_target(&platform, &linux_x86_64()));
    }

    #[test]
    fn cfg_any_matches() {
        let platform =
            Platform::from_str("cfg(any(target_os = \"windows\", target_os = \"linux\"))").unwrap();
        assert!(matches_target(&platform, &linux_x86_64()));
    }

    #[test]
    fn cfg_not_matches() {
        let platform = Platform::from_str("cfg(not(windows))").unwrap();
        assert!(matches_target(&platform, &linux_x86_64()));
    }

    #[test]
    fn cfg_not_does_not_match() {
        let platform = Platform::from_str("cfg(not(unix))").unwrap();
        assert!(!matches_target(&platform, &linux_x86_64()));
    }

    #[test]
    fn bare_target_triple_matches() {
        let platform = Platform::from_str("x86_64-unknown-linux-gnu").unwrap();
        assert!(matches_target(&platform, &linux_x86_64()));
    }

    #[test]
    fn bare_target_triple_does_not_match() {
        let platform = Platform::from_str("aarch64-linux-android").unwrap();
        assert!(!matches_target(&platform, &linux_x86_64()));
    }

    #[test]
    fn cfg_target_env_gnu() {
        let platform = Platform::from_str("cfg(target_env = \"gnu\")").unwrap();
        assert!(matches_target(&platform, &linux_x86_64()));
    }

    #[test]
    fn cfg_target_pointer_width() {
        let platform = Platform::from_str("cfg(target_pointer_width = \"64\")").unwrap();
        assert!(matches_target(&platform, &linux_x86_64()));
    }

    #[test]
    fn cfg_target_endian() {
        let platform = Platform::from_str("cfg(target_endian = \"little\")").unwrap();
        assert!(matches_target(&platform, &linux_x86_64()));
    }

    #[test]
    fn cfg_target_vendor() {
        let platform = Platform::from_str("cfg(target_vendor = \"unknown\")").unwrap();
        assert!(matches_target(&platform, &linux_x86_64()));
    }

    #[test]
    fn extra_cfg_matches() {
        let target = TargetDescription {
            extra_cfgs: vec!["my_platform".to_string()],
            ..linux_x86_64()
        };
        let platform = Platform::from_str("cfg(my_platform)").unwrap();
        assert!(matches_target(&platform, &target));
    }

    #[test]
    fn extra_cfg_absent_does_not_match() {
        let platform = Platform::from_str("cfg(my_platform)").unwrap();
        assert!(!matches_target(&platform, &linux_x86_64()));
    }

    #[test]
    fn extra_cfg_composes_with_all() {
        let target = TargetDescription {
            extra_cfgs: vec!["my_platform".to_string()],
            ..linux_x86_64()
        };
        let platform = Platform::from_str("cfg(all(target_os = \"linux\", my_platform))").unwrap();
        assert!(matches_target(&platform, &target));
    }

    /// armv7-…-gnueabihf has `target_abi = "eabihf"`. If the cfg is
    /// never emitted, `cfg(target_abi = …)` deps are silently dropped.
    #[test]
    fn cfg_target_abi_eabihf() {
        let target = TargetDescription {
            name: "armv7-unknown-linux-gnueabihf".to_string(),
            arch: "arm".to_string(),
            abi: "eabihf".to_string(),
            ..linux_x86_64()
        };
        let platform = Platform::from_str("cfg(target_abi = \"eabihf\")").unwrap();
        assert!(matches_target(&platform, &target));
    }

    #[test]
    fn cfg_target_abi_does_not_match_wrong_value() {
        let platform = Platform::from_str("cfg(target_abi = \"eabihf\")").unwrap();
        assert!(!matches_target(&platform, &linux_x86_64()));
    }

    fn has_atomic(width: &str, target: &TargetDescription) -> bool {
        let cfg = format!("cfg(target_has_atomic = \"{width}\")");
        matches_target(&Platform::from_str(&cfg).unwrap(), target)
    }

    /// ark-ec 0.6 takes `ahash` where all of these are set, and `fnv` elsewhere.
    #[test]
    fn cfg_target_has_atomic_x86_64() {
        for width in ["8", "16", "32", "64", "ptr"] {
            assert!(has_atomic(width, &linux_x86_64()), "{width}");
        }
        assert!(!has_atomic("128", &linux_x86_64()));
    }

    /// Expected widths are from `rustc --print cfg --target <name>`.
    #[test]
    fn cfg_target_has_atomic_by_target() {
        for (name, arch, pointer_width, widest) in [
            ("aarch64-unknown-linux-gnu", "aarch64", "64", 128),
            ("i686-unknown-linux-gnu", "x86", "32", 64),
            ("armv7-unknown-linux-gnueabihf", "arm", "32", 64),
            ("armv5te-unknown-linux-gnueabi", "arm", "32", 32),
            ("thumbv7em-none-eabihf", "arm", "32", 32),
            ("thumbv6m-none-eabi", "arm", "32", 0),
            ("riscv64gc-unknown-linux-gnu", "riscv64", "64", 64),
            ("riscv32imac-unknown-none-elf", "unknown", "32", 32),
            ("riscv32imc-unknown-none-elf", "unknown", "32", 0),
            ("powerpc64le-unknown-linux-gnu", "unknown", "64", 64),
            ("mipsel-sony-psx", "unknown", "32", 0),
            ("xtensa-esp32s2-none-elf", "unknown", "32", 0),
        ] {
            let target = TargetDescription {
                name: name.to_string(),
                arch: arch.to_string(),
                pointer_width: pointer_width.to_string(),
                ..linux_x86_64()
            };
            for width in [8, 16, 32, 64, 128] {
                let expected = width <= widest;
                assert_eq!(
                    has_atomic(&width.to_string(), &target),
                    expected,
                    "{name} {width}"
                );
            }
            assert_eq!(has_atomic("ptr", &target), widest > 0, "{name} ptr");
        }
    }
}
