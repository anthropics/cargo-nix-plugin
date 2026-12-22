# Copyright 2026 Anthropic, PBC
# SPDX-License-Identifier: Apache-2.0

# How the resolver reads a workspace's Cargo.toml, Cargo.lock and member
# manifests, checked on small workspaces that this script writes out:
#
#   - a Cargo.lock that does not parse is an evaluation error that gives
#     the position and leaves the file's text out; a checksum that is not
#     hex is an evaluation error too;
#   - a login written into a Cargo.lock `source` URL, or into the crates.io
#     index URL that `CARGO_REGISTRIES_CRATES_IO_INDEX` gives, is masked
#     wherever a message names that URL;
#   - Cargo.toml, Cargo.lock and member manifests are not read through a
#     link that leaves their tree (the workspace, or, for a member named by
#     a path outside it, that member's own directory): such a link is
#     refused with an error naming the file and the tree, while a link that
#     stays inside, a workspace that is itself reached through a link, and
#     a member outside the workspace resolve as usual.
#
# Calls the primop directly, with no recursive-nix and no network: the
# workspaces have no registry dependencies, except in the two login cases,
# whose index URLs name a loopback port nothing listens on.
{
  pkgs,
  plugin,
  nix,
}:

pkgs.runCommand "cargo-nix-plugin-workspace-files-test"
  {
    nativeBuildInputs = [ nix ];
  }
  ''
    set -euo pipefail
    export HOME=$(mktemp -d)
    export NIX_STORE_DIR=$TMPDIR/nix/store
    export NIX_STATE_DIR=$TMPDIR/nix/var
    export NIX_LOG_DIR=$TMPDIR/nix/log
    mkdir -p $NIX_STORE_DIR $NIX_STATE_DIR $NIX_LOG_DIR

    target='{ name = "x86_64-unknown-linux-gnu"; os = "linux"; arch = "x86_64";
      vendor = "unknown"; env = "gnu"; family = [ "unix" ]; pointer_width = "64";
      endian = "little"; unix = true; windows = false; }'

    # resolve CASE DIR: evaluate DIR/Cargo.toml through the plugin, leaving
    # the crate names in ./out, stderr in ./err and the exit status in $rc.
    resolve() {
      case_name=$1
      rc=0
      nix-instantiate --eval --strict --read-write-mode \
        --option plugin-files "${plugin}/lib/nix/plugins" \
        --expr "builtins.attrNames (builtins.resolveCargoWorkspace {
          manifestPath = \"$2/Cargo.toml\"; target = $target; }).crates" \
        > out 2> err || rc=$?
      echo "--- $case_name: exit status $rc"
      cat out err
    }
    fail() { echo "FAIL ($case_name): $*"; exit 1; }
    expect_crates() {
      [[ $rc -eq 0 ]] || fail "exit status $rc"
      [[ $(cat out) == "$1" ]] || fail "expected $1"
    }
    expect_error() {
      [[ $rc -eq 1 ]] || fail "exit status $rc, expected 1"
      grep -qF -- "$1" err || fail "expected on stderr: $1"
    }
    expect_absent() {
      if grep -q -- "$1" out err; then fail "the output contains $1"; fi
    }

    manifest() { printf '[package]\nname = "%s"\nversion = "0.1.0"\nedition = "2021"\n' "$1"; }
    lock() { printf 'version = 4\n\n[[package]]\nname = "%s"\nversion = "0.1.0"\n' "$1"; }
    # crate NAME DIR: a complete crate with no dependencies
    crate() {
      mkdir -p "$2/src"
      touch "$2/src/lib.rs"
      manifest "$1" > "$2/Cargo.toml"
      lock "$1" > "$2/Cargo.lock"
    }

    D=$(mktemp -d)
    # a crate outside every workspace below; a workspace that managed to read
    # it through a link would list "outsider" among its crates
    crate outsider "$D/outside"

    # --- malformed Cargo.lock ---

    crate app "$D/bad-lock"
    echo 'CANARY-5d1e = = =' > "$D/bad-lock/Cargo.lock"
    resolve malformed-lockfile-is-an-eval-error "$D/bad-lock"
    expect_error "Failed to parse Cargo.lock: TOML parse error at line 1, column"
    expect_absent CANARY-5d1e

    crate app "$D/bad-checksum"
    echo 'checksum = "not-hex"' >> "$D/bad-checksum/Cargo.lock"
    resolve non-hex-checksum-is-an-eval-error "$D/bad-checksum"
    expect_error "Failed to parse Cargo.lock: checksum for app 0.1.0 is not a hex sha256"

    # --- a login in an index URL ---

    # in a Cargo.lock source
    crate app "$D/login"
    printf '[dependencies]\ndep = "1"\n' >> "$D/login/Cargo.toml"
    cat >> "$D/login/Cargo.lock" <<EOF
    dependencies = ["dep"]

    [[package]]
    name = "dep"
    version = "1.0.0"
    source = "sparse+http://user:CANARY-9e41@127.0.0.1:9/"
    checksum = "0000000000000000000000000000000000000000000000000000000000000000"
    EOF
    resolve login-in-lockfile-source-masked "$D/login"
    expect_error "from 'sparse+http://***@127.0.0.1:9/'"
    expect_absent CANARY-9e41

    # in the crates.io index URL, from the environment
    crate app "$D/login2"
    printf '[dependencies]\ndep = "1"\n' >> "$D/login2/Cargo.toml"
    cat >> "$D/login2/Cargo.lock" <<EOF
    dependencies = ["dep"]

    [[package]]
    name = "dep"
    version = "1.0.0"
    source = "registry+https://github.com/rust-lang/crates.io-index"
    checksum = "0000000000000000000000000000000000000000000000000000000000000000"
    EOF
    export CARGO_REGISTRIES_CRATES_IO_INDEX=sparse+http://user:CANARY-c7d2@127.0.0.1:9/
    resolve login-in-crates-io-index-masked "$D/login2"
    unset CARGO_REGISTRIES_CRATES_IO_INDEX
    expect_error "from 'sparse+http://***@127.0.0.1:9/'"
    expect_absent CANARY-c7d2

    # --- links that leave the workspace ---

    # Cargo.toml links to a manifest outside the workspace (the lock names
    # the outside crate, so a read through the link would resolve it)
    mkdir -p "$D/ws1/src"
    touch "$D/ws1/src/lib.rs"
    ln -s ../outside/Cargo.toml "$D/ws1/Cargo.toml"
    lock outsider > "$D/ws1/Cargo.lock"
    resolve manifest-links-out "$D/ws1"
    expect_error "Failed to read $D/ws1/Cargo.toml: its real path is outside $D/ws1, and only files inside that are read"
    expect_absent outsider

    # Cargo.lock links out
    crate app "$D/ws2"
    ln -sf ../outside/Cargo.lock "$D/ws2/Cargo.lock"
    resolve lockfile-links-out "$D/ws2"
    expect_error "Failed to read $D/ws2/Cargo.lock: its real path is outside $D/ws2, and only files inside that are read"
    expect_absent outsider

    # a member's directory is a link to the outside crate
    crate app "$D/ws3"
    { printf '[workspace]\nmembers = ["m"]\n'; manifest app; } > "$D/ws3/Cargo.toml"
    { lock app; printf '\n[[package]]\nname = "outsider"\nversion = "0.1.0"\n'; } > "$D/ws3/Cargo.lock"
    ln -s ../outside "$D/ws3/m"
    resolve member-dir-links-out "$D/ws3"
    expect_error "Failed to read $D/ws3/m/Cargo.toml: its real path is outside $D/ws3, and only files inside that are read"
    expect_absent outsider

    # a workspace whose every file is a link into another directory (a link
    # farm) is refused too; Cargo.lock is read first, so the error names it
    crate app "$D/store6"
    mkdir -p "$D/ws6/src"
    ln -s ../store6/Cargo.toml "$D/ws6/Cargo.toml"
    ln -s ../store6/Cargo.lock "$D/ws6/Cargo.lock"
    ln -s ../../store6/src/lib.rs "$D/ws6/src/lib.rs"
    resolve link-farm-refused "$D/ws6"
    expect_error "Failed to read $D/ws6/Cargo.lock: its real path is outside $D/ws6, and only files inside that are read"

    # --- links that stay inside ---

    # Cargo.toml -> real/Cargo.toml, inside the workspace
    crate app "$D/ws4"
    mkdir "$D/ws4/real"
    mv "$D/ws4/Cargo.toml" "$D/ws4/real/Cargo.toml"
    ln -s real/Cargo.toml "$D/ws4/Cargo.toml"
    resolve link-inside-tree-resolves "$D/ws4"
    expect_crates '[ "app" ]'

    # the workspace directory itself is reached through a link
    crate app "$D/real5"
    ln -s real5 "$D/ws5"
    resolve workspace-root-through-a-link-resolves "$D/ws5"
    expect_crates '[ "app" ]'

    # --- a member outside the workspace ---

    # a member named by a path outside the workspace directory is a tree of
    # its own, and its manifest is read there (cargo has such a member point
    # back with package.workspace)
    crate app "$D/ws7"
    { printf '[workspace]\nmembers = ["../member7"]\n'; manifest app; } > "$D/ws7/Cargo.toml"
    { lock app; printf '\n[[package]]\nname = "member7"\nversion = "0.1.0"\n'; } > "$D/ws7/Cargo.lock"
    crate member7 "$D/member7"
    rm "$D/member7/Cargo.lock"
    echo 'workspace = "../ws7"' >> "$D/member7/Cargo.toml"
    resolve member-outside-workspace-resolves "$D/ws7"
    expect_crates '[ "app" "member7" ]'

    echo PASS > $out
  ''
