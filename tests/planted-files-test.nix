# Copyright 2026 Anthropic, PBC
# SPDX-License-Identifier: Apache-2.0

# A `target` directory or a link named rustc or rustdoc in a crate's source has
# no effect on its build.
{ pkgs, lib }:

let
  buildRustCrate = pkgs.callPackage ../nix/build-rust-crate {
    buildRustCrateBin = pkgs.callPackage ../nix/build-rust-crate-bin.nix { };
    # The links affect only a tool that is run by its bare name, and nixpkgs'
    # wrapper runs it by its full path.
    rustc = pkgs.rustc.unwrapped;
  };

  planted = {
    target = "install -D /dev/null target/lib/libplanted.rlib";
    # The tool would take the crate for its sysroot and find no std there.
    rustc = "mkdir -p lib/rustlib; ln -s lib rustc";
    rustdoc = "mkdir -p lib/rustlib; ln -s lib rustdoc";
  };

  build =
    { name, dir }:
    buildRustCrate {
      crateName = "planted-${name}";
      version = "1.0.0";
      workspace_member = dir;
      src = pkgs.runCommand "planted-${name}-src" { } ''
        mkdir -p $out/${dir}/src
        cd $out/${dir}
        printf '[package]\nname = "planted-${name}"\nversion = "1.0.0"\n' > Cargo.toml
        touch src/lib.rs
        ${planted.${name}}
      '';
      postBuild = "rustdoc src/lib.rs";
      postInstall = ''
        if [ -e $lib/lib/libplanted.rlib ]; then
          echo "FAIL: a file from the source's target directory was installed"
          exit 1
        fi
      '';
    };
in
pkgs.runCommand "cargo-nix-plugin-planted-files-test" {
  crates = lib.mapCartesianProduct build {
    name = lib.attrNames planted;
    dir = [
      "."
      "member"
    ];
  };
} "touch $out"
