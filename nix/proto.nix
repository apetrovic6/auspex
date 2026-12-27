# The wire contract's toolchain, as dev-shell content: buf, protoc, and the codegen
# plugins `buf generate` runs, all on PATH inside `devenv shell`.
#
# The derivations live in nix/proto-tools.nix (a values file, imported rather than a
# module) because nix/ci.nix runs the same codegen inside a sandboxed derivation and
# needs the same list as build inputs.
#
# protoc and the plugins are behind `toolset.protoPlugins` (nix/profiles.nix), and buf isn't. The
# CI shells only check compatibility (`buf build`, `buf breaking`, which compile the schema
# themselves). CI generates code as a derivation that imports proto-tools.nix directly. The
# plugins cost a CI shell about 1 GiB, most of it the JDK protoc-gen-connect-kotlin runs on.
{
  pkgs,
  config,
  inputs,
  ...
}:
{
  packages =
    if config.toolset.protoPlugins then
      (import ./proto-tools.nix { inherit pkgs inputs; }).packages
    else
      [ pkgs.buf ];
}
