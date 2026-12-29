//! The function `nix eval` runs, kept as a file: `nix/auspex/checks.nix` runs it on real NixOS
//! modules. `AUSPEX_UPDATE_SNAPSHOTS=1` writes it.

use auspex_domain::access::nix_apply;

#[test]
fn the_file_holds_the_function_auspex_runs() {
    let path = concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/tests/fixtures/access-apply.nix"
    );
    let apply = format!("{}\n", nix_apply());
    if std::env::var_os("AUSPEX_UPDATE_SNAPSHOTS").is_some() {
        std::fs::write(path, &apply).unwrap();
    }
    assert_eq!(std::fs::read_to_string(path).unwrap(), apply);
}
