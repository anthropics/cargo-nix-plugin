# Copyright 2026 Anthropic, PBC
# SPDX-License-Identifier: Apache-2.0

# Verify how the resolver finds and talks to a registry index, against a
# loopback mirror of the sample project's crates:
#
#   1. the crates.io override mechanisms (#20) — cargo's
#      `CARGO_REGISTRIES_CRATES_IO_INDEX` environment variable and
#      `[source.crates-io] replace-with` in `.cargo/config.toml` — with the
#      workspace's Cargo.lock left untouched, so the override under test
#      must redirect crates.io lookups itself;
#   2. `[source.<name>] replace-with` for a registry other than crates.io,
#      the checksum rule for an entry read through such a replacement, and
#      a replacement that is ignored because its URL carries a login;
#   3. where the index cache is written below the cargo home;
#   4. which `.netrc` credentials are sent, and to which host.
#
# If an override or replacement is not honoured, the resolver tries to
# reach a host that does not answer inside the sandbox, every fetch fails,
# and prefetch_index returns an error — so the test fails loudly instead
# of silently producing empty feature sets.
{
  pkgs,
  plugin,
  pluginSrc,
  sampleProject,
  nix,
}:

let
  inherit (pkgs.lib) escapeShellArg;

  mkCase =
    {
      name,
      # bash run before the evaluation; receives $WORKSPACE, $INDEX_URL,
      # $PORT, $HOME, $CARGO_HOME, $ACCESS_LOG and $AUTH_LOG in scope.
      setup,
      # extra argv for fake-sparse-server.py
      serverArgs ? "",
      scheme ? "http",
      # when set, the evaluation must fail with this text on stderr, and
      # the checks on the result are skipped
      expectError ? null,
      # bash run after the built-in checks; err.log holds the evaluation's
      # stderr, $AUTH_LOG one "<path> <Authorization header or ->" line
      # per request served
      extraChecks ? "",
    }:
    let
      checks =
        if expectError != null then
          ''
            [[ $rc -ne 0 ]] || fail "the evaluation succeeded: $(cat result.json)"
            grep -qF -- ${escapeShellArg expectError} err.log \
              || fail "expected on stderr: "${escapeShellArg expectError}
            ${extraChecks}
            touch $out
          ''
        else
          ''
            [[ $rc -eq 0 ]] || fail "nix-instantiate exited with status $rc"
            cat result.json

            jq -e '.serdeDeps | length > 0' result.json
            jq -e '.httpDeps  | index("bytes") != null' result.json
            grep -q '/se/rd/serde' "$ACCESS_LOG"
            grep -q '/ht/tp/http'  "$ACCESS_LOG"
            ${extraChecks}
            jq -c '{httpDeps, serdeDeps}' result.json > $out
          '';
    in
    pkgs.runCommand "cargo-nix-plugin-mirror-test-${name}"
      {
        nativeBuildInputs = [
          nix
          pkgs.python3
          pkgs.jq
        ];
        requiredSystemFeatures = [ "recursive-nix" ];
      }
      ''
        set -euo pipefail
        fail() { echo "FAIL: $*"; exit 1; }
        export HOME=$(mktemp -d)
        export CARGO_HOME=$HOME/.cargo
        mkdir -p "$CARGO_HOME"

        PORT_FILE=$(mktemp)
        ACCESS_LOG=$(mktemp)
        AUTH_LOG=$(mktemp)
        python3 ${./fake-sparse-server.py} \
          "$PORT_FILE" "$ACCESS_LOG" ${./fake-sparse-index} \
          --auth-log "$AUTH_LOG" ${serverArgs} &
        SERVER_PID=$!
        trap 'kill $SERVER_PID 2>/dev/null || true' EXIT

        while [[ ! -s $PORT_FILE ]]; do
          kill -0 $SERVER_PID
        done
        PORT=$(<"$PORT_FILE")
        INDEX_URL="sparse+${scheme}://127.0.0.1:$PORT/"
        echo "mirror at $INDEX_URL"

        WORKSPACE=$(mktemp -d)
        cp -r ${sampleProject}/. "$WORKSPACE/"
        chmod -R u+w "$WORKSPACE"
        # Cargo.lock is left as it is here: a crates.io override under
        # test must redirect crates.io lookups itself. The cases about
        # another registry rename its sources in their own setup.

        ${setup}

        rc=0
        nix-instantiate --eval --strict --json --read-write-mode \
          --option plugin-files ${plugin}/lib/nix/plugins \
          --expr "
            let
              pkgs = import ${pkgs.path} { system = \"${pkgs.stdenv.hostPlatform.system}\"; };
              cargoNix = import ${pluginSrc}/lib {
                inherit pkgs;
                manifestPath = \"$WORKSPACE/Cargo.toml\";
              };
            in {
              serdeDeps = map (d: d.name) cargoNix.resolved.crates.serde.dependencies;
              httpDeps  = map (d: d.name) cargoNix.resolved.crates.http.dependencies;
              serdeSource = cargoNix.resolved.crates.serde.source;
              serdeSha256 = cargoNix.resolved.crates.serde.sha256;
            }
          " > result.json 2> err.log || rc=$?
        cat err.log >&2

        echo "--- requests served (path, Authorization header) ---"
        cat "$AUTH_LOG"
        echo "-----------------------------------------------------"

        ${checks}
      '';

  # For the cases about a registry other than crates.io: Cargo.lock's
  # crates.io sources are rewritten to another registry, at a loopback port
  # nothing listens on, so its index entries can only come through a
  # replacement. `config` is written to the workspace's .cargo/config.toml.
  ownRegistry = "sparse+http://127.0.0.1:9/own/";
  withOwnRegistry = config: ''
    sed -i 's|registry+https://github.com/rust-lang/crates.io-index|${ownRegistry}|' \
      "$WORKSPACE/Cargo.lock"
    mkdir -p "$WORKSPACE/.cargo"
    cat > "$WORKSPACE/.cargo/config.toml" <<EOF
    ${config}
    EOF
  '';

  # After reading through a replacement, serde's `source` and `sha256` in
  # the result are still what Cargo.lock records: the registry's own index
  # URL and the lockfile's checksum.
  sourceAndChecksumFromLockfile = ''
    hex=$(sed -n '/^name = "serde"$/,/^checksum/s/^checksum = "\(.*\)"/\1/p' "$WORKSPACE/Cargo.lock")
    sri=$(python3 -c 'import base64, sys; print("sha256-" + base64.b64encode(bytes.fromhex(sys.argv[1])).decode())' "$hex")
    jq -e --arg own ${escapeShellArg ownRegistry} --arg sri "$sri" \
      '.serdeSource.index == $own and .serdeSha256 == $sri' result.json \
      || fail "source.index or sha256 differ from Cargo.lock's: $(jq -c '{serdeSource, serdeSha256}' result.json)"
  '';

  # in place of serde's checksum, for the case that wants a mismatch
  bogusChecksum = "1111111111111111111111111111111111111111111111111111111111111111";

  tlsServerArgs = "--tls-cert ${./fake-sparse-tls.crt} --tls-key ${./fake-sparse-tls.key}";
in
pkgs.linkFarmFromDrvs "cargo-nix-plugin-mirror-tests" [
  (mkCase {
    name = "env-var";
    setup = ''
      export CARGO_REGISTRIES_CRATES_IO_INDEX="$INDEX_URL"
    '';
  })
  # HTTPS mirror signed by a private CA: exercises that the prefetch HTTP
  # client honours SSL_CERT_FILE/CARGO_HTTP_CAINFO instead of trusting only
  # the bundled webpki roots. Without that hook, rustls rejects the handshake
  # and every fetch fails inside the sandbox.
  (mkCase {
    name = "https-custom-ca";
    scheme = "https";
    serverArgs = tlsServerArgs;
    setup = ''
      export CARGO_REGISTRIES_CRATES_IO_INDEX="$INDEX_URL"
      export SSL_CERT_FILE=${./fake-sparse-ca.crt}
    '';
  })
  (mkCase {
    name = "cargo-config";
    setup = ''
      mkdir -p "$WORKSPACE/.cargo"
      cat > "$WORKSPACE/.cargo/config.toml" <<EOF
      [source.crates-io]
      replace-with = "mirror"
      [source.mirror]
      registry = "$INDEX_URL"
      EOF
    '';
  })

  # --- [source.<name>] replace-with for a registry other than crates.io ---

  # The chain ends at a [source] table's `registry`. The entries come from the
  # mirror; `source` and `sha256` in the result are still what Cargo.lock
  # records, here and in the next two cases.
  (mkCase {
    name = "replaced-registry";
    setup = withOwnRegistry ''
      [source.own]
      registry = "${ownRegistry}"
      replace-with = "mirror"
      [source.mirror]
      registry = "$INDEX_URL"
    '';
    extraChecks = sourceAndChecksumFromLockfile;
  })
  # The chain ends at a name that only [registries] defines.
  (mkCase {
    name = "replaced-registry-via-registries-index";
    setup = withOwnRegistry ''
      [source.own]
      registry = "${ownRegistry}"
      replace-with = "mirror"
      [registries.mirror]
      index = "$INDEX_URL"
    '';
    extraChecks = sourceAndChecksumFromLockfile;
  })
  # The chain is followed across config files: [source.own] in the
  # workspace's, [source.mirror] in the cargo home's.
  (mkCase {
    name = "replaced-registry-across-config-files";
    setup =
      withOwnRegistry ''
        [source.own]
        registry = "${ownRegistry}"
        replace-with = "mirror"
      ''
      + ''
        cat > "$CARGO_HOME/config.toml" <<EOF
        [source.mirror]
        registry = "$INDEX_URL"
        EOF
      '';
    extraChecks = sourceAndChecksumFromLockfile;
  })
  # When the mirror does not answer either, the error names it and says
  # which registry it is read in place of.
  (mkCase {
    name = "replaced-registry-unreachable-mirror";
    setup = withOwnRegistry ''
      [source.own]
      registry = "${ownRegistry}"
      replace-with = "mirror"
      [source.mirror]
      registry = "sparse+http://127.0.0.1:9/mirror/"
    '';
    expectError = "'sparse+http://127.0.0.1:9/mirror/' is read in place of '${ownRegistry}'";
  })
  # An entry read through a replacement must carry the checksum Cargo.lock
  # records for the package (here serde's is overwritten).
  (mkCase {
    name = "replaced-registry-wrong-checksum";
    setup =
      withOwnRegistry ''
        [source.own]
        registry = "${ownRegistry}"
        replace-with = "mirror"
        [source.mirror]
        registry = "$INDEX_URL"
      ''
      + ''
        sed -i 's|^checksum = "9a8e94ea[0-9a-f]*"|checksum = "${bogusChecksum}"|' \
          "$WORKSPACE/Cargo.lock"
      '';
    expectError = "but Cargo.lock has ${bogusChecksum}";
  })
  # A package that Cargo.lock gives no checksum cannot be read through a
  # replacement either.
  (mkCase {
    name = "replaced-registry-no-checksum";
    setup =
      withOwnRegistry ''
        [source.own]
        registry = "${ownRegistry}"
        replace-with = "mirror"
        [source.mirror]
        registry = "$INDEX_URL"
      ''
      + ''
        sed -i '/^checksum = "9a8e94ea[0-9a-f]*"/d' "$WORKSPACE/Cargo.lock"
      '';
    expectError = "but Cargo.lock has none: regenerate Cargo.lock";
  })
  # A replacement whose URL has an @ in it may carry a login, so it is
  # ignored, with a warning that leaves the URL out; the registry Cargo.lock
  # names (served here) is read instead.
  (mkCase {
    name = "replacement-with-login-ignored";
    setup = ''
      sed -i "s|registry+https://github.com/rust-lang/crates.io-index|$INDEX_URL|" \
        "$WORKSPACE/Cargo.lock"
      mkdir -p "$WORKSPACE/.cargo"
      cat > "$WORKSPACE/.cargo/config.toml" <<EOF
      [source.own]
      registry = "$INDEX_URL"
      replace-with = "mirror"
      [source.mirror]
      registry = "sparse+http://u:hunter2@127.0.0.1:9/"
      EOF
    '';
    extraChecks = ''
      grep -qF "warning: ignoring the replacement of [source.own] in cargo's configuration: it leads to an index URL with an @ in it" err.log \
        || fail "no warning about the ignored replacement"
      if grep -q hunter2 err.log result.json; then fail "the login was printed"; fi
    '';
  })

  # --- the index cache below the cargo home ---

  # Fetched entries are cached under $CARGO_HOME/registry/index/<host>-<hash>/.cache/.
  (mkCase {
    name = "index-cache-written";
    setup = ''
      export CARGO_REGISTRIES_CRATES_IO_INDEX="$INDEX_URL"
    '';
    extraChecks = ''
      [[ -n $(find "$CARGO_HOME/registry/index" -path '*/.cache/se/rd/serde' -type f) ]] \
        || fail "no cache entry for serde under $CARGO_HOME/registry/index"
      if grep -q 'not being cached' err.log; then fail "unexpected cache warning"; fi
    '';
  })
  # The cache is written only through plain directories below the cargo
  # home: with registry/ a symbolic link, nothing is written through it,
  # one warning says so, and resolution still succeeds.
  (mkCase {
    name = "index-cache-not-written-through-a-link";
    setup = ''
      mkdir -p "$HOME/elsewhere"
      ln -s "$HOME/elsewhere" "$CARGO_HOME/registry"
      export CARGO_REGISTRIES_CRATES_IO_INDEX="$INDEX_URL"
    '';
    extraChecks = ''
      written=$(find -L "$HOME/elsewhere" -type f)
      [[ -z $written ]] || fail "cache entries were written through the registry/ link: $written"
      [[ $(grep -c 'warning: registry index entries are not being cached' err.log) -eq 1 ]] \
        || fail "expected exactly one warning about the uncached index"
    '';
  })
  # Likewise the package lock: a .package-cache that is a symbolic link is
  # left alone, with a warning.
  (mkCase {
    name = "package-lock-not-taken-through-a-link";
    setup = ''
      ln -s "$HOME/nowhere" "$CARGO_HOME/.package-cache"
      export CARGO_REGISTRIES_CRATES_IO_INDEX="$INDEX_URL"
    '';
    extraChecks = ''
      grep -qF "warning: not taking the package lock $CARGO_HOME/.package-cache (it is a symlink)" err.log \
        || fail "no warning about the package lock"
      if [[ -e $HOME/nowhere ]]; then fail "the lock file was created through the link"; fi
    '';
  })

  # --- .netrc credentials ---
  # They are sent with the request itself (no challenge needed), so the
  # server only records the Authorization header it receives.

  # The host's own `machine` entry, over https: sent.
  (mkCase {
    name = "netrc-own-entry-https";
    scheme = "https";
    serverArgs = tlsServerArgs;
    setup = ''
      export SSL_CERT_FILE=${./fake-sparse-ca.crt}
      export CARGO_REGISTRIES_CRATES_IO_INDEX="$INDEX_URL"
      echo 'machine 127.0.0.1 login u password OWN-ENTRY' > "$HOME/.netrc"
      chmod 600 "$HOME/.netrc"
    '';
    extraChecks = ''
      grep -qF "/se/rd/serde Basic $(printf 'u:OWN-ENTRY' | base64)" "$AUTH_LOG" \
        || fail "the machine entry's credentials were not sent"
    '';
  })
  # No entry for the host, only a `default` one: nothing is sent.
  (mkCase {
    name = "netrc-default-entry-unused";
    scheme = "https";
    serverArgs = tlsServerArgs;
    setup = ''
      export SSL_CERT_FILE=${./fake-sparse-ca.crt}
      export CARGO_REGISTRIES_CRATES_IO_INDEX="$INDEX_URL"
      cat > "$HOME/.netrc" <<EOF
      machine other.example login o password OTHER-ENTRY
      default login d password DEFAULT-ENTRY
      EOF
      chmod 600 "$HOME/.netrc"
    '';
    extraChecks = ''
      if grep -q Basic "$AUTH_LOG"; then fail "credentials were sent to a host with no machine entry"; fi
    '';
  })
  # The host's own entry, but plain http: nothing is sent.
  (mkCase {
    name = "netrc-not-over-plain-http";
    setup = ''
      export CARGO_REGISTRIES_CRATES_IO_INDEX="$INDEX_URL"
      echo 'machine 127.0.0.1 login u password OWN-ENTRY' > "$HOME/.netrc"
      chmod 600 "$HOME/.netrc"
    '';
    extraChecks = ''
      if grep -q Basic "$AUTH_LOG"; then fail "credentials were sent over plain http"; fi
    '';
  })
  # The entry is looked up for the host the request connects to
  # (127.0.0.1), whatever else the URL's text holds: a login naming another
  # machine in the URL does not select that machine's entry. (The HTTP
  # client sends the URL's own login, decoy:x; the check is that the
  # password stored for `decoy` never leaves.)
  (mkCase {
    name = "netrc-keyed-on-request-host";
    scheme = "https";
    serverArgs = tlsServerArgs;
    setup = ''
      export SSL_CERT_FILE=${./fake-sparse-ca.crt}
      export CARGO_REGISTRIES_CRATES_IO_INDEX="sparse+https://decoy:x@127.0.0.1:$PORT/"
      echo 'machine decoy login l password DECOY-ENTRY' > "$HOME/.netrc"
      chmod 600 "$HOME/.netrc"
    '';
    extraChecks = ''
      if grep -qF "$(printf 'l:DECOY-ENTRY' | base64)" "$AUTH_LOG"; then
        fail "the decoy machine's credentials were sent to 127.0.0.1"
      fi
    '';
  })
]
