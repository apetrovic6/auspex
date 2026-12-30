# The shells auspex's script tests run under, and nothing else of theirs: busybox on PATH whole
# would put its applets in front of coreutils.
pkgs:
pkgs.runCommand "auspex-test-shells" { } ''
  mkdir -p $out/bin
  ln -s ${pkgs.dash}/bin/dash $out/bin/dash
  ln -s ${pkgs.busybox}/bin/busybox $out/bin/busybox
''
