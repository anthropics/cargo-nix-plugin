# Copyright 2026 Anthropic, PBC
# SPDX-License-Identifier: Apache-2.0

# A registry crate is built from the top of its download, whatever manifests
# lie below it. A `src` override stands in for the download. A crate from outside
# the workspace is not built from the workspace's root.
{
  pkgs,
  plugin,
  pluginSrc,
  nix,
}:

let
  download =
    topVersion:
    pkgs.runCommand "dep-download" { } ''
      mkdir -p $out/src $out/nested/src
      manifest='[package]\nname = "dep"\nversion = "%s"\n'
      printf "$manifest" ${topVersion} > $out/Cargo.toml
      printf "$manifest" 1.0.0 > $out/nested/Cargo.toml
      echo 'pub fn built_from_the_top() {}' > $out/src/lib.rs
      echo 'pub fn built_from_nested() {}' > $out/nested/src/lib.rs
    '';

  dep = pkgs.writeText "dep.nix" ''
    { source, download }:
    let
      id = toString source + "#dep@1.0.0";
    in
    (import ${pluginSrc}/lib {
      pkgs = import ${pkgs.path} { system = "${pkgs.stdenv.hostPlatform.system}"; };
      crateOverrides.dep = _: if download == null then { } else { src = builtins.storePath download; };
      cargoLock = "package = []";
      metadata = builtins.toJSON {
        packages = [
          {
            inherit id source;
            name = "dep";
            version = "1.0.0";
            dependencies = [ ];
            targets = [ ];
            features = { };
            manifest_path = "/dep/Cargo.toml";
          }
        ];
        resolve.nodes = [
          {
            inherit id;
            dependencies = [ ];
          }
        ];
        workspace_members = [ ];
        workspace_root = "/ws";
        target_directory = "/ws/target";
        version = 1;
      };
    }).builtCrates.crates.dep.lib
  '';
in
pkgs.runCommand "cargo-nix-plugin-registry-source-test"
  {
    nativeBuildInputs = [ nix ];
    requiredSystemFeatures = [ "recursive-nix" ];
  }
  ''
    export HOME=$(mktemp -d)

    for source in registry+https://github.com/rust-lang/crates.io-index sparse+https://example.com/; do
      # Only the nested manifest has the locked version; then both have it.
      for download in ${download "1.0.1"} ${download "1.0.0"}; do
        built=$(nix-build ${dep} --no-out-link \
          --option plugin-files "${plugin}/lib/nix/plugins" \
          --argstr source "$source" --argstr download "$download")
        grep -q built_from_the_top "$built"/lib/*.rlib || {
          echo "FAIL: $download from $source was not built from its top"
          exit 1
        }
      done
    done

    artifactId() {
      nix-instantiate --eval ${dep} -A metadata --option plugin-files "${plugin}/lib/nix/plugins" \
        --argstr source "$1" --argstr download ${download "1.0.0"}
    }
    a=$(artifactId sparse+https://a.example/)
    b=$(artifactId sparse+https://b.example/)
    if [ "$a" = "$b" ]; then
      echo "FAIL: packages from two registries share an artifact id"
      exit 1
    fi

    refused() {
      if nix-instantiate ${dep} --option plugin-files "${plugin}/lib/nix/plugins" \
        --arg source "$1" --argstr download ${download "1.0.0"} 2> err || ! grep -q "$2" err; then
        cat err
        echo "FAIL: source $1 was not refused"
        exit 1
      fi
    }
    refused null "dep at /dep is outside"
    refused '"other+https://example.com/"' "dep is from an unsupported kind"

    # With no override, the error names the unconfigured registry, less its login.
    nix-instantiate ${dep} --option plugin-files "${plugin}/lib/nix/plugins" \
      --argstr source sparse+https://CANARY@example.com/ --arg download null 2> err || true
    if grep -q CANARY err || ! grep -qF 'registry ***@example.com/,' err; then
      cat err
      echo "FAIL: expected an error that hides the registry's login"
      exit 1
    fi

    echo "PASS: registry crates are built from the top of their download" > $out
  ''
