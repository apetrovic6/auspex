# Keep explicit paths relative to the caller. Skip option values when deciding
# whether nixfmt needs the default file list.
uses_explicit_args() {
    while (( $# )); do
        case "$1" in
            --) (( $# > 1 )); return ;;
            -w|--width|--indent|-f|--filename)
                (( $# > 1 )) || return 0
                shift
                ;;
            -?*) ;;
            *) return 0 ;;
        esac
        shift
    done
    return 1
}

if uses_explicit_args "$@"; then
    exec nixfmt "$@"
fi

# The checkout and the CI fileset have the same Nix roots. No Git is needed in
# the sandbox or in a freshly generated product.
root=${PRJ_ROOT:-.}
exec find "$root/flake.nix" "$root/devenv.nix" "$root/nix" -type f -name '*.nix' \
    -exec nixfmt "$@" {} +
