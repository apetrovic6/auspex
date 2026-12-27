# Crux code generation: turning a core crate into foreign-language bindings.
# Import with: mod crux '<relative-path-to-repo-root>/just/crux.just'
#
# There are two distinct generators and they used to disagree about the working
# directory — `boltffi pack` ran from the core crate while `cargo run --bin codegen` ran
# from the shell directory, so the same "generated" path meant two different places.
# Both recipes now take ABSOLUTE paths (callers build them from `justfile_directory()`),
# which makes them correct from any cwd and removes the ambiguity entirely.
#
#   typegen -> serde/bincode type bindings (Event, ViewModel, Effect) via crux_core
#   pack    -> the FFI surface + prebuilt native libraries via boltffi

# Generate serde type bindings for one language into an absolute output directory.
[no-cd]
typegen core_pkg language out_dir:
    @echo '{{ style("command") }}typegen ({{ language }}):{{ NORMAL }} {{ out_dir }}'
    RUST_LOG=${RUST_LOG:-info} cargo run --package {{ core_pkg }} --bin codegen \
        --features codegen,facet_typegen -- \
        --language {{ language }} --output-dir '{{ out_dir }}'

# Package native artefacts (xcframework/SPM, jniLibs) for one target.
# Runs from the core crate directory, because that is where boltffi.toml lives and every
# path inside it is relative to that file.
#
# `BOLTFFI_ANDROID_ARCHITECTURES` (a comma-separated list, e.g. `arm64`) narrows the Android
# ABI set: it is written to a boltffi overlay merged on top of boltffi.toml. Unset, boltffi
# builds its default (all four). The PR path of the android job sets it to `arm64` so a pull
# request cross-compiles one ABI; master leaves it unset and builds all four.
[no-cd]
[script('bash')]
pack core_dir target:
    set -euo pipefail
    echo '{{ style("command") }}pack ({{ target }}):{{ NORMAL }} {{ core_dir }}'
    cd '{{ core_dir }}'
    if [ -n "${BOLTFFI_ANDROID_ARCHITECTURES:-}" ]; then
        overlay="$(mktemp)"
        trap 'rm -f "$overlay"' EXIT
        printf '[targets.android]\narchitectures = [' > "$overlay"
        IFS=',' read -ra abis <<< "$BOLTFFI_ANDROID_ARCHITECTURES"
        for abi in "${abis[@]}"; do printf '"%s",' "$abi"; done >> "$overlay"
        printf ']\n' >> "$overlay"
        boltffi pack {{ target }} --overlay "$overlay"
    else
        boltffi pack {{ target }}
    fi

# Remove everything both generators produce for an app.
[no-cd]
[script('bash')]
clean-generated *dirs:
    set -euo pipefail
    for d in {{ dirs }}; do
        echo "  removing $d"
        rm -rf "$d"
    done
