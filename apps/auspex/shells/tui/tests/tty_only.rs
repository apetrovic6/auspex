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
    let mut found = Vec::new();
    for entry in std::fs::read_dir(&src).unwrap() {
        let path = entry.unwrap().path();
        if path.file_name().is_some_and(|n| n == "tty.rs") {
            continue;
        }
        let text = std::fs::read_to_string(&path).unwrap();
        for (number, line) in text.lines().enumerate() {
            let code = line.trim_start();
            // Asking whether stdout is a terminal writes nothing.
            if code.starts_with("//") || code.contains("io::stdout().is_terminal()") {
                continue;
            }
            if ROUND_IT.iter().any(|w| code.contains(w)) || code.contains("ratatui::try_") {
                found.push(format!("{}:{}: {code}", path.display(), number + 1));
            }
        }
    }
    assert!(found.is_empty(), "write through `tty`: {found:#?}");
}
