//! What is left of a `nix` error before it goes anywhere: nix prints values in errors.
//!
//! Kept: the message on the final error's first line and the `file:line:column` positions.
//! Dropped: source excerpts, traces and what they quote, the lines a message runs on to,
//! `Definition values` and all after it, a value printed after `but found`, `cannot coerce` or
//! `values are`, and what is inside quotes unless it is an option path, a name or a file path.
//! When it is not clear which line is the message, none is.

use auspex_domain::text::sanitize_line;

/// The column nix indents an error that follows a trace to.
const INDENT: usize = 7;
/// The most kept of a message, and of positions.
const MESSAGE_CHARS: usize = 300;
const POSITIONS: usize = 3;

/// Roots of the option paths worth showing inside quotes.
const OPTION_ROOTS: [&str; 18] = [
    "assertions",
    "boot",
    "clan",
    "documentation",
    "environment",
    "fileSystems",
    "fonts",
    "hardware",
    "networking",
    "nix",
    "nixpkgs",
    "programs",
    "security",
    "services",
    "system",
    "systemd",
    "users",
    "virtualisation",
];

/// The part of nix's stderr that says what went wrong, safe to show.
#[must_use]
pub fn error_text(stderr: &[u8]) -> String {
    let text = String::from_utf8_lossy(stderr);
    // The bar keeps `sanitize_line` from trimming the indentation.
    let lines: Vec<String> = text
        .lines()
        .map(|l| sanitize_line(&format!("|{l}")).split_off(1))
        .collect();
    let Some(start) = lines.iter().rposition(|l| l.starts_with("error:")) else {
        return if text.contains("out of memory") {
            "error: out of memory".to_owned()
        } else {
            "error: nix gave no error message".to_owned()
        };
    };
    let block = &lines[start..];
    let end = block
        .iter()
        .position(|l| l.contains("Definition values:"))
        .map_or(block.len(), |i| i + 1);
    let mut positions: Vec<&str> = block[..end]
        .iter()
        .map(|l| l.trim())
        .filter(|l| is_position(l))
        .collect();
    positions.drain(..positions.len().saturating_sub(POSITIONS));
    let mut out = format!("error: {}", message(block));
    for at in positions {
        out.push('\n');
        out.push_str(at);
    }
    out
}

fn message(block: &[String]) -> String {
    let after = |l: &str| {
        l.strip_prefix("error:")
            .map(str::trim)
            .unwrap_or_default()
            .to_owned()
    };
    let first = block.first().map(|l| after(l)).unwrap_or_default();
    if !first.is_empty() {
        return redact(&first);
    }
    // After a trace. A multi-line trace or message can hold a line that looks like the error:
    // with two there is no telling which is nix's.
    let mut found = block.iter().skip(1).filter(|l| {
        l.len() - l.trim_start().len() == INDENT && l.trim_start().starts_with("error:")
    });
    match (found.next(), found.next()) {
        (Some(line), None) => redact(&after(line.trim_start())),
        (Some(_), Some(_)) => {
            "the message is hidden: it cannot be told from quoted values".to_owned()
        }
        _ => "nix gave no error message".to_owned(),
    }
}

/// `at /path/file.nix:3:7:`, and nothing else on the line.
fn is_position(line: &str) -> bool {
    let Some(rest) = line.strip_prefix("at ").and_then(|l| l.strip_suffix(':')) else {
        return false;
    };
    let mut parts = rest.rsplitn(3, ':');
    let number =
        |p: Option<&str>| p.is_some_and(|p| !p.is_empty() && p.bytes().all(|b| b.is_ascii_digit()));
    number(parts.next())
        && number(parts.next())
        && parts
            .next()
            .is_some_and(|p| p.starts_with(['/', '«']) && !p.contains(' '))
}

/// Cuts the values out of a message.
fn redact(message: &str) -> String {
    let mut text = message.to_owned();
    if let Some(at) = text.find("Definition values:") {
        text.truncate(at);
    }
    // What follows these is a value, printed bare.
    for (phrase, until) in [
        ("but found ", ": "),
        ("cannot coerce ", ": "),
        ("values are ", ""),
    ] {
        if let Some(at) = text.find(phrase) {
            let from = at + phrase.len();
            if let Some(cut) = text[from..].find(until) {
                text.truncate(from + cut);
                text.push_str(if until.is_empty() { "…" } else { ": …" });
            }
        }
    }
    let quoted = unquoted(text.trim_end());
    match quoted.char_indices().nth(MESSAGE_CHARS) {
        Some((at, _)) => format!("{}…", &quoted[..at]),
        None => quoted,
    }
}

/// `text` with what is inside quotes replaced by `…`, unless it may be shown.
fn unquoted(text: &str) -> String {
    let chars: Vec<char> = text.chars().collect();
    let mut out = String::new();
    let mut i = 0;
    while let Some(&c) = chars.get(i) {
        out.push(c);
        i += 1;
        let opens = match c {
            '"' => true,
            // Not the apostrophe in "doesn't".
            '\'' | '`' => i < 2 || matches!(chars[i - 2], ' ' | '(' | '[' | ':' | '='),
            _ => false,
        };
        if !opens {
            continue;
        }
        let close = if c == '"' { '"' } else { '\'' };
        let mut escaped = false;
        let end = (i..chars.len()).find(|&j| {
            let here = chars[j] == close
                && !escaped
                && (c == '"' || !chars.get(j + 1).is_some_and(|n| n.is_alphanumeric()));
            escaped = c == '"' && chars[j] == '\\' && !escaped;
            here
        });
        let Some(end) = end else {
            out.push('…');
            break;
        };
        let inside: String = chars[i..end].iter().collect();
        if may_show(&out[..out.len() - c.len_utf8()], &inside) {
            out.push_str(&inside);
        } else {
            out.push('…');
        }
        out.push(chars[end]);
        i = end + 1;
    }
    out
}

/// Whether quoted text is a file path, an option path or a name, going by it and by the words
/// before it.
fn may_show(before: &str, inside: &str) -> bool {
    let file = !inside.contains(char::is_whitespace)
        && (inside.starts_with("/nix/store/")
            || (inside.starts_with('/')
                && std::path::Path::new(inside)
                    .extension()
                    .is_some_and(|e| e.eq_ignore_ascii_case("nix"))));
    let name = !inside.is_empty()
        && inside
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || "_-.'<>*\"".contains(c));
    let option = name
        && inside
            .split_once('.')
            .is_some_and(|(root, _)| OPTION_ROOTS.contains(&root));
    let before = before.trim_end();
    let named = name
        && ["option", "attribute", "variable", "argument"]
            .iter()
            .any(|w| before.ends_with(w));
    let kind = before.ends_with("of type")
        && inside.len() <= 80
        && inside.chars().all(|c| c.is_ascii_lowercase() || c == ' ');
    file || option || named || kind
}

#[cfg(test)]
mod tests {
    use super::*;

    /// As nix 2.35 printed them, excerpts and all.
    const TYPED: &str = r#"error:
       … while evaluating the attribute 'value'
         at /nix/store/abc-source/lib/modules.nix:1254:9:
         1253|         options = [ ];
         1254|         value = addErrorContext "while evaluating the option `${showOption loc}':" (
             |         ^

       … while evaluating the option `my.db.url':

       (stack trace truncated; use '--show-trace' to show the full, detailed trace)

       error: A definition for option `my.db.password' is not of type `string'. Definition values:
       - In `<unknown-file>':
           [
             "HUNTER-IN-ERROR"
           ]
"#;

    const NEIGHBOUR: &str = r#"error: attribute 'missing' missing
       at /tmp/x/cases.nix:9:55:
            8|   conflict = 1;
            9|   neighbour = let dbPassword = "NEIGHBOUR-SECRET"; in r.missing;
             |                                                       ^
"#;

    #[test]
    fn a_definition_of_the_wrong_type_shows_no_value() {
        assert_eq!(
            error_text(TYPED.as_bytes()),
            "error: A definition for option `my.db.password' is not of type `string'.\n\
             at /nix/store/abc-source/lib/modules.nix:1254:9:"
        );
    }

    #[test]
    fn source_excerpts_are_dropped() {
        assert_eq!(
            error_text(NEIGHBOUR.as_bytes()),
            "error: attribute 'missing' missing\nat /tmp/x/cases.nix:9:55:"
        );
    }

    #[test]
    fn values_are_cut_from_messages() {
        for (said, kept) in [
            // A message on several lines, and abort's quote that never closes.
            (
                "error: first line\n       HUNTER-second\n       error: HUNTER-third",
                "first line",
            ),
            (
                "error:\n\n       error: aborted with: 'HUNTER-a\n       HUNTER-b'",
                "aborted with: '…",
            ),
            // A trace value, before the error and inside its trace.
            (
                "trace: x\nerror: HUNTER-trace\nerror:\n\n       error: real",
                "real",
            ),
            (
                "error:\n       … ctx\n       error: HUNTER-ctx\n\n       error: real",
                "the message is hidden: it cannot be told from quoted values",
            ),
            (
                "error:\n       … while doing \"HUNTER-ctx\"\n\n       error: inner \"HUNTER-q\" failed",
                "inner \"…\" failed",
            ),
            (
                "error: cannot coerce a set to a string: { dbPassword = \"HUNTER\"; }",
                "cannot coerce a set to a string: …",
            ),
            (
                "error: expected a list but found an integer: 4711",
                "expected a list but found an integer: …",
            ),
            (
                "error: string '\"HUNTER\"' is not equal to string '\"y\"'",
                "string '…' is not equal to string '…'",
            ),
            (
                "error: [json.exception] invalid string; last read: '\"HUNTER-json'",
                "[json.exception] invalid string; last read: '…'",
            ),
            (
                "error: string 'HUNTER-rel' doesn't represent an absolute path",
                "string '…' doesn't represent an absolute path",
            ),
            (
                "error: bad \"a\\\"HUNTER\" and \"HUNTER",
                "bad \"…\" and \"…",
            ),
            (
                "error: cannot compare a string with an integer; values are \"HUNTER\" and 4",
                "cannot compare a string with an integer; values are …",
            ),
            (
                "error: path '/nix/store/x-y' and \"services.nginx.enable\" but 'hunter.2'",
                "path '/nix/store/x-y' and \"services.nginx.enable\" but '…'",
            ),
        ] {
            assert_eq!(
                error_text(said.as_bytes()),
                format!("error: {kept}"),
                "{said}"
            );
        }
    }

    #[test]
    fn without_an_error_line_nothing_nix_said_is_kept() {
        assert_eq!(error_text(b"HUNTER\n"), "error: nix gave no error message");
        assert_eq!(error_text(b"GC: out of memory\n"), "error: out of memory");
    }
}
