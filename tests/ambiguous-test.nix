# Copyright 2026 Anthropic, PBC
# SPDX-License-Identifier: Apache-2.0

# The resolver refuses what it cannot tell apart, and the error says what
# helps. What it can tell apart, it resolves.
#
# Every workspace here is written by the script and holds local and git
# packages only, so nothing asks for a registry.
{
  pkgs,
  plugin,
  nix,
}:

pkgs.runCommand "cargo-nix-plugin-ambiguous-test"
  {
    nativeBuildInputs = [ nix ];
  }
  ''
    export HOME=$(mktemp -d)
    export NIX_STORE_DIR=$TMPDIR/nix/store
    export NIX_STATE_DIR=$TMPDIR/nix/var
    export NIX_LOG_DIR=$TMPDIR/nix/log
    mkdir -p $NIX_STORE_DIR $NIX_STATE_DIR $NIX_LOG_DIR

    target='{
      name = "x86_64-unknown-linux-gnu"; os = "linux"; arch = "x86_64";
      vendor = "unknown"; env = "gnu"; family = [ "unix" ];
      pointer_width = "64"; endian = "little"; unix = true; windows = false;
    }'

    # file PATH: write stdin there.
    file() { mkdir -p "$(dirname "$1")"; cat > "$1"; }
    # package DIR NAME VERSION [DEPENDENCIES]
    package() {
      printf '[package]\nname = "%s"\nversion = "%s"\nedition = "2021"\n[dependencies]\n%s\n' \
        "$2" "$3" "''${4:-}" | file "$1/Cargo.toml"
      mkdir -p "$1/src"; : > "$1/src/lib.rs"
    }
    # entry NAME VERSION [LINE]: one package of a Cargo.lock.
    entry() { printf '[[package]]\nname = "%s"\nversion = "%s"\n%s\n' "$1" "$2" "''${3:-}"; }
    # resolve ARGS SELECT: evaluate SELECT on the builtin's result, r.
    resolve() {
      nix-instantiate --eval --strict --json --read-write-mode \
        --option plugin-files "${plugin}/lib/nix/plugins" \
        --expr "let r = builtins.resolveCargoWorkspace ({ target = $target; } // $1); in $2"
    }
    # gives NAME WANT ARGS SELECT
    gives() {
      got=$(resolve "$3" "$4") || { echo "FAIL: $1: evaluation failed"; exit 1; }
      [[ "$got" == "$2" ]] || { echo "FAIL: $1: expected $2, got $got"; exit 1; }
      echo "ok: $1"
    }
    # refuses NAME TEXT ARGS: evaluation fails, and the error holds TEXT.
    refuses() {
      if resolve "$3" "r.crates" > /dev/null 2> err; then
        echo "FAIL: $1: expected an error"; exit 1
      fi
      grep -qF "$2" err || { echo "FAIL: $1: the error lacks '$2':"; cat err; exit 1; }
      echo "ok: $1"
    }

    # --- one name and version from two sources
    w=$PWD/twins
    package $w app 0.1.0 'leaf = { path = "leaf" }'
    package $w/leaf leaf 1.0.0
    {
      entry app 0.1.0 'dependencies = ["leaf 1.0.0"]'
      entry leaf 1.0.0
      entry leaf 1.0.0 'source = "git+https://git.example/fork/leaf#0123abcd"'
    } | file $w/Cargo.lock
    refuses "one name and version from two sources" \
      "Cargo.lock has leaf 1.0.0 more than once" \
      "{ manifestPath = \"$w/Cargo.toml\"; }"

    # --- two local packages of one name
    w=$PWD/local
    package $w app 0.1.0 'new = { package = "twin", path = "vendor/new", version = "2" }
    old = { package = "twin", path = "vendor/old", version = "1" }'
    package $w/vendor/new twin 2.0.0
    package $w/vendor/old twin 1.0.0
    {
      entry app 0.1.0 'dependencies = ["twin 1.0.0", "twin 2.0.0"]'
      entry twin 1.0.0
      entry twin 2.0.0
    } | file $w/Cargo.lock
    edges='(toString (map (d: "''${d.rename}=''${d.packageId}") r.crates.app.dependencies))'
    gives "local packages of one name get the directories with their versions" \
      "[\"$w/vendor/old\",\"$w/vendor/new\",\"new=twin 2.0.0 old=twin 1.0.0\"]" \
      "{ manifestPath = \"$w/Cargo.toml\"; }" \
      "[ r.crates.\"twin 1.0.0\".source.path r.crates.\"twin 2.0.0\".source.path $edges ]"

    package $w/vendor/new twin 1.0.0
    refuses "two local directories with one name and version" \
      "could both be the local package twin 1.0.0" \
      "{ manifestPath = \"$w/Cargo.toml\"; }"

    # --- two forks of one name
    url=https://git.example
    package $PWD/fork-mac forked 1.0.0
    package $PWD/fork-linux forked 1.1.0
    # forks DIR DEPENDENCIES: a workspace that is locked to both.
    forks() {
      package $1 app 0.1.0 "$2"
      {
        entry app 0.1.0 'dependencies = ["forked 1.0.0", "forked 1.1.0"]'
        entry forked 1.0.0 "source = \"git+$url/mac/forked#0123abcd\""
        entry forked 1.1.0 "source = \"git+$url/linux/forked#4567cdef\""
      } | file $1/Cargo.lock
    }
    with_forks() {
      echo "{ manifestPath = \"$1/Cargo.toml\"; gitSources = {" \
        "\"$url/mac/forked#0123abcd\" = \"$PWD/fork-mac\";" \
        "\"$url/linux/forked#4567cdef\" = \"$PWD/fork-linux\"; }; }"
    }
    w=$PWD/choice
    forks $w "linux = { package = \"forked\", git = \"$url/linux/forked\" }
    mac = { package = \"forked\", git = \"$url/mac/forked\" }"
    refuses "either fork would do for either key" \
      'app 0.1.0, dependency "linux": forked 1.0.0 and forked 1.1.0 both satisfy' \
      "$(with_forks $w)"

    # A version on each dependency settles it, as the error says.
    forks $PWD/versions "linux = { package = \"forked\", git = \"$url/linux/forked\", version = \"1.1\" }
    mac = { package = \"forked\", git = \"$url/mac/forked\", version = \"~1.0\" }"
    gives "a version on each dependency tells them apart" \
      '"linux=forked 1.1.0 mac=forked 1.0.0"' "$(with_forks $PWD/versions)" "$edges"

    # So does metadata, for the manifest that was refused above. It is written by
    # hand here, in the form that cargo gives it.
    # fork OWNER VERSION REV: the package. on_fork OWNER: the dependency on it.
    # edge OWNER VERSION: what cargo resolved that to.
    fork() {
      echo "{ name = \"forked\"; version = \"$2\"; id = \"git+$url/$1/forked#forked@$2\";" \
        "source = \"git+$url/$1/forked#$3\"; dependencies = [ ]; features = { }; edition = \"2021\";" \
        "manifest_path = \"/home/u/.cargo/git/checkouts/forked-0123456789abcdef/$3/Cargo.toml\";" \
        "targets = [ { kind = [ \"lib\" ]; crate_types = [ \"lib\" ]; name = \"forked\";" \
        "src_path = \"/home/u/.cargo/git/checkouts/forked-0123456789abcdef/$3/src/lib.rs\"; } ]; }"
    }
    on_fork() {
      echo "{ name = \"forked\"; rename = \"$1\"; path = null; source = \"git+$url/$1/forked\";" \
        "req = \"*\"; kind = null; target = null; optional = false; uses_default_features = true;" \
        "features = [ ]; registry = null; }"
    }
    edge() {
      echo "{ name = \"$1\"; pkg = \"git+$url/$1/forked#forked@$2\";" \
        "dep_kinds = [ { kind = null; target = null; } ]; }"
    }
    node() { echo "{ id = \"$1\"; features = [ ]; dependencies = [ ]; deps = [ $2 ]; }"; }
    app="path+file://$w#app@0.1.0"
    metadata="builtins.toJSON {
      packages = [ $(fork mac 1.0.0 0123abcd) $(fork linux 1.1.0 4567cdef) {
        name = \"app\"; version = \"0.1.0\"; id = \"$app\"; source = null;
        dependencies = [ $(on_fork linux) $(on_fork mac) ];
        targets = [ ]; features = { }; edition = \"2021\"; manifest_path = \"$w/Cargo.toml\";
      } ];
      workspace_members = [ \"$app\" ];
      resolve = { root = null; nodes = [
        $(node "git+$url/mac/forked#forked@1.0.0") $(node "git+$url/linux/forked#forked@1.1.0")
        $(node "$app" "$(edge mac 1.0.0) $(edge linux 1.1.0)")
      ]; };
      target_directory = \"$w/target\"; version = 1; workspace_root = \"$w\";
    }"
    gives "explicit metadata tells them apart" \
      '"mac=forked 1.0.0 linux=forked 1.1.0"' \
      "{ metadata = $metadata; cargoLock = builtins.readFile $w/Cargo.lock; }" "$edges"

    # --- a git dependency's directory
    w=$PWD/git
    package $w app 0.1.0 'dep = { git = "https://git.example/dep" }'
    {
      entry app 0.1.0 'dependencies = ["dep"]'
      entry dep 1.0.0 'source = "git+https://git.example/dep#0123abcd"'
    } | file $w/Cargo.lock
    on() {
      echo "{ manifestPath = \"$w/Cargo.toml\";" \
        "gitSources.\"https://git.example/dep#0123abcd\" = \"$1\"; }"
    }

    c=$PWD/checkout-versions
    printf '[workspace]\nmembers = ["crates/*"]\n' | file $c/Cargo.toml
    package $c/crates/dep dep 1.0.0
    package $c/crates/zz-next dep 2.0.0
    gives "the locked version's directory, not another version's" \
      '"crates/dep"' "$(on $c)" 'r.crates.dep.source.subPath'

    c=$PWD/checkout-root
    package $c dep 1.0.0
    package $c/next dep 2.0.0
    gives "a package at the checkout's root gets subPath \".\"" \
      '"."' "$(on $c)" 'r.crates.dep.source.subPath'

    c=$PWD/checkout-alike
    printf '[workspace]\nmembers = ["crates/*"]\n' | file $c/Cargo.toml
    package $c/crates/dep dep 1.0.0
    package $c/old/dep dep 1.0.0
    refuses "a second manifest with the locked name and version, though unlisted" \
      "could both be dep 1.0.0" "$(on $c)"

    echo "PASS" > $out
  ''
