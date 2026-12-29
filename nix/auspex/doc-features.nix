# The features `ci-doc` turns on (the Justfile's `doc` says why these). Named once because the
# stage and the L1 pass that compiles their third-party crates must resolve the same set (AUS-54).
# A name no member has fails `deps-l1`, and so every stage built on it, not `ci-doc` alone.
"i18n/format,i18n/detect,auspex-core/fault-injection,telemetry/server"
