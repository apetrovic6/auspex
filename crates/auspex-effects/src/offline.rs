//! How `nix` is run so that it neither fetches nor builds: the option diff (AUS-22) and the
//! comparison of machines (AUS-24) share it.
//!
//! `--offline` only turns substituters off: a flake input that is not in the store would still
//! be fetched. So `git` may use the `file` protocol alone and every download of `nix`'s own goes
//! to a proxy that is not there. `--max-jobs 0` and no builders keep the daemon from building,
//! and so from fetching, anything for an import-from-derivation.

/// Where no proxy listens (the discard port), for every download `nix` would make.
const DEAD_PROXY: &str = "http://127.0.0.1:1";

/// The options, for any `nix` command.
pub const ARGS: [&str; 7] = [
    "--offline",
    // The dead proxy answers at once; do not try it again and again.
    "--download-attempts",
    "1",
    "--max-jobs",
    "0",
    "--builders",
    "",
];

/// The environment that goes with [`ARGS`].
pub fn env(cmd: &mut tokio::process::Command) {
    cmd.env("GIT_ALLOW_PROTOCOL", "file");
    for name in ["http_proxy", "https_proxy", "ftp_proxy", "all_proxy"] {
        cmd.env(name, DEAD_PROXY)
            .env(name.to_ascii_uppercase(), DEAD_PROXY);
    }
    cmd.env_remove("NO_PROXY").env_remove("no_proxy");
}

/// Whether `nix` failed for wanting something from the network.
pub fn wanted_the_network(said: &str) -> bool {
    [
        "unable to download",
        "Failed to fetch git repository",
        "transport 'http' not allowed",
        "transport 'https' not allowed",
        "transport 'ssh' not allowed",
        "transport 'git' not allowed",
    ]
    .iter()
    .any(|m| said.contains(m))
}

/// Whether it failed for wanting to build something.
pub fn wanted_to_build(said: &str) -> bool {
    [
        "Unable to start any build",
        "unable to start any build",
        // nix 2.35, for a build no slot will ever take.
        "Cannot build '",
        "required to build",
        "a 'max-jobs' setting of 0",
    ]
    .iter()
    .any(|m| said.contains(m))
}
