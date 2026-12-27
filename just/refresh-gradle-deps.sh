#!/usr/bin/env bash
# Regenerate the committed Gradle dependency lock (`gradle-deps.json`) by running every Gradle
# invocation ci-android can make through mitm-cache's recording proxy, inside the ci-android
# profile.
#
#   devenv --profile ci-android shell -- just refresh-gradle-deps
#
# The lock records every HTTP artifact Gradle fetched (as url -> sha256), and `nix/gradle-deps.nix`
# turns it into a fixed-output derivation via `mitm-cache.fetch`. Run this whenever
# apps/*/platforms/android/gradle/libs.versions.toml or the Gradle build files change.
#
# KEEP IN SYNC: the recipes below are exactly the Gradle invocations in
# .forgejo/workflows/ci.yaml's ci-android steps (`apps/$app/platforms/android/{check,build,test}`)
# plus `check-platform-android` (the skeleton check that scaffolds a fresh project and
# assembleDebugs it). If a Gradle step is added to ci-android, add the same recipe here — a stale
# lock is caught at build time, but a complete lock means it is never stale in the first place.
set -euo pipefail

root="$(git rev-parse --show-toplevel)"
# Every Android project, like ci.yaml's loops: a product with a second app whose Gradle
# dependencies differ must be recorded too, or its CI fails with the stale-lock hint.
platform_dirs=("$root"/apps/*/platforms/android)
if [ ! -d "${platform_dirs[0]}" ]; then
  echo "refresh-gradle-deps: no apps/*/platforms/android in this tree" >&2
  exit 1
fi

# The repository's pinned nixpkgs (not the global registry), so the recorder is the same
# mitm-cache that nix/gradle-deps.nix replays with. Errors stay visible.
MITM_CACHE="$(nix build --no-link --print-out-paths --inputs-from "$root" nixpkgs#mitm-cache | tail -1)/bin/mitm-cache"
EPHEMERAL="$(nix build --no-link --print-out-paths --inputs-from "$root" nixpkgs#python3Packages.ephemeral-port-reserve | tail -1)/bin/ephemeral-port-reserve"

work="$(mktemp -d)"
trap 'rm -rf "$work"' EXIT
cd "$work"

# A throwaway CA for the recording proxy, and a JVM trust store that trusts it. Gradle's JVM is
# pointed at the trust store via GRADLE_OPTS below, so it accepts the proxy's re-signed certs.
openssl genrsa -out ca.key 2048 >/dev/null 2>&1
openssl req -x509 -new -nodes -key ca.key -sha256 -days 1 -out ca.cer \
  -subj "/C=AL/ST=a/L=a/O=a/OU=a/CN=mitm-cache" >/dev/null 2>&1
keytool -importcert -noprompt -file ca.cer -alias mitm -keystore keystore -storepass changeit >/dev/null 2>&1

port="$("$EPHEMERAL" 127.0.0.1)"
"$MITM_CACHE" -o out.json -l"127.0.0.1:$port" -c ca.cer -k ca.key record \
  --reject '\.(md5|sha(1|256|512:?):?)$' \
  --forget-redirects-from '.*' \
  --record-text '/maven-metadata\.xml$' >/dev/null 2>&1 &
proxy_pid=$!
trap 'kill -s SIGINT "$proxy_pid" 2>/dev/null || true; rm -rf "$work"' EXIT

sleep 2

export GRADLE_USER_HOME="$work/gradle-home"
export GRADLE_OPTS="${GRADLE_OPTS:-} -Dhttp.proxyHost=127.0.0.1 -Dhttp.proxyPort=$port \
  -Dhttps.proxyHost=127.0.0.1 -Dhttps.proxyPort=$port \
  -Djavax.net.ssl.trustStore=$work/keystore -Djavax.net.ssl.trustStorePassword=changeit"
# The ABI set does not affect Maven artifacts; arm64 keeps the (expensive) cross-compiles short.
export BOLTFFI_ANDROID_ARCHITECTURES=arm64

cd "$root"
for platform_dir in "${platform_dirs[@]}"; do
  app="${platform_dir%/platforms/android}"; app="${app##*/}"
  # The generated tree (Kotlin typegen + jniLibs + i18n resources) must exist before Gradle compiles.
  just "apps/$app/generate-android"

  # Drop every module's Gradle task outputs so each task cold-runs and every artifact is fetched
  # (a warm `build/` would leave e.g. `:app:checkDebugDuplicateClasses` UP-TO-DATE and skip
  # resolving the runtime classpath, which is exactly how the skeleton's `listenablefuture` was
  # missed). Module names aren't assumed: any direct subdirectory's `build/`.
  find "$platform_dir" -mindepth 2 -maxdepth 2 -type d -name build -exec rm -rf {} +

  just "apps/$app/platforms/android/check"
  just "apps/$app/platforms/android/build"
  just "apps/$app/platforms/android/test"
done

# The skeleton check: a fresh crux-app + platform-android project, assembled for real. Its Gradle
# run is a separate project with the same deps, recorded here so the union is complete.
just check-platform-android

kill -s SIGINT "$proxy_pid" 2>/dev/null || true
trap 'rm -rf "$work"' EXIT
sleep 1

if [ ! -s "$work/out.json" ]; then
  echo "refresh-gradle-deps: mitm-cache produced no record ($work/out.json)" >&2
  exit 1
fi
cp "$work/out.json" "$root/gradle-deps.json"
echo "wrote $root/gradle-deps.json ($(wc -c < "$root/gradle-deps.json") bytes, $(jq 'length' "$root/gradle-deps.json") entries)"
