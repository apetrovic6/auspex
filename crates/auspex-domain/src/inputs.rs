//! The direct inputs of a flake, from the bytes of its `flake.lock`: how old what is locked is,
//! where it comes from, and whether an update of the lock would move it.
//!
//! The file is anyone's to write, so nothing in it is trusted: every string is made safe and cut,
//! an address is shown right or as `(hidden)`, never with its user info or query, `follows` paths
//! are walked with a step budget (they can loop), long names are refused, and the number of rows
//! is capped.
//!
//! An age is that of `locked.lastModified`: the date of the locked commit, and for a tarball or a
//! path that of its newest file. It says neither when the lock was updated nor whether anything
//! newer exists.

use std::collections::{BTreeSet, VecDeque};

use serde_json::{Map, Value};

use crate::history::utc;
use crate::text::sanitize_line;

/// The only lock format read. Nix has written it since 2.4; an older one has other `follows`
/// paths, and a newer one is not known.
const VERSION: u64 = 7;

/// The most rows kept: the oldest. The rest are counted.
pub const MAX_ROWS: usize = 500;

/// The most characters kept of a name, and of a source.
const MAX_NAME: usize = 100;
const MAX_SOURCE: usize = 200;

/// The most steps (and waiting path segments) one `follows` path is walked.
const MAX_STEPS: usize = 1000;

/// The longest node or input name read. Every step of a `follows` compares names, so a huge one
/// would buy minutes of work with a small file; real ones are a few dozen bytes.
const MAX_NAME_BYTES: usize = 1000;

/// What is said when `stop` ends the work.
const STOPPED: &str = "reading flake.lock timed out";

/// The last second of the year 9999: a later time is not a date.
const MAX_TIME: i64 = 253_402_300_799;

/// Where a `follows` path ends.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Target {
    /// At an input that is there.
    Found,
    /// At a name that is not there.
    Nowhere,
    /// Nowhere either: it goes round.
    Loops,
}

/// What an input is.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Locked {
    /// A node of its own.
    Node {
        /// `locked.lastModified`, Unix seconds; `None` when missing or not a time.
        modified: Option<i64>,
        /// Where it comes from, short and without credentials; empty when not said.
        source: String,
        /// The first eight characters of the locked revision; empty when there is none.
        rev: String,
        /// The flake itself names a revision: an update of the lock leaves it.
        pinned: bool,
    },
    /// Only another input, named by its path from the root (`a/b`); no age of its own.
    Follows {
        /// The path; empty for the flake itself.
        path: String,
        /// Whether it leads anywhere.
        target: Target,
    },
    /// The lock names a node it does not hold, or something that is no input at all.
    Missing,
}

/// One direct input.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Input {
    /// Its name.
    pub name: String,
    /// What it is.
    pub locked: Locked,
}

/// The inputs of one lock file.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Inputs {
    /// Direct inputs: unknown age first, then oldest first, then those that only follow.
    pub rows: Vec<Input>,
    /// How many direct inputs there are, shown or not.
    pub direct: usize,
    /// Inputs of inputs that are not direct ones.
    pub transitive: usize,
    /// The oldest time of all direct inputs.
    pub oldest: Option<i64>,
    /// Direct inputs that should have an age and have none.
    pub unknown: usize,
}

/// How old something is at `now`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Age {
    /// Whole days.
    Days(i64),
    /// Dated later than now: a clock is wrong.
    Future,
}

/// The age at `now` of what was dated `modified`.
#[must_use]
pub const fn age(now: i64, modified: i64) -> Age {
    if modified > now {
        Age::Future
    } else {
        Age::Days(now.saturating_sub(modified) / 86_400)
    }
}

/// `2026-12-01`, in UTC.
#[must_use]
pub fn date(modified: i64) -> String {
    let mut text = utc(modified.clamp(0, MAX_TIME));
    text.truncate(10);
    text
}

fn cut(text: &str, max: usize) -> String {
    let clean = sanitize_line(text);
    if clean.chars().count() <= max {
        return clean;
    }
    let mut out: String = clean.chars().take(max - 1).collect();
    out.push('…');
    out
}

/// Whether what follows a host is nothing or a port number. `user:secret` with no `@` is not.
fn port_ok(authority: &str) -> bool {
    let after = match authority.strip_prefix('[') {
        Some(v6) => match v6.split_once(']') {
            Some((_, after)) => after,
            None => return false,
        },
        None => authority.find(':').map_or("", |at| &authority[at..]),
    };
    after.is_empty()
        || after
            .strip_prefix(':')
            .is_some_and(|port| !port.is_empty() && port.bytes().all(|b| b.is_ascii_digit()))
}

/// An address without user info, query and fragment, or `(hidden)`: never another address than
/// the one written.
///
/// Where the user info ends is only certain when no `/`, `?` or `#` stands before the last `@`,
/// and an encoded `@`, `?` or `#` may be one that was meant, so both hide the address.
fn scrub(text: &str) -> String {
    let (scheme, rest) = match text.split_once("://") {
        Some((s, r))
            if !s.is_empty()
                && s.chars()
                    .all(|c| c.is_ascii_alphanumeric() || "+-.".contains(c)) =>
        {
            (format!("{s}://"), r)
        }
        Some(_) => return "(hidden)".to_owned(),
        None => (String::new(), text),
    };
    let hidden = || format!("{scheme}(hidden)");
    let lower = rest.to_ascii_lowercase();
    if ["%40", "%3f", "%23"].iter().any(|e| lower.contains(e)) {
        return hidden();
    }
    let rest = match rest.rfind('@') {
        Some(at) if rest[..at].contains(['/', '?', '#']) => return hidden(),
        Some(at) => &rest[at + 1..],
        None => rest,
    };
    let rest = &rest[..rest.find(['?', '#']).unwrap_or(rest.len())];
    if !port_ok(&rest[..rest.find('/').unwrap_or(rest.len())]) {
        return hidden();
    }
    format!("{scheme}{rest}")
}

/// What is no address (a path, a ref, a name) is left as it is, unless it holds one. Made safe
/// first: a control character must not keep `://` from being seen.
fn plain(text: &str) -> String {
    let clean = sanitize_line(text);
    if clean.contains("://") {
        scrub(&clean)
    } else {
        clean
    }
}

fn text<'a>(map: Option<&'a Map<String, Value>>, key: &str) -> Option<&'a str> {
    map?.get(key)?.as_str().filter(|s| !s.is_empty())
}

fn is_commit(text: &str) -> bool {
    matches!(text.len(), 40 | 64) && text.bytes().all(|b| b.is_ascii_hexdigit())
}

fn source(locked: Option<&Map<String, Value>>, original: Option<&Map<String, Value>>) -> String {
    let get = |key| text(locked, key).or_else(|| text(original, key));
    let Some(kind) = get("type") else {
        return String::new();
    };
    // Each part is scrubbed by itself, and the whole is cut.
    let part = |key| get(key).map(|t| scrub(&sanitize_line(t)));
    let out = match kind {
        "github" | "gitlab" | "sourcehut" => {
            let mut out = format!("{kind}:");
            if let Some(host) = part("host") {
                out.push_str(&host);
                out.push('/');
            }
            out.push_str(&part("owner").unwrap_or_default());
            out.push('/');
            out.push_str(&part("repo").unwrap_or_default());
            // The branch or tag the flake asks for; a commit id is the revision column's.
            if let Some(r) = text(original, "ref").filter(|r| !is_commit(r)) {
                out.push('/');
                out.push_str(&plain(r));
            }
            out
        }
        "indirect" => format!("flake:{}", part("id").unwrap_or_default()),
        "path" => format!("path:{}", get("path").map(plain).unwrap_or_default()),
        _ => {
            let kind = scrub(&sanitize_line(kind));
            match part("url") {
                Some(url) => format!("{kind} {url}"),
                None => kind,
            }
        }
    };
    cut(&out, MAX_SOURCE)
}

fn node(value: &Map<String, Value>) -> Locked {
    let locked = value.get("locked").and_then(Value::as_object);
    let original = value.get("original").and_then(Value::as_object);
    let modified = locked
        .and_then(|l| l.get("lastModified"))
        .and_then(Value::as_i64)
        .filter(|t| (1..=MAX_TIME).contains(t));
    let rev = text(locked, "rev")
        .filter(|r| r.bytes().all(|b| b.is_ascii_hexdigit()))
        .map(|r| r.chars().take(8).collect())
        .unwrap_or_default();
    let pinned = text(original, "rev").is_some() || text(original, "ref").is_some_and(is_commit);
    Locked::Node {
        modified,
        source: source(locked, original),
        rev,
        pinned,
    }
}

fn inputs_of<'a>(nodes: &'a Map<String, Value>, name: &str) -> Option<&'a Map<String, Value>> {
    nodes.get(name)?.get("inputs")?.as_object()
}

/// Walks a `follows` path from the root. A segment may itself be a `follows`, which is walked in
/// its place, so the path can grow and can go round. `None` when `stop` said so.
fn resolve(
    nodes: &Map<String, Value>,
    root: &str,
    path: &[Value],
    stop: &dyn Fn() -> bool,
) -> Option<Target> {
    if path.len() > MAX_STEPS {
        return Some(Target::Loops);
    }
    let mut waiting: VecDeque<&Value> = path.iter().collect();
    let mut at = root;
    for _ in 0..MAX_STEPS {
        if stop() {
            return None;
        }
        let Some(segment) = waiting.pop_front() else {
            return Some(Target::Found);
        };
        let next = segment
            .as_str()
            .and_then(|s| inputs_of(nodes, at).and_then(|i| i.get(s)));
        match next {
            Some(Value::String(name)) if nodes.contains_key(name) => at = name,
            Some(Value::Array(inner)) => {
                if inner.len() + waiting.len() > MAX_STEPS {
                    return Some(Target::Loops);
                }
                for segment in inner.iter().rev() {
                    waiting.push_front(segment);
                }
                at = root;
            }
            _ => return Some(Target::Nowhere),
        }
    }
    Some(Target::Loops)
}

/// Whether any name of a node or of an input, or in a `follows` path, is over the limit.
fn long_name(nodes: &Map<String, Value>, stop: &dyn Fn() -> bool) -> Result<bool, String> {
    let long = |s: &str| s.len() > MAX_NAME_BYTES;
    for (name, node) in nodes {
        if stop() {
            return Err(STOPPED.to_owned());
        }
        let inputs = node.get("inputs").and_then(Value::as_object);
        if long(name)
            || inputs.into_iter().flatten().any(|(input, value)| {
                long(input)
                    || match value {
                        Value::String(target) => long(target),
                        Value::Array(path) => path.iter().filter_map(Value::as_str).any(long),
                        _ => false,
                    }
            })
        {
            return Ok(true);
        }
    }
    Ok(false)
}

/// Nodes reached from the root by name, the root left out.
fn reached<'a>(nodes: &'a Map<String, Value>, root: &'a str) -> BTreeSet<&'a str> {
    let mut seen = BTreeSet::from([root]);
    let mut todo = vec![root];
    while let Some(name) = todo.pop() {
        for next in inputs_of(nodes, name)
            .into_iter()
            .flat_map(Map::values)
            .filter_map(Value::as_str)
        {
            if nodes.contains_key(next) && seen.insert(next) {
                todo.push(next);
            }
        }
    }
    seen.remove(root);
    seen
}

/// A row before it is made: only the rows that are kept have their `follows` walked.
enum Raw<'a> {
    Node(Locked),
    Follows(&'a [Value]),
    Missing,
}

impl Raw<'_> {
    /// Unknown age, then by age, then those with none of their own.
    const fn order(&self) -> (u8, i64) {
        match self {
            Self::Node(Locked::Node {
                modified: Some(t), ..
            }) => (1, *t),
            Self::Node(_) | Self::Missing => (0, 0),
            Self::Follows(_) => (2, 0),
        }
    }
}

/// A kept row, its `follows` walked.
fn row(
    nodes: &Map<String, Value>,
    root: &str,
    name: &str,
    raw: Raw<'_>,
    stop: &dyn Fn() -> bool,
) -> Result<Input, String> {
    if stop() {
        return Err(STOPPED.to_owned());
    }
    let locked = match raw {
        Raw::Node(locked) => locked,
        Raw::Missing => Locked::Missing,
        Raw::Follows(path) => {
            let joined = path
                .iter()
                .take(MAX_NAME)
                .map(|s| s.as_str().unwrap_or("?"))
                .collect::<Vec<_>>()
                .join("/");
            Locked::Follows {
                target: resolve(nodes, root, path, stop).ok_or(STOPPED)?,
                path: cut(&plain(&joined), MAX_NAME),
            }
        }
    };
    Ok(Input {
        name: cut(&plain(name), MAX_NAME),
        locked,
    })
}

/// The direct inputs in the bytes of a `flake.lock`.
///
/// `stop` is asked between the steps of the work: when it says so, the work ends.
///
/// # Errors
///
/// A sentence saying why the file is not a lock file that can be read, or that `stop` ended it.
pub fn parse_lock(bytes: &[u8], stop: &dyn Fn() -> bool) -> Result<Inputs, String> {
    let broken = |what: &str| format!("flake.lock is broken: {what}");
    // serde_json stops at a nesting of 128, so a hostile file cannot exhaust the stack.
    let value: Value = serde_json::from_slice(bytes).map_err(|e| {
        broken(&format!(
            "not JSON (line {}, column {})",
            e.line(),
            e.column()
        ))
    })?;
    let Some(version) = value.get("version").and_then(Value::as_u64) else {
        return Err(broken("it has no version number"));
    };
    if version != VERSION {
        return Err(format!(
            "flake.lock has version {version}; only version {VERSION} is read"
        ));
    }
    let nodes = value
        .get("nodes")
        .and_then(Value::as_object)
        .ok_or_else(|| broken("it has no nodes"))?;
    if long_name(nodes, stop)? {
        return Err(broken(&format!(
            "it has a name over {MAX_NAME_BYTES} bytes"
        )));
    }
    let root = value
        .get("root")
        .and_then(Value::as_str)
        .ok_or_else(|| broken("it names no root"))?;
    let root_node = nodes
        .get(root)
        .and_then(Value::as_object)
        .ok_or_else(|| broken("its root is not among its nodes"))?;
    let direct = match root_node.get("inputs") {
        None => None,
        Some(v) => Some(
            v.as_object()
                .ok_or_else(|| broken("the root's inputs are no table"))?,
        ),
    };

    let mut named = BTreeSet::new();
    let mut raw: Vec<(&str, Raw<'_>)> = direct
        .into_iter()
        .flatten()
        .map(|(name, value)| {
            let raw = match value {
                Value::Array(path) => Raw::Follows(path),
                Value::String(target) => {
                    named.insert(target.as_str());
                    nodes
                        .get(target)
                        .and_then(Value::as_object)
                        .map_or(Raw::Missing, |n| Raw::Node(node(n)))
                }
                _ => Raw::Missing,
            };
            (name.as_str(), raw)
        })
        .collect();
    let count = raw.len();
    let unknown = raw.iter().filter(|(_, r)| r.order().0 == 0).count();
    let oldest = raw
        .iter()
        .filter_map(|(_, r)| Some(r.order()).filter(|o| o.0 == 1).map(|o| o.1))
        .min();
    raw.sort_by(|a, b| (a.1.order(), a.0).cmp(&(b.1.order(), b.0)));
    raw.truncate(MAX_ROWS);
    let rows = raw
        .into_iter()
        .map(|(name, raw)| row(nodes, root, name, raw, stop))
        .collect::<Result<Vec<_>, _>>()?;
    Ok(Inputs {
        rows,
        direct: count,
        transitive: reached(nodes, root)
            .into_iter()
            .filter(|n| !named.contains(n))
            .count(),
        oldest,
        unknown,
    })
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    const HEX: &str = "0123456789abcdef0123456789abcdef01234567";

    fn lock(nodes: &Value) -> Inputs {
        parse_lock(
            json!({"version": 7, "root": "root", "nodes": nodes})
                .to_string()
                .as_bytes(),
            &|| false,
        )
        .unwrap()
    }

    fn github(modified: i64, original: &Value) -> Value {
        json!({
            "locked": {"type": "github", "owner": "o", "repo": "r", "rev": HEX,
                       "lastModified": modified},
            "original": original,
        })
    }

    fn row<'a>(inputs: &'a Inputs, name: &str) -> &'a Locked {
        &inputs.rows.iter().find(|r| r.name == name).unwrap().locked
    }

    #[test]
    fn unknown_first_then_oldest_then_follows_and_transitive_inputs_are_a_number() {
        let plain = json!({"type": "github"});
        let mut b = github(200, &plain);
        b["inputs"] = json!({"deep": "deep", "same": "a"});
        let inputs = lock(&json!({
            "root": {"inputs": {"b": "b", "a": "a", "f": ["b", "deep"], "u": "u", "g": "gone"}},
            "a": github(300, &plain),
            "b": b,
            "u": {"locked": {"type": "path", "path": "/x"}},
            "deep": {"inputs": {"deeper": "deeper"}},
            "deeper": {},
            "unreachable": {},
        }));
        let names: Vec<&str> = inputs.rows.iter().map(|r| r.name.as_str()).collect();
        assert_eq!(names, ["g", "u", "b", "a", "f"]);
        assert_eq!(inputs.direct, 5);
        assert_eq!(inputs.transitive, 2);
        assert_eq!(inputs.oldest, Some(200));
        assert_eq!(inputs.unknown, 2);
        assert_eq!(*row(&inputs, "g"), Locked::Missing);
        assert_eq!(
            *row(&inputs, "f"),
            Locked::Follows {
                path: "b/deep".to_owned(),
                target: Target::Found
            }
        );
        assert_eq!(
            *row(&inputs, "a"),
            Locked::Node {
                modified: Some(300),
                source: "github:o/r".to_owned(),
                rev: "01234567".to_owned(),
                pinned: false,
            }
        );
    }

    #[test]
    fn pinned_is_a_revision_or_a_full_commit_id_in_original() {
        let pinned = |original: Value| {
            let inputs = lock(&json!({
                "root": {"inputs": {"a": "a"}},
                "a": github(1, &original),
            }));
            matches!(row(&inputs, "a"), Locked::Node { pinned: true, .. })
        };
        assert!(pinned(json!({"rev": HEX})));
        assert!(pinned(json!({"ref": HEX})));
        assert!(pinned(json!({"ref": "a".repeat(64)})));
        assert!(!pinned(json!({"ref": "nixos-unstable"})));
        assert!(!pinned(json!({"ref": "abcdef12"})));
        assert!(!pinned(json!({"ref": "g".repeat(40)})));
        assert!(!pinned(json!({})));
    }

    #[test]
    fn follows_that_loop_or_lead_nowhere_end() {
        let many: Vec<&str> = std::iter::repeat_n("wide", 900).collect();
        let inputs = lock(&json!({
            "root": {"inputs": {
                "self": ["self"],
                "ping": ["pong"],
                "pong": ["ping"],
                "grow": ["grow", "x"],
                "wide": many,
                "dead": ["n", "none"],
                "number": [1],
                "root": [],
                "n": "n",
                "odd": 4,
            }},
            "n": {},
        }));
        let target = |name| match row(&inputs, name) {
            Locked::Follows { target, .. } => *target,
            other => panic!("{other:?}"),
        };
        for name in ["self", "ping", "pong", "grow", "wide"] {
            assert_eq!(target(name), Target::Loops, "{name}");
        }
        assert_eq!(target("dead"), Target::Nowhere);
        assert_eq!(target("number"), Target::Nowhere);
        assert_eq!(target("root"), Target::Found);
        assert_eq!(*row(&inputs, "odd"), Locked::Missing);
    }

    #[test]
    fn a_cycle_of_nodes_is_counted_once() {
        let inputs = lock(&json!({
            "root": {"inputs": {"a": "a"}},
            "a": {"inputs": {"b": "b", "back": "root"}},
            "b": {"inputs": {"a": "a", "b": "b"}},
        }));
        assert_eq!(inputs.transitive, 1);
    }

    #[test]
    fn an_address_is_shown_right_or_hidden() {
        for (given, shown) in [
            ("https://host/x", "https://host/x"),
            ("https://host:8443/x", "https://host:8443/x"),
            ("ssh://git@[::1]:22/x", "ssh://[::1]:22/x"),
            ("https://[::1]/x", "https://[::1]/x"),
            ("file:///srv/repo", "file:///srv/repo"),
            (
                "https://user:secret@host/x?token=secret#secret",
                "https://host/x",
            ),
            ("https://host/x?token=secret", "https://host/x"),
            ("ssh://a@b@host/x", "ssh://host/x"),
            ("https://user:se/cret@host/x", "https://(hidden)"),
            ("https://user:se?cret@host/x", "https://(hidden)"),
            ("https://user:se#cret@host/x", "https://(hidden)"),
            ("https://host/x?token=se@cret", "https://(hidden)"),
            (
                "https://evil.example/@github.com/NixOS/x.tar.gz",
                "https://(hidden)",
            ),
            (
                "https://registry.npmjs.org/@types/node/-/n.tgz",
                "https://(hidden)",
            ),
            ("file:///home/me/a@b/fleet", "file://(hidden)"),
            ("https://user:secret%40host/x", "https://(hidden)"),
            ("https://user%3Asecret%40host/x", "https://(hidden)"),
            ("https://host/x%3Ftoken=secret", "https://(hidden)"),
            ("https://host/x%3ftoken=secret", "https://(hidden)"),
            ("https://host/x%23secret", "https://(hidden)"),
            ("https://user:secret", "https://(hidden)"),
            ("https://user:secret/x", "https://(hidden)"),
            ("https://host:/x", "https://(hidden)"),
            ("https://[::1]secret/x", "https://(hidden)"),
            ("git@host:o/r", "(hidden)"),
            ("user:secret@host://x", "(hidden)"),
        ] {
            assert_eq!(scrub(given), shown, "{given}");
        }
        for original in [
            json!({"type": "git", "url": "https://me:secret@host/r?token=secret"}),
            json!({"type": "tarball", "url": "https://secret@host/r.tar.gz"}),
            json!({"type": "github", "owner": "secret@o", "repo": "r?secret",
                   "host": "secret@h", "ref": "https://secret@h"}),
            json!({"type": "path", "path": "https://u:secret@h/p"}),
            json!({"type": "path", "path": "https:/\u{7}/u:secret@h/p"}),
            json!({"type": "indirect", "id": "secret@nixpkgs"}),
            json!({"type": "secret@mercurial"}),
        ] {
            let inputs = lock(&json!({
                "root": {"inputs": {"a": "a"}},
                "a": {"locked": original},
            }));
            let shown = format!("{inputs:?}");
            assert!(!shown.contains("secret"), "{shown}");
        }
    }

    #[test]
    fn a_path_and_a_ref_are_no_addresses() {
        let inputs = lock(&json!({
            "root": {"inputs": {"p": "p", "q": "q", "r": "r", "s": "s"}},
            "p": {"locked": {"type": "path", "path": "/home/me@work/a?b/c#d"}},
            "q": {"locked": {"type": "path", "path": "/data/%40"}},
            "r": github(1, &json!({"ref": "release@1.2"})),
            "s": github(2, &json!({"ref": "feat#12"})),
        }));
        let source = |name| match row(&inputs, name) {
            Locked::Node { source, .. } => source.clone(),
            other => panic!("{other:?}"),
        };
        assert_eq!(source("p"), "path:/home/me@work/a?b/c#d");
        assert_eq!(source("q"), "path:/data/%40");
        assert_eq!(source("r"), "github:o/r/release@1.2");
        assert_eq!(source("s"), "github:o/r/feat#12");
    }

    #[test]
    fn a_name_or_a_follows_path_that_holds_an_address_is_scrubbed() {
        let inputs = lock(&json!({
            "root": {"inputs": {
                "https://u:secret@h/x": "a",
                "f": ["https://u:secret@h"],
                "g": ["https:", "", "u:secret@h"],
            }},
            "a": {},
        }));
        let shown = format!("{inputs:?}");
        assert!(!shown.contains("secret"), "{shown}");
        assert_eq!(inputs.rows[0].name, "https://h/x");
    }

    #[test]
    fn a_follows_through_another_is_walked_from_the_root() {
        let inputs = lock(&json!({
            "root": {"inputs": {"a": "a", "d": "d", "f": ["a", "b", "c"]}},
            "a": {"inputs": {"b": ["d"]}},
            "d": {"inputs": {"c": "c"}},
            "c": {},
        }));
        assert_eq!(
            *row(&inputs, "f"),
            Locked::Follows {
                path: "a/b/c".to_owned(),
                target: Target::Found
            }
        );
    }

    #[test]
    fn what_is_locked_wins_over_what_was_asked_for() {
        let inputs = lock(&json!({
            "root": {"inputs": {"n": "n", "h": "h", "c": "c"}},
            "n": {
                "locked": {"type": "github", "owner": "NixOS", "repo": "nixpkgs"},
                "original": {"type": "indirect", "id": "nixpkgs"},
            },
            "h": {"locked": {"type": "gitlab", "host": "git.example", "owner": "o", "repo": "r"}},
            "c": github(1, &json!({"ref": HEX})),
        }));
        let source = |name| match row(&inputs, name) {
            Locked::Node { source, .. } => source.clone(),
            other => panic!("{other:?}"),
        };
        assert_eq!(source("n"), "github:NixOS/nixpkgs");
        assert_eq!(source("h"), "gitlab:git.example/o/r");
        assert_eq!(source("c"), "github:o/r");
    }

    #[test]
    fn a_name_that_leads_to_no_node_is_no_transitive_input() {
        let inputs = lock(&json!({
            "root": {"inputs": {"a": "a"}},
            "a": {"inputs": {"x": "gone"}},
        }));
        assert_eq!(inputs.transitive, 0);
    }

    #[test]
    fn a_name_over_the_limit_is_refused_wherever_it_stands() {
        let long = "n".repeat(MAX_NAME_BYTES + 1);
        let fits = "n".repeat(MAX_NAME_BYTES);
        let parse = |nodes: Value| {
            let text = json!({"version": 7, "root": "root", "nodes": nodes}).to_string();
            parse_lock(text.as_bytes(), &|| false)
        };
        for nodes in [
            json!({"root": {}, long.as_str(): {}}),
            json!({"root": {"inputs": {long.as_str(): "a"}}}),
            json!({"root": {"inputs": {"a": long.as_str()}}}),
            json!({"root": {"inputs": {"a": [long.as_str()]}}}),
        ] {
            let why = parse(nodes).unwrap_err();
            assert!(why.contains("name over 1000 bytes"), "{why}");
        }
        assert!(parse(json!({"root": {"inputs": {fits.as_str(): [fits.as_str()]}}})).is_ok());
    }

    #[test]
    fn the_work_ends_when_it_is_told_to() {
        let text = json!({"version": 7, "root": "root",
            "nodes": {"root": {"inputs": {"a": ["a"], "b": ["b"]}}}})
        .to_string();
        let calls = std::cell::Cell::new(0);
        let run = |after: usize| {
            calls.set(0);
            parse_lock(text.as_bytes(), &|| {
                calls.set(calls.get() + 1);
                calls.get() > after
            })
        };
        assert_eq!(run(0).unwrap_err(), STOPPED);
        // Inside the first `follows`, which goes round: stopped at that step, not walked out.
        assert_eq!(run(10).unwrap_err(), STOPPED);
        assert_eq!(calls.get(), 11);
        assert!(run(usize::MAX).is_ok());
    }

    #[test]
    fn sources_are_short_and_name_the_branch() {
        let inputs = lock(&json!({
            "root": {"inputs": {"a": "a", "g": "g"}},
            "a": github(1, &json!({"ref": "nixos-unstable"})),
            "g": {"locked": {"type": "git", "url": "https://forge/x/y", "lastModified": 2}},
        }));
        let source = |name| match row(&inputs, name) {
            Locked::Node { source, .. } => source.clone(),
            other => panic!("{other:?}"),
        };
        assert_eq!(source("a"), "github:o/r/nixos-unstable");
        assert_eq!(source("g"), "git https://forge/x/y");
    }

    #[test]
    fn text_is_made_safe_and_cut() {
        let name = format!("a\u{1b}[31m\u{202e}{}", "n".repeat(500));
        let inputs = lock(&json!({
            "root": {"inputs": {name: "a"}},
            "a": {"locked": {"type": "git", "url": "u\u{7}".repeat(500), "rev": "\u{1b}[2J"}},
        }));
        let Locked::Node { source, rev, .. } = &inputs.rows[0].locked else {
            panic!("{inputs:?}");
        };
        assert_eq!(inputs.rows[0].name.chars().count(), MAX_NAME);
        assert_eq!(source.chars().count(), MAX_SOURCE);
        assert_eq!(rev, "");
        assert!(
            !format!("{}{source}", inputs.rows[0].name)
                .chars()
                .any(char::is_control)
        );
        assert!(!inputs.rows[0].name.contains('\u{202e}'));
    }

    #[test]
    fn a_time_that_is_no_time_is_unknown() {
        for time in [
            json!(0),
            json!(-5),
            json!(1.5),
            json!("1"),
            json!(u64::MAX),
            json!(MAX_TIME + 1),
        ] {
            let inputs = lock(&json!({
                "root": {"inputs": {"a": "a"}},
                "a": {"locked": {"type": "path", "lastModified": time}},
            }));
            assert_eq!(inputs.unknown, 1, "{time}");
            assert_eq!(inputs.oldest, None, "{time}");
        }
    }

    #[test]
    fn only_the_oldest_rows_are_kept_and_all_are_counted() {
        let mut direct = Map::new();
        let mut nodes = Map::new();
        for i in 0..MAX_ROWS + 3 {
            direct.insert(format!("i{i:04}"), json!(format!("n{i}")));
            nodes.insert(
                format!("n{i}"),
                json!({"locked": {"lastModified": 100_000 - i}}),
            );
        }
        nodes.insert("root".to_owned(), json!({"inputs": direct}));
        let inputs = lock(&Value::Object(nodes));
        assert_eq!(inputs.rows.len(), MAX_ROWS);
        assert_eq!(inputs.direct, MAX_ROWS + 3);
        assert_eq!(inputs.rows[0].name, format!("i{:04}", MAX_ROWS + 2));
        assert!(!inputs.rows.iter().any(|r| r.name == "i0000"));
        assert_eq!(inputs.oldest, Some(100_000 - 502));
    }

    #[test]
    fn a_file_that_is_no_lock_gets_a_sentence() {
        let why = |text: &str| parse_lock(text.as_bytes(), &|| false).unwrap_err();
        assert!(why("").contains("not JSON"));
        assert!(why("{secret").contains("line 1"));
        assert!(why(&"[".repeat(100_000)).contains("not JSON"));
        assert!(why("[]").contains("no version"));
        assert!(why(r#"{"version": 6}"#).contains("version 6; only version 7"));
        assert!(why(r#"{"version": 8}"#).contains("version 8"));
        assert!(why(r#"{"version": 7}"#).contains("no nodes"));
        assert!(why(r#"{"version": 7, "nodes": {}}"#).contains("no root"));
        assert!(why(r#"{"version": 7, "nodes": {}, "root": "r"}"#).contains("not among"));
        assert!(
            why(r#"{"version": 7, "nodes": {"r": {"inputs": []}}, "root": "r"}"#)
                .contains("no table")
        );
        let none = parse_lock(
            br#"{"version": 7, "nodes": {"r": {}}, "root": "r"}"#,
            &|| false,
        )
        .unwrap();
        assert_eq!(none, Inputs::default());
    }

    #[test]
    fn ages_and_dates() {
        assert_eq!(age(86_400 * 3, 1), Age::Days(2));
        assert_eq!(age(100, 100), Age::Days(0));
        assert_eq!(age(100, 101), Age::Future);
        assert_eq!(age(i64::MAX, i64::MIN), Age::Days(i64::MAX / 86_400));
        assert_eq!(date(0), "1970-01-01");
        assert_eq!(date(1_798_761_600), "2027-01-01");
    }
}
