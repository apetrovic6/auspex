//! What is left of a `nix` error before it goes anywhere: nix prints values in errors.
//!
//! Kept: the message on the final error's first line and the `file:line:column` positions.
//! Dropped: source excerpts, traces and what they quote, the lines a message runs on to,
//! `Definition values` and all after it, what nix's own messages print bare (`VALUE_AFTER`),
//! and what is inside quotes unless it is a file path or follows the words that precede a name,
//! with all after it. When it is not clear which line is the message, none is; when quotes do not
//! pair up cleanly, all from the first one goes.

use auspex_domain::text::sanitize_line;

/// The column nix indents an error that follows a trace to.
const INDENT: usize = 7;
/// The most kept of a message, and of positions.
const MESSAGE_CHARS: usize = 300;
const POSITIONS: usize = 3;

/// Where nix's messages print a value or a source bare or in quotes that the value can break out
/// of (nix 2.35's formats): all after the words is dropped. A trailing quote only says that one
/// follows.
const VALUE_AFTER: [&str; 23] = [
    "integer overflow in ",
    "called with index ",
    "list of size ",
    "negative value given for ",
    "json number ",
    "NixInt argument ",
    "integer '",
    "string '",
    "string \"",
    "boolean '",
    "with value ",
    "of value ",
    "external value ",
    "attribute set '",
    "attribute name '",
    "values are ",
    "last read: ",
    "assertion ",
    "regular expression ",
    "unable to download ",
    "invalid derivation name: ",
    "invalid store path name",
    "while parsing TOML: ",
];

/// Where a value follows the kind of thing it is: the kind stays.
const VALUE_AFTER_KIND: [&str; 3] = ["but found ", "not a function but ", "cannot coerce "];

/// Formats that end in a bare text of their own.
const DETAIL_AFTER: [&str; 3] = [
    "JSON serialization error: ",
    "Bad String Context element",
    "not an absolute path: ",
];

/// The part of nix's stderr that says what went wrong, safe to show. `died` is when nix ended
/// before it had answered: then a trace line cannot be told from an error of its own.
#[must_use]
pub fn error_text(stderr: &[u8], died: bool) -> String {
    let text = String::from_utf8_lossy(stderr);
    // The bar keeps `sanitize_line` from trimming the indentation.
    let lines: Vec<String> = text
        .lines()
        .map(|l| sanitize_line(&format!("|{l}")).split_off(1))
        .collect();
    let start = lines
        .iter()
        .rposition(|l| l.starts_with("error:"))
        .filter(|&at| !died || !lines[..at].iter().any(|l| l.starts_with("trace: ")));
    let Some(start) = start else {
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

/// `at /nix/store/…/file.nix:3:7:`, and nothing else on the line. A configuration's own message
/// runs on at the same indentation as nix's positions, so the two cannot be told apart by where
/// they are: only a path nix would write is taken, one in the store or a flake's «reference».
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
            // `«string»` is auspex's own expression.
            .is_some_and(|p| {
                !p.contains(' ')
                    && (p.starts_with("/nix/store/")
                        || [
                            "«git+",
                            "«hg+",
                            "«github:",
                            "«gitlab:",
                            "«sourcehut:",
                            "«path:",
                            "«tarball+",
                            "«file+",
                        ]
                        .iter()
                        .any(|scheme| p.starts_with(scheme)))
            })
}

/// Cuts the values out of a message.
fn redact(message: &str) -> String {
    let mut text = message.to_owned();
    if let Some(at) = text.find("Definition values:") {
        text.truncate(at);
    }
    // The earliest place a value can start, and what to say there.
    let after_kind = VALUE_AFTER_KIND.iter().filter_map(|p| {
        let from = text.find(p)? + p.len();
        Some((from + text[from..].find(": ")?, ": …"))
    });
    let after = VALUE_AFTER
        .iter()
        .filter_map(|p| Some((text.find(p)? + p.trim_end_matches(['\'', '"']).len(), "…")));
    let detail = DETAIL_AFTER
        .iter()
        .filter_map(|p| Some((text.find(p)? + p.len(), "…")));
    if let Some((at, ellipsis)) = after_kind.chain(after).chain(detail).min_by_key(|c| c.0) {
        text.truncate(at);
        text.push_str(ellipsis);
    }
    let quoted = unquoted(text.trim_end());
    match quoted.char_indices().nth(MESSAGE_CHARS) {
        Some((at, _)) => format!("{}…", &quoted[..at]),
        None => quoted,
    }
}

/// A quoted part of a message: the places of its two quotes.
struct Quoted {
    open: usize,
    close: usize,
}

/// The quoted parts of `chars`, or, when the quotes do not pair up as nix writes them, the place
/// of the first one.
fn pairs(chars: &[char]) -> Result<Vec<Quoted>, usize> {
    let quote = |c: char| matches!(c, '"' | '\'' | '`');
    let at = |i: usize| chars.get(i).copied();
    // The apostrophe in "doesn't" and "nix's".
    let apostrophe = |i: usize| {
        chars[i] == '\''
            && i > 0
            && chars[i - 1].is_alphabetic()
            && matches!(at(i + 1), Some('t' | 's'))
            && !at(i + 2).is_some_and(|c| c.is_alphanumeric() || quote(c))
    };
    let mut found = Vec::new();
    let mut first = None;
    let mut i = 0;
    while i < chars.len() {
        let c = chars[i];
        if !quote(c) || apostrophe(i) {
            i += 1;
            continue;
        }
        let start = *first.get_or_insert(i);
        // `'` and a backtick open only where a word could start.
        if c != '"' && i > 0 && !matches!(chars[i - 1], ' ' | '(' | '[' | ':' | '=') {
            return Err(start);
        }
        let want = if c == '"' { '"' } else { '\'' };
        let mut escaped = false;
        let close = (i + 1..chars.len()).find(|&j| {
            let here = chars[j] == want && !escaped && !(want == '\'' && apostrophe(j));
            escaped = c == '"' && chars[j] == '\\' && !escaped;
            here
        });
        let Some(close) = close else {
            return Err(start);
        };
        // What nix writes after a closing quote. Not a letter, a symbol or another quote.
        if !matches!(
            at(close + 1),
            None | Some(' ' | ',' | '.' | ':' | ';' | ')' | ']' | '}' | '?')
        ) {
            return Err(start);
        }
        found.push(Quoted { open: i, close });
        i = close + 1;
    }
    Ok(found)
}

/// `text` up to its first quoted part that may not be shown, which becomes `…` and ends it.
fn unquoted(text: &str) -> String {
    let chars: Vec<char> = text.chars().collect();
    let take = |to: usize| chars[..to].iter().collect::<String>();
    match pairs(&chars) {
        Err(first) => format!("{}…", take(first)),
        Ok(found) => {
            for Quoted { open, close } in found {
                let inside: String = chars[open + 1..close].iter().collect();
                if !may_show(&take(open), &inside) {
                    return format!("{}…{}", take(open + 1), chars[close]);
                }
            }
            text.to_owned()
        }
    }
}

/// Whether quoted text is a file path, going by itself, or a name or a type, going by the words
/// nix and the module system write before one.
fn may_show(before: &str, inside: &str) -> bool {
    let file = !inside.contains(char::is_whitespace)
        && (inside.starts_with("/nix/store/")
            || (inside.starts_with('/')
                && std::path::Path::new(inside)
                    .extension()
                    .is_some_and(|e| e.eq_ignore_ascii_case("nix"))));
    let before = before.trim_end();
    let named = !inside.is_empty()
        && inside
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || "_-.'<>*\"".contains(c))
        && [
            "option",
            "definition of",
            "attribute",
            "variable",
            "argument",
        ]
        .iter()
        .any(|w| before.ends_with(w));
    let kind = before.ends_with("of type")
        && inside.len() <= 80
        && inside.chars().all(|c| c.is_ascii_lowercase() || c == ' ');
    file || named || kind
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
       at /nix/store/abc-x/cases.nix:9:55:
            8|   conflict = 1;
            9|   neighbour = let dbPassword = "NEIGHBOUR-SECRET"; in r.missing;
             |                                                       ^
"#;

    #[test]
    fn a_line_shaped_like_a_position_is_not_one() {
        let said = "error: boom\n       at /HUNTER:1:1:\n       at «HUNTER»:1:1:\n       \
                    at /nix/store/abc-source/a.nix:2:3:\n       at «git+file:///f»/b.nix:4:5:\n       at «hg+file:///h»/c.nix:1:1:";
        assert_eq!(
            error_text(said.as_bytes(), false),
            "error: boom\nat /nix/store/abc-source/a.nix:2:3:\nat «git+file:///f»/b.nix:4:5:\nat «hg+file:///h»/c.nix:1:1:"
        );
    }

    #[test]
    fn a_definition_of_the_wrong_type_shows_no_value() {
        assert_eq!(
            error_text(TYPED.as_bytes(), false),
            "error: A definition for option `my.db.password' is not of type `string'.\n\
             at /nix/store/abc-source/lib/modules.nix:1254:9:"
        );
    }

    #[test]
    fn source_excerpts_are_dropped() {
        assert_eq!(
            error_text(NEIGHBOUR.as_bytes(), false),
            "error: attribute 'missing' missing\nat /nix/store/abc-x/cases.nix:9:55:"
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
                "aborted with: …",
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
                "inner \"…\"",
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
                "error: attempt to call something which is not a function but a set: { pin = 4711; }",
                "attempt to call something which is not a function but a set: …",
            ),
            (
                "error: attempt to call something which is not a function but a path: /srv/HUNTER",
                "attempt to call something which is not a function but a path: …",
            ),
            (
                "error: integer overflow in adding 9223372036854775807 + 4711",
                "integer overflow in …",
            ),
            (
                "error: list index: called with index 4711",
                "list index: called with index …",
            ),
            (
                "error: string '\"HUNTER\"' is not equal to string '\"y\"'",
                "string …",
            ),
            (
                "error: [json.exception] invalid string; last read: '\"HUNTER-json'",
                "[json.exception] invalid string; last read: …",
            ),
            // The reviewer's values, with quotes of their own.
            (
                "error: string 'pa'$HUNTER2x' doesn't represent an absolute path",
                "string …",
            ),
            ("error: odd: 'pa'$HUNTER2x' is wrong", "odd: …"),
            ("error: odd: 'pa' HUNTER2x' is wrong", "odd: …"),
            ("error: odd: 'pa' HUNTER 'b' is wrong", "odd: '…'"),
            ("error: odd: \"pa\"HUNTER\" is wrong", "odd: …"),
            ("error: odd: 'pa\"HUNTER' is wrong", "odd: '…'"),
            ("error: odd: `pa`HUNTER' is wrong", "odd: `…'"),
            ("error: odd: 'pa`HUNTER` is wrong", "odd: …"),
            ("error: odd: 'pa''HUNTER' is wrong", "odd: …"),
            ("error: odd: ''HUNTER'' is wrong", "odd: …"),
            ("error: odd: x'HUNTER' is wrong", "odd: x…"),
            (
                "error: A definition for option `a.b' is not of type `one of \"a'b\", \"HUNTER\"'.",
                "A definition for option …",
            ),
            (
                "error: cannot compare a string with an integer; values are \"HUNTER\" and 4",
                "cannot compare a string with an integer; values are …",
            ),
            // An option root does not make a value an option.
            (
                "error: path '/nix/store/x-y' is not 'services.HUNTER'",
                "path '/nix/store/x-y' is not '…'",
            ),
            (
                "error: The option `services.nginx.enable' and a definition of `my.x' doesn't",
                "The option `services.nginx.enable' and a definition of `my.x' doesn't",
            ),
        ] {
            assert_eq!(
                error_text(said.as_bytes(), false),
                format!("error: {kept}"),
                "{said}"
            );
        }
    }

    #[test]
    fn without_an_error_line_of_nix_s_own_nothing_it_said_is_kept() {
        let none = "error: nix gave no error message";
        assert_eq!(error_text(b"HUNTER\n", true), none);
        assert_eq!(error_text(b"trace: x\nerror: HUNTER\n", true), none);
        assert_eq!(
            error_text(b"GC: out of memory\n", true),
            "error: out of memory"
        );
    }

    #[test]
    fn positions_in_auspex_s_own_expression_are_dropped() {
        let said =
            "error: boom\n at «string»:1:95:\n at /nix/store/a.nix:1:1:\n at «string»:1:121:";
        assert_eq!(
            error_text(said.as_bytes(), false),
            "error: boom\nat /nix/store/a.nix:1:1:"
        );
    }

    #[test]
    fn a_quoted_marker_never_comes_out() {
        const PIECES: [&str; 22] = [
            "'", "\"", "`", "''", " ", " ", " ", " ", "a", "value", "is", "not", "t", "s", ": ",
            "(", ")", ".", ",", "=", "\\", "$",
        ];
        // Xorshift: the same texts on every run.
        let mut seed = 0x2545_f491_4f6c_dd1d_u64;
        let mut below = move |n: usize| {
            seed ^= seed << 13;
            seed ^= seed >> 7;
            seed ^= seed << 17;
            usize::try_from(seed % n as u64).unwrap_or_default()
        };
        for _ in 0..200_000 {
            let mut pieces: Vec<&str> = (0..below(12))
                .map(|_| PIECES[below(PIECES.len())])
                .collect();
            let quote = ["'", "\"", "`", "''"][below(4)];
            let marker = format!("{quote}MARKER{quote}");
            pieces.insert(below(pieces.len() + 1), &marker);
            let said = format!("error: {}", pieces.concat());
            let shown = error_text(said.as_bytes(), false);
            assert!(!shown.contains("MARKER"), "{said:?} gave {shown:?}");
        }
    }
}
