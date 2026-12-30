# Copyright 2026 Anthropic, PBC
# SPDX-License-Identifier: Apache-2.0

# Plugin assertions against the torture fixtures. CI: nix/eval-test.nix.
# Manual: nix eval --raw --option plugin-files … --expr 'import ./tests/eval-test.nix {}'
{
  fixtures ? ../rust/tests/fixtures,
}:
let
  metadata = builtins.readFile (fixtures + "/metadata.json");
  cargoLock = builtins.readFile (fixtures + "/Cargo.lock");
  target = {
    name = "x86_64-unknown-linux-gnu";
    os = "linux";
    arch = "x86_64";
    vendor = "unknown";
    env = "gnu";
    family = [ "unix" ];
    pointer_width = "64";
    endian = "little";
    unix = true;
    windows = false;
  };

  result = builtins.resolveCargoWorkspace {
    inherit metadata cargoLock target;
    rootFeatures = [ "default" ];
  };

  crateCount = builtins.length (builtins.attrNames result.crates);
  memberCount = builtins.length (builtins.attrNames result.workspaceMembers);

  # Spot-check: serde should exist
  serde = result.crates.${"serde"} or result.crates.${"serde 1.0.228"} or null;

  # Spot-check: rav1e (external dep with bin targets) should have empty crateBin
  rav1e = result.crates.${"rav1e"} or result.crates.${"rav1e 0.7.1"} or null;

  memberIds = builtins.attrValues result.workspaceMembers;

  # Find external crates that have non-empty devDependencies
  externalWithDevDeps = builtins.filter (
    id:
    !(builtins.elem id memberIds) && builtins.length (result.crates.${id}.devDependencies or [ ]) > 0
  ) (builtins.attrNames result.crates);

  # A package with one dependency for targets with 64-bit atomics, and one for
  # the others.
  atomics =
    let
      package = name: dependencies: {
        inherit name dependencies;
        id = "path+file:///ws/${name}#0.1.0";
        version = "0.1.0";
        source = null;
        targets = [ ];
        features = { };
        manifest_path = "/ws/${name}/Cargo.toml";
      };
      dependency = name: cfg: {
        inherit name;
        source = null;
        req = "*";
        kind = null;
        rename = null;
        optional = false;
        uses_default_features = true;
        features = [ ];
        target = cfg;
        registry = null;
        path = "/ws/${name}";
      };
      native = package "native" [ ];
      fallback = package "fallback" [ ];
      root = package "root" [
        (dependency "native" "cfg(target_has_atomic = \"64\")")
        (dependency "fallback" "cfg(not(target_has_atomic = \"64\"))")
      ];
      nodeDep = pkg: cfg: {
        inherit (pkg) name;
        pkg = pkg.id;
        dep_kinds = [
          {
            kind = null;
            target = cfg;
          }
        ];
      };
    in
    builtins.resolveCargoWorkspace {
      inherit target;
      cargoLock = "package = []";
      metadata = builtins.toJSON {
        packages = [
          root
          native
          fallback
        ];
        resolve = {
          root = root.id;
          nodes = [
            {
              inherit (root) id;
              dependencies = [
                native.id
                fallback.id
              ];
              deps = [
                (nodeDep native "cfg(target_has_atomic = \"64\")")
                (nodeDep fallback "cfg(not(target_has_atomic = \"64\"))")
              ];
              features = [ ];
            }
            {
              inherit (native) id;
              dependencies = [ ];
            }
            {
              inherit (fallback) id;
              dependencies = [ ];
            }
          ];
        };
        workspace_members = [
          root.id
          native.id
          fallback.id
        ];
        workspace_root = "/ws";
        target_directory = "/ws/target";
        version = 1;
      };
    };
  atomicsDeps = map (d: d.name) atomics.crates.${atomics.workspaceMembers.root}.dependencies;

  assertions = [
    {
      name = "api-level";
      ok = (result.apiLevel or 0) >= 1;
      msg = "Expected apiLevel >= 1, got ${toString (result.apiLevel or 0)}";
    }
    {
      # Primop and embedded result.apiLevel both read API_LEVEL; a
      # mismatch means the C++ shim links a stale symbol.
      name = "api-level-primop";
      ok = (builtins.cargoNixApiLevel or (-1)) == (result.apiLevel or 0);
      msg = "builtins.cargoNixApiLevel (${
        toString (builtins.cargoNixApiLevel or (-1))
      }) != result.apiLevel (${toString (result.apiLevel or 0)})";
    }
    {
      name = "crate-count";
      ok = crateCount >= 1700;
      msg = "Expected >= 1700 crates, got ${toString crateCount}";
    }
    {
      name = "member-count";
      ok = memberCount == 224;
      msg = "Expected 224 workspace members, got ${toString memberCount}";
    }
    {
      name = "serde-exists";
      ok = serde != null;
      msg = "serde not found in crates";
    }
    {
      name = "serde-has-features";
      ok = serde != null && serde.features ? default;
      msg = "serde missing 'default' feature";
    }
    {
      name = "external-crate-no-bins";
      ok = rav1e != null && rav1e.crateBin == [ ];
      msg = "rav1e (external dep) should have empty crateBin to avoid building binaries without their dependencies";
    }
    {
      name = "external-crate-no-dev-deps";
      ok = builtins.length externalWithDevDeps == 0;
      msg = "external crates should have no devDependencies, found ${toString (builtins.length externalWithDevDeps)} with dev deps";
    }
    {
      name = "target-has-atomic";
      ok = atomicsDeps == [ "native" ];
      msg = "x86_64 has 64-bit atomics, so root should only have native, got ${toString atomicsDeps}";
    }
  ];

  failures = builtins.filter (a: !a.ok) assertions;
in
if failures == [ ] then
  "ALL TESTS PASSED: ${toString crateCount} crates, ${toString memberCount} workspace members"
else
  builtins.throw (
    "TEST FAILURES:\n"
    + builtins.concatStringsSep "\n" (map (a: "  FAIL: ${a.name}: ${a.msg}") failures)
  )
