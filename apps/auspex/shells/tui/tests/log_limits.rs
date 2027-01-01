//! A new test gets the log's long limits by default (AUS-61): the product's 2 s per call and 5 s
//! busy timeout fail a test on a disk whose syncs stall, with "database is locked" or a row that
//! is not there. `common` is the one place that builds the parameters, gives a shell its log and
//! opens a plain connection; this holds the other test files to it.
//!
//! It matches text, so an aliased import (`OpenParams as P`) gets past it.

use std::fs;
use std::path::Path;

/// `text` without its `//` comments, line for line. A `//` after a `:` is a URL's.
fn code(text: &str) -> String {
    let mut out = String::new();
    for line in text.lines() {
        let end = line
            .match_indices("//")
            .find(|(at, _)| !line[..*at].ends_with(':'))
            .map_or(line.len(), |(at, _)| at);
        out.push_str(&line[..end]);
        out.push('\n');
    }
    out
}

/// The braces that `text` starts inside of, up to the one that closes them.
fn block(text: &str) -> &str {
    let mut depth = 1;
    for (at, c) in text.char_indices() {
        match c {
            '{' => depth += 1,
            '}' => depth -= 1,
            _ => {}
        }
        if depth == 0 {
            return &text[..at];
        }
    }
    text
}

/// The lines of `text` that set up the log by hand.
fn by_hand(text: &str) -> Vec<usize> {
    let code = code(text);
    let line = |at: usize| code[..at].matches('\n').count() + 1;
    let mut found: Vec<usize> = ["OpenParams::new", "set_action_log", "Connection::open"]
        .iter()
        .flat_map(|banned| code.match_indices(banned))
        .map(|(at, _)| line(at))
        .collect();
    // A struct literal takes what it does not name from `common`. (`-> OpenParams {` is a
    // function's body.)
    for (at, opening) in code.match_indices("OpenParams {") {
        let before =
            code[..at].trim_end_matches(|c: char| c.is_alphanumeric() || c == '_' || c == ':');
        if !before.trim_end().ends_with("->")
            && !block(&code[at + opening.len()..]).contains("..common::")
        {
            found.push(line(at));
        }
    }
    found.sort_unstable();
    found
}

#[test]
fn the_guard_sees_each_way_of_doing_it_by_hand() {
    for sample in [
        "OpenParams::new(db, who, fleet)",
        "shell.set_action_log(params);",
        "Shell::set_action_log(&shell, params);",
        "rusqlite::Connection::open(&db)",
        "rusqlite::Connection::open_with_flags(&db, flags)",
        "OpenParams {\n path,\n busy_timeout: DEFAULT_BUSY_TIMEOUT,\n }",
    ] {
        assert_eq!(by_hand(sample), [1], "{sample}");
    }
    for sample in [
        "// rusqlite::Connection::open(&db)",
        "/// [`OpenParams::new`] and `set_action_log`",
        "let x = 1; // not OpenParams::new(",
        "OpenParams {\n identity,\n ..common::log_params(db, fleet)\n }",
        "fn params() -> OpenParams {\n common::log_params(db, fleet)\n }",
        "fn params() -> deploylog::OpenParams {\n todo!()\n }",
    ] {
        assert_eq!(by_hand(sample), [0; 0], "{sample}");
    }
}

#[test]
fn the_log_is_set_up_only_through_common() {
    let tests = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests");
    let mut read = 0;
    let mut found = Vec::new();
    for entry in fs::read_dir(&tests).unwrap() {
        let path = entry.unwrap().path();
        // This file holds the samples above.
        if path.extension().is_none_or(|e| e != "rs") || path.ends_with("log_limits.rs") {
            continue;
        }
        read += 1;
        let text = fs::read_to_string(&path).unwrap();
        for n in by_hand(&text) {
            let line = text.lines().nth(n - 1).unwrap_or_default().trim();
            found.push(format!("{}:{n}: {line}", path.display()));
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
