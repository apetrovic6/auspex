# The Android Gradle/Maven dependency set, as a fixed-output derivation, and the replay wrapper
# the ci-android steps use to serve it back to Gradle offline.
#
# `just refresh-gradle-deps` (just/refresh-gradle-deps.sh) regenerates the committed
# `gradle-deps.json` by running the Android Gradle tasks through mitm-cache's recording proxy.
# `mitm-cache.fetch` turns that url->hash map into a tree of the fetched artifacts; `replay`
# starts `mitm-cache replay` against that tree and sets the proxy + trust-store environment, so a
# Gradle build inside it resolves every dependency from the Nix store instead of the network.
#
# A stale lock fails at the point it matters: `mitm-cache replay` answers an unrecorded artifact
# with HTTP 404, Gradle reports "Could not resolve/find/GET …", and the wrapper turns that into
# "run `just refresh-gradle-deps`" — no separate content-hash drift check, so renames and new apps
# (which rewrite the Gradle files without changing the Maven set) never false-positive.
{
  pkgs,
  lib,
  ...
}:
let
  deps = pkgs.mitm-cache.fetch {
    name = "gradle-deps";
    data = ../gradle-deps.json;
  };

  # Run a Gradle build with every dependency served from `deps` (no network). Usage:
  #   gradle-deps-replay -- <command…>
  # The deps tree is baked in (override with GRADLE_DEPS for testing); CI builds/substitutes it
  # first. Gradle's own aapt2 override (the devenv shell's GRADLE_OPTS) is preserved and the
  # proxy + trust-store flags are appended, so the wrapper works inside
  # `devenv --profile ci-android shell`.
  replay = pkgs.writeShellScript "gradle-deps-replay" ''
    set -euo pipefail
    deps="''${GRADLE_DEPS:-${deps}}"

    cert_dir="$(mktemp -d)"
    trap 'rm -rf "$cert_dir"' EXIT
    ${pkgs.openssl}/bin/openssl genrsa -out "$cert_dir/ca.key" 2048 >/dev/null 2>&1
    ${pkgs.openssl}/bin/openssl req -x509 -new -nodes -key "$cert_dir/ca.key" -sha256 -days 1 \
      -out "$cert_dir/ca.cer" -subj "/C=AL/ST=a/L=a/O=a/OU=a/CN=mitm-cache" >/dev/null 2>&1
    ${pkgs.jdk21}/bin/keytool -importcert -noprompt -file "$cert_dir/ca.cer" -alias mitm \
      -keystore "$cert_dir/keystore" -storepass changeit >/dev/null 2>&1

    port="$(${pkgs.python3Packages.ephemeral-port-reserve}/bin/ephemeral-port-reserve 127.0.0.1)"
    ${pkgs.mitm-cache}/bin/mitm-cache -l"127.0.0.1:$port" \
      -c "$cert_dir/ca.cer" -k "$cert_dir/ca.key" replay "$deps" >/dev/null 2>&1 &
    proxy_pid=$!
    trap 'kill "$proxy_pid" 2>/dev/null || true; rm -rf "$cert_dir"' EXIT
    # Wait for the proxy to listen (a fixed sleep races on a loaded CI slot, and Gradle then
    # fails with "connection refused", which looks nothing like a stale lock).
    for _ in {1..300}; do
      if (exec 3<>"/dev/tcp/127.0.0.1/$port") 2>/dev/null; then break; fi
      kill -0 "$proxy_pid" 2>/dev/null || { echo "mitm-cache replay exited before listening" >&2; exit 1; }
      sleep 0.1
    done

    export GRADLE_OPTS="''${GRADLE_OPTS:-} -Dhttp.proxyHost=127.0.0.1 -Dhttp.proxyPort=$port \
      -Dhttps.proxyHost=127.0.0.1 -Dhttps.proxyPort=$port \
      -Djavax.net.ssl.trustStore=$cert_dir/keystore -Djavax.net.ssl.trustStorePassword=changeit"

    log="$(mktemp)"
    set +o pipefail
    "$@" 2>&1 | tee "$log"
    status="''${PIPESTATUS[0]}"
    set -o pipefail

    if [ "$status" -ne 0 ] && grep -qE 'Could not (resolve|find|GET)|No cached version' "$log"; then
      # Prefer the artifact Gradle names ("Could not find g:a:v") over the generic
      # "Could not resolve all files for configuration …", and strip Gradle's `> ` indent.
      missing="$(grep -m1 -E 'Could not (find|GET)' "$log" \
        || grep -m1 -E 'Could not resolve' "$log" || true)"
      missing="$(printf '%s' "$missing" | sed -E 's/^[[:space:]]*>?[[:space:]]*//; s/[.]+$//')"
      echo "" >&2
      echo "gradle-deps.json is stale: ''${missing:-a dependency could not be resolved}." >&2
      echo "Run \`devenv --profile ci-android shell -- just refresh-gradle-deps\` and commit gradle-deps.json." >&2
    fi
    rm -f "$log"
    exit "$status"
  '';
in
{
  inherit deps replay;
}
