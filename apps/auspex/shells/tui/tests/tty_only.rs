//! Every write to the terminal goes through `src/tty.rs` (AUS-55): one that goes round it blocks
//! for good on a terminal nobody reads, and nothing else would show it.

use std::path::Path;

const ROUND_IT: [&str; 7] = [
    "io::stdout()",
    "io::stderr()",
    "print!(",
    "println!(",
    "dbg!(",
    "ratatui::restore",
    "ratatui::init",
];

#[test]
fn nothing_writes_to_the_terminal_around_tty() {
    let src = Path::new(env!("CARGO_MANIFEST_DIR")).join("src");
    let tty = src.join("tty.rs");
    let mut dirs = vec![src];
    let mut files = Vec::new();
    while let Some(dir) = dirs.pop() {
        for entry in std::fs::read_dir(dir).unwrap() {
            let path = entry.unwrap().path();
            if path.is_dir() {
                dirs.push(path);
            } else if path.extension().is_some_and(|e| e == "rs") && path != tty {
                files.push(path);
            }
        }
    }
    let mut found = Vec::new();
    for path in files {
        let text = std::fs::read_to_string(&path).unwrap();
        for (number, line) in text.lines().enumerate() {
            let code = line.trim_start();
            // Asking whether stdout is a terminal writes nothing.
            if code.starts_with("//") {
                continue;
            }
            // Drop only the exempt call, not the line: a write beside it must still be seen.
            let code = code.replace("io::stdout().is_terminal()", "");
            if ROUND_IT.iter().any(|w| code.contains(w)) || code.contains("ratatui::try_") {
                found.push(format!("{}:{}: {code}", path.display(), number + 1));
            }
        }
    }
    assert!(found.is_empty(), "write through `tty`: {found:#?}");
}
