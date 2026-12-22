# Copyright 2026 Anthropic, PBC
# SPDX-License-Identifier: Apache-2.0

# These files in a crate's source, which cargo would not use, have no effect on
# its build.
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
    build-path = ''
      echo 'build = "missing/../named.rs"' >> Cargo.toml
      echo 'fn main() {}' > named.rs
      echo planted > build.rs
    '';
    lib-path = ''
      printf '[lib]\npath = "missing/../named.rs"' >> Cargo.toml
      touch named.rs
      echo '#[cfg(not(doc))] compile_error!("planted");' > src/lib.rs
    '';
    # The tool would take the crate for its sysroot and find no std there.
    rustc = "mkdir -p lib/rustlib; ln -s lib rustc";
    rustdoc = "mkdir -p lib/rustlib; ln -s lib rustdoc";
    project = ''
      sed -i s/package/project/ Cargo.toml
      echo 'build = false' >> Cargo.toml
      echo 'fn main() { panic!() }' > build.rs
    '';
    at-path = ''touch @options; printf '[lib]\npath = "@options"' >> Cargo.toml'';
    dash-path = ''touch ./--option; printf '[lib]\npath = "--option"' >> Cargo.toml'';
  };

  # Lines to add to the manifest, and the error that they must cause.
  refused = {
    build-in-target = {
      toml = "build = 'target/named.rs'";
      error = "target/named.rs does not exist";
    };
    lib-in-target = {
      toml = "[lib]\npath = 'target/named.rs'";
      error = "target/named.rs does not exist";
    };
    unparsed = {
      toml = "unused = 18446744073709551615";
      error = "failed to parse Cargo.toml";
    };
    date-key = {
      toml = "'$__toml_private_datetime' = '2020-01-01'";
      error = "is reserved";
    };
    lib-array = {
      toml = "[[lib]]";
      error = "must be a table";
    };
    build-array = {
      toml = "build = []";
      error = "must be a string or boolean";
    };
    build-named-false = {
      toml = "build = 'false'";
      error = "false does not exist";
    };
    edition = {
      toml = ''edition = "@options"'';
      error = "file of compiler options";
    };
    name = {
      toml = "[lib]\nname = '@options'";
      error = "file of compiler options";
    };
    crate-type = {
      toml = "[lib]\ncrate-type = ['@options']";
      error = "file of compiler options";
    };
  };

  refuse =
    name:
    { toml, error }:
    pkgs.testers.testBuildFailure' {
      drv = buildRustCrate {
        crateName = "refused-${name}";
        version = "1.0.0";
        workspace_member = ".";
        src = pkgs.runCommand "refused-${name}-src" { inherit toml; } ''
          install -D /dev/null $out/src/lib.rs
          cd $out
          printf '[package]\nname = "refused-${name}"\n%s\n' "$toml" > Cargo.toml
        '';
      };
      expectedBuilderLogEntries = [ error ];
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

  artifactId =
    crateName: version:
    (pkgs.callPackage ../nix/build-rust-crate { buildRustCrateBin = null; } {
      inherit crateName version;
    }).metadata;
in
assert builtins.stringLength (artifactId "twin" "1.0.0") == 32;
assert artifactId "twin-x" "1.0.0" != artifactId "twin" "x-1.0.0";
pkgs.runCommand "cargo-nix-plugin-planted-files-test" {
  crates = lib.mapCartesianProduct build {
    name = lib.attrNames planted;
    dir = [
      "."
      "member"
    ];
  };
  rename = pkgs.testers.testBuildFailure' {
    drv = buildRustCrate {
      crateName = "refused-rename";
      version = "1.0.0";
      workspace_member = ".";
      src = pkgs.writeTextDir "src/lib.rs" "";
      dependencies = [
        (build {
          name = "target";
          dir = ".";
        })
      ];
      crateRenames.planted-target = "name=dir";
    };
    expectedBuilderExitCode = 101;
    expectedBuilderLogEntries = [ "has an '='" ];
  };
  refusals = lib.mapAttrsToList refuse refused;
  archive = buildRustCrate {
    crateName = "planted-attrs";
    version = "1.0.0";
    workspace_member = ".";
    src = pkgs.runCommand "planted-attrs.tar.gz" { } ''
      mkdir top; cd top
      install -D /dev/null crate/src/lib.rs
      echo planted > .attrs.json
      tar czf $out crate .attrs.json
    '';
  };
} "touch $out"
