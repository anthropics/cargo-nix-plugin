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

  # Two packages whose names differ only by `-` and `_`, and one crate that
  # depends on both, on the second under a rename for its tests: each
  # dependency resolves to the package that it names. The metadata has the
  # shape that `cargo metadata` gives such a workspace, with the test helper
  # first in the node, as cargo orders it.
  resolveDashUnderscore =
    { helperHasEdge }:
    let
      app = "path+file:///ws/bin#app@0.1.0";
      lib = "path+file:///ws/lib#util_net@0.1.0";
      helper = "path+file:///ws/helpers/net#util-net@0.1.0";
      pkg = name: dir: dependencies: {
        inherit name dependencies;
        version = "0.1.0";
        id = "path+file:///ws/${dir}#${name}@0.1.0";
        source = null;
        targets = [
          {
            kind = [ "lib" ];
            crate_types = [ "lib" ];
            name = builtins.replaceStrings [ "-" ] [ "_" ] name;
            src_path = "/ws/${dir}/src/lib.rs";
            edition = "2021";
            doc = true;
            doctest = true;
            test = true;
          }
        ];
        features = { };
        manifest_path = "/ws/${dir}/Cargo.toml";
        edition = "2021";
      };
      dep = name: rename: kind: dir: {
        inherit name rename kind;
        source = null;
        req = "*";
        optional = false;
        uses_default_features = true;
        features = [ ];
        target = null;
        registry = null;
        path = "/ws/${dir}";
      };
      edge = name: pkg: kind: {
        inherit name pkg;
        dep_kinds = [
          {
            inherit kind;
            target = null;
          }
        ];
      };
      node = id: deps: {
        inherit id deps;
        dependencies = map (d: d.pkg) deps;
        features = [ ];
      };
    in
    builtins.resolveCargoWorkspace {
      inherit target;
      metadata = builtins.toJSON {
        packages = [
          (pkg "app" "bin" [
            (dep "util_net" null null "lib")
            (dep "util-net" "testnet" "dev" "helpers/net")
          ])
          (pkg "util-net" "helpers/net" [ ])
          (pkg "util_net" "lib" [ ])
        ];
        workspace_members = [
          app
          lib
          helper
        ];
        workspace_default_members = [
          app
          lib
          helper
        ];
        resolve = {
          root = app;
          nodes = [
            (node app (
              (if helperHasEdge then [ (edge "testnet" helper "dev") ] else [ ]) ++ [ (edge "util_net" lib null) ]
            ))
            (node helper [ ])
            (node lib [ ])
          ];
        };
        workspace_root = "/ws";
        target_directory = "/ws/target";
        version = 1;
        metadata = null;
      };
      cargoLock = ''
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
      '';
    };
  dashUnderscore = resolveDashUnderscore { helperHasEdge = true; };
  # Cargo lists no edge to a package that has no library.
  noHelperEdge = resolveDashUnderscore { helperHasEdge = false; };
  dashUnderscoreApp = dashUnderscore.crates.${dashUnderscore.workspaceMembers.app};
  resolvesTo = deps: map (d: dashUnderscore.crates.${d.packageId}.crateName) deps;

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
      name = "dash-underscore-deps-resolve-apart";
      ok =
        resolvesTo dashUnderscoreApp.dependencies == [ "util_net" ]
        && resolvesTo dashUnderscoreApp.devDependencies == [ "util-net" ];
      msg = "app's dependency resolved to ${toString (resolvesTo dashUnderscoreApp.dependencies)} and its dev-dependency to ${toString (resolvesTo dashUnderscoreApp.devDependencies)}, expected util_net and util-net";
    }
    {
      name = "dash-underscore-dep-without-edge";
      ok = noHelperEdge.crates.app.devDependencies or [ ] == [ ];
      msg = "app's dev-dependency on util-net has no resolved edge, but took util_net's";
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
