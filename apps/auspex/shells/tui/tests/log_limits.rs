//! A new test gets the log's long limits by default (AUS-61): the product's 2 s per call and 5 s
//! busy timeout fail a test on a disk whose syncs stall, with "database is locked" or a row that
//! is not there. `common` is the one place that builds the parameters, gives a shell its log and
//! opens a plain connection; this holds the other test files to it.

use std::fs;
use std::path::Path;

#[test]
fn the_log_is_set_up_only_through_common() {
    // Spelled in two halves, so that this file does not find itself.
    let banned = [
        ["OpenParams::", "new("].concat(),
        [".set_action_", "log("].concat(),
        ["Connection::", "open("].concat(),
    ];
    let tests = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests");
    let mut read = 0;
    let mut found = Vec::new();
    for entry in fs::read_dir(&tests).unwrap() {
        let path = entry.unwrap().path();
        if path.extension().is_none_or(|e| e != "rs") {
            continue;
        }
        read += 1;
        for (n, line) in fs::read_to_string(&path).unwrap().lines().enumerate() {
            if banned.iter().any(|b| line.contains(b.as_str())) {
                found.push(format!("{}:{}: {}", path.display(), n + 1, line.trim()));
            }
        }
    }
    assert!(read > 30, "the test files were not found: {read}");
    assert!(
        found.is_empty(),
        "use `common::log_params`, `common::use_log` and `common::raw` (or \
         `common::product_log_params` in a test about the limits):\n{}",
        found.join("\n")
    );
}
