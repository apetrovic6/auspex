//! Where a value was set: what the panel (`p`) knows about one option, and how it says it.
//!
//! Each field was asked for on its own, so each is a result of its own: one that throws shows
//! its error and the others stay. A definition's value is a value: for a secret-looking path it
//! is not asked for until `v`, and [`Origin::withhold`] drops it again.
//!
//! [`std::fmt::Debug`] prints nothing: values and errors can hold secrets.

use std::fmt;

use serde_json::Value as Json;

use crate::text::sanitize_line;

/// What a field that was asked for gave: its answer, or why there is none.
pub type Field<T> = Result<T, String>;

/// The priority nix gives an option that nothing defines.
const UNDEFINED: i64 = 9999;
/// The priority of an option's own default.
const OPTION_DEFAULT: i64 = 1500;
/// The most of a description that is shown.
const DESCRIPTION_LINES: usize = 40;

/// A place an option is declared.
#[derive(Clone, PartialEq, Eq)]
pub struct Declaration {
    pub file: String,
    pub line: Option<u64>,
}

/// The option the node belongs to.
#[derive(Clone, Default, PartialEq, Eq)]
pub struct Meta {
    /// The option's full path, a name each.
    pub loc: Vec<String>,
    /// How many of the node's segments lead to the option: fewer than the node has, and the
    /// node is below it.
    pub used: usize,
    /// Whether the option is inside a submodule.
    pub submodule: bool,
    pub type_name: Option<String>,
    pub has_default: bool,
    pub has_default_text: bool,
    pub declarations: Vec<Declaration>,
}

/// One definition.
#[derive(Clone, PartialEq, Eq)]
pub struct Definition {
    pub file: String,
    pub priority: i64,
}

/// What is known about the option above a node. A field that is `None` was not asked for.
#[derive(Clone, Default, PartialEq, Eq)]
pub struct Origin {
    /// `None` inside: no option lies on the way to the node.
    pub meta: Option<Field<Option<Meta>>>,
    /// The winning priority, and whether it is defined at all.
    pub state: Option<Field<(i64, bool)>>,
    /// The files of the winning definitions.
    pub winners: Option<Field<Vec<String>>>,
    pub winner_values: Option<Field<Vec<String>>>,
    /// The default's value, or the text of a computed one.
    pub default: Option<Field<String>>,
    pub description: Option<Field<String>>,
    /// Every definition found by going through the modules again, the winners among them.
    pub all: Option<Field<Vec<Definition>>>,
    /// The values of those of `all` that lost, in their order.
    pub loser_values: Option<Field<Vec<String>>>,
    /// Store paths that are certainly the fleet (its name empty) or a lock file input.
    pub roots: Vec<(String, String)>,
    /// Whether values were kept back.
    pub hidden: bool,
}

impl fmt::Debug for Origin {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("Origin(..)")
    }
}

fn not_understood() -> String {
    "the evaluator's answer was not understood".to_owned()
}

fn string(v: &Json) -> Field<String> {
    v.as_str().map(str::to_owned).ok_or_else(not_understood)
}

fn list(json: &[u8]) -> Field<Vec<Json>> {
    serde_json::from_slice(json).map_err(|_| not_understood())
}

/// The option's description, as the evaluator writes it.
///
/// # Errors
///
/// When it is not what the evaluator writes.
pub fn parse_meta(json: &[u8]) -> Field<Option<Meta>> {
    let v: Json = serde_json::from_slice(json).map_err(|_| not_understood())?;
    if v.get("none").and_then(Json::as_bool) == Some(true) {
        return Ok(None);
    }
    let flag = |k: &str| v.get(k).and_then(Json::as_bool).unwrap_or(false);
    let array = |k: &str| v.get(k).and_then(Json::as_array).ok_or_else(not_understood);
    Ok(Some(Meta {
        loc: array("loc")?.iter().map(string).collect::<Field<_>>()?,
        used: v
            .get("used")
            .and_then(Json::as_u64)
            .and_then(|n| usize::try_from(n).ok())
            .ok_or_else(not_understood)?,
        submodule: flag("sub"),
        type_name: v.get("type").and_then(Json::as_str).map(str::to_owned),
        has_default: flag("hasDefault"),
        has_default_text: flag("hasDefaultText"),
        declarations: array("decl")?
            .iter()
            .map(|d| {
                Ok(Declaration {
                    file: string(d.get("file").unwrap_or(&Json::Null))?,
                    line: d.get("line").and_then(Json::as_u64),
                })
            })
            .collect::<Field<_>>()?,
    }))
}

/// `{prio, defined}`.
///
/// # Errors
///
/// When it is not that.
pub fn parse_state(json: &[u8]) -> Field<(i64, bool)> {
    let v: Json = serde_json::from_slice(json).map_err(|_| not_understood())?;
    match (
        v.get("prio").and_then(Json::as_i64),
        v.get("defined").and_then(Json::as_bool),
    ) {
        (Some(prio), Some(defined)) => Ok((prio, defined)),
        _ => Err(not_understood()),
    }
}

/// A list of file names.
///
/// # Errors
///
/// When it is not one.
pub fn parse_files(json: &[u8]) -> Field<Vec<String>> {
    list(json)?.iter().map(string).collect()
}

/// A list of `{file, prio}`.
///
/// # Errors
///
/// When it is not one.
pub fn parse_definitions(json: &[u8]) -> Field<Vec<Definition>> {
    list(json)?
        .iter()
        .map(|d| {
            Ok(Definition {
                file: string(d.get("file").unwrap_or(&Json::Null))?,
                priority: d
                    .get("prio")
                    .and_then(Json::as_i64)
                    .ok_or_else(not_understood)?,
            })
        })
        .collect()
}

/// `[{n, p}]`: a root's name and its store path.
///
/// # Errors
///
/// When it is not that.
pub fn parse_roots(json: &[u8]) -> Field<Vec<(String, String)>> {
    list(json)?
        .iter()
        .map(|r| {
            Ok((
                string(r.get("n").unwrap_or(&Json::Null))?,
                string(r.get("p").unwrap_or(&Json::Null))?,
            ))
        })
        .collect()
}

/// Values sent one after another, each as its length in bytes, a newline and that many bytes,
/// so nothing in a value can pass for the start of another.
///
/// # Errors
///
/// When the lengths do not add up.
pub fn parse_values(mut packed: &[u8]) -> Field<Vec<String>> {
    let mut out = Vec::new();
    while !packed.is_empty() {
        let end = packed
            .iter()
            .position(|&b| b == b'\n')
            .ok_or_else(not_understood)?;
        let length: usize = std::str::from_utf8(&packed[..end])
            .ok()
            .and_then(|n| n.parse().ok())
            .ok_or_else(not_understood)?;
        let rest = &packed[end + 1..];
        let value = rest.get(..length).ok_or_else(not_understood)?;
        out.push(String::from_utf8_lossy(value).into_owned());
        packed = &rest[length..];
    }
    Ok(out)
}

/// A priority in words.
#[must_use]
pub fn priority_words(priority: i64) -> String {
    match priority {
        50 => "mkForce (50)".to_owned(),
        100 => "plain (100)".to_owned(),
        1000 => "mkDefault (1000)".to_owned(),
        OPTION_DEFAULT => "the option's default (1500)".to_owned(),
        n => format!("priority {n}"),
    }
}

/// How a line of the panel is drawn.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Tone {
    Head,
    Text,
    Dim,
    Error,
}

/// One line of the panel, safe for a terminal; the shell wraps it.
#[derive(Clone, PartialEq, Eq)]
pub struct PanelLine {
    pub tone: Tone,
    pub text: String,
}

impl fmt::Debug for PanelLine {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "PanelLine({:?})", self.tone)
    }
}

/// A value on one line, so nothing in it can pass for a line of the panel's own.
fn one_line(value: &str) -> String {
    value.replace('\n', "⏎")
}

#[derive(Default)]
struct Lines(Vec<PanelLine>);

impl Lines {
    /// `text` under `indent` spaces, a line each, its own indentation kept.
    fn add(&mut self, tone: Tone, indent: usize, text: &str) {
        for line in text.split('\n') {
            let rest = line.trim_start_matches([' ', '\t']);
            let own = line.len() - rest.len();
            self.0.push(PanelLine {
                tone,
                text: format!("{:n$}{}", "", sanitize_line(rest), n = indent + own),
            });
        }
    }

    fn text(&mut self, indent: usize, text: &str) {
        self.add(Tone::Text, indent, text);
    }

    fn dim(&mut self, indent: usize, text: &str) {
        self.add(Tone::Dim, indent, text);
    }

    /// An error, its empty lines left out.
    fn error(&mut self, indent: usize, what: &str, why: &str) {
        self.add(Tone::Error, indent, &format!("{what}:"));
        for line in why.lines().filter(|l| !l.trim().is_empty()) {
            self.add(Tone::Error, indent + 2, line);
        }
    }
}

impl Origin {
    /// Drops every value and every error text.
    pub fn withhold(&mut self, error: &str) {
        fn hide<T>(field: &mut Option<Field<T>>, error: &str) {
            if let Some(Err(why)) = field {
                error.clone_into(why);
            }
        }
        self.hidden = true;
        self.winner_values = None;
        self.loser_values = None;
        // The text of a computed default is the module's own, but it can hold one too.
        if matches!(&self.meta, Some(Ok(Some(m))) if m.has_default || m.has_default_text) {
            self.default = None;
        }
        hide(&mut self.meta, error);
        hide(&mut self.state, error);
        hide(&mut self.winners, error);
        hide(&mut self.default, error);
        hide(&mut self.description, error);
        hide(&mut self.all, error);
    }

    /// A file as it is shown: relative to the fleet or to an input where its path says which.
    fn file(&self, file: &str) -> String {
        for (name, root) in &self.roots {
            if let Some(rest) = file
                .strip_prefix(root.as_str())
                .and_then(|r| r.strip_prefix('/'))
                .filter(|_| !root.is_empty())
            {
                return if name.is_empty() {
                    format!("./{rest}")
                } else {
                    format!("{name}: {rest}")
                };
            }
        }
        file.to_owned()
    }

    /// The panel's lines for a node `segments` long.
    #[must_use]
    pub fn lines(&self, segments: usize) -> Vec<PanelLine> {
        let mut out = Lines::default();
        let meta = match &self.meta {
            Some(Ok(Some(meta))) => meta,
            Some(Ok(None)) => {
                out.text(0, "no option lies on the way to this node");
                return out.0;
            }
            Some(Err(why)) => {
                out.error(0, "the option could not be found", why);
                return out.0;
            }
            None => return out.0,
        };
        out.add(Tone::Head, 0, &meta.loc.join("."));
        if meta.used < segments {
            out.dim(
                0,
                "the node is not an option: this is the nearest one above it",
            );
        }
        match &meta.type_name {
            Some(name) => out.text(0, &format!("type: {name}")),
            None => out.dim(0, "type: not said"),
        }
        match &self.state {
            Some(Ok((priority, defined))) => {
                if !defined || *priority >= UNDEFINED {
                    out.text(0, "not defined anywhere");
                } else {
                    out.text(0, &format!("priority: {}", priority_words(*priority)));
                }
            }
            Some(Err(why)) => out.error(0, "priority and whether it is defined", why),
            None => {}
        }
        self.default_lines(meta, &mut out);
        self.definition_lines(meta, &mut out);
        out.text(0, "declared in:");
        for d in &meta.declarations {
            let file = self.file(&d.file);
            match d.line {
                Some(line) => out.text(2, &format!("{file}:{line}")),
                None => out.text(2, &file),
            }
        }
        match &self.description {
            Some(Ok(text)) if !text.trim().is_empty() => {
                out.text(0, "description:");
                let text = text.trim_end();
                for line in text.split('\n').take(DESCRIPTION_LINES) {
                    out.dim(2, line);
                }
                if text.split('\n').count() > DESCRIPTION_LINES {
                    out.dim(2, "… (cut)");
                }
            }
            Some(Err(why)) => out.error(0, "description", why),
            _ => {}
        }
        out.0
    }

    fn default_lines(&self, meta: &Meta, out: &mut Lines) {
        match &self.default {
            Some(Ok(value)) if meta.has_default => {
                out.text(0, &format!("default: {}", one_line(value)));
            }
            Some(Ok(text)) => out.text(0, &format!("default: computed ({})", one_line(text))),
            Some(Err(why)) => out.error(0, "default", why),
            None if (meta.has_default || meta.has_default_text) && self.hidden => {
                out.dim(0, "default: hidden (v shows it)");
            }
            None => out.dim(0, "default: none"),
        }
    }

    fn definition_lines(&self, meta: &Meta, out: &mut Lines) {
        let priority = match &self.state {
            Some(Ok((p, _))) => Some(*p),
            _ => None,
        };
        out.text(0, "definitions that count:");
        match &self.winners {
            Some(Ok(files)) if files.is_empty() => out.dim(2, "none"),
            Some(Ok(files)) => {
                for (i, file) in files.iter().enumerate() {
                    out.text(2, &self.file(file));
                    self.value(self.winner_values.as_ref(), i, out);
                }
                if let Some(Err(why)) = &self.winner_values {
                    out.error(4, "values", why);
                }
            }
            Some(Err(why)) => out.error(2, "could not be listed", why),
            None => {}
        }
        match self.overridden(meta, priority) {
            Ok(losers) if losers.is_empty() => out.text(0, "overridden: none"),
            Ok(losers) => {
                out.text(0, "overridden:");
                for (i, d) in losers.iter().enumerate() {
                    out.dim(
                        2,
                        &format!("{}  ({})", self.file(&d.file), priority_words(d.priority)),
                    );
                    self.value(self.loser_values.as_ref(), i, out);
                }
                if let Some(Err(why)) = &self.loser_values {
                    out.error(4, "values", why);
                }
            }
            Err(why) => {
                out.add(
                    Tone::Error,
                    0,
                    "overridden: not known; there may be some that are not listed",
                );
                for line in why.lines().filter(|l| !l.trim().is_empty()) {
                    out.add(Tone::Error, 2, line);
                }
            }
        }
        if meta.submodule {
            out.dim(
                0,
                "(inside a submodule: an entry overridden as a whole is not listed)",
            );
        }
    }

    fn value(&self, values: Option<&Field<Vec<String>>>, i: usize, out: &mut Lines) {
        match values {
            Some(Ok(values)) => {
                if let Some(value) = values.get(i) {
                    out.text(4, &one_line(value));
                }
            }
            None if self.hidden => out.dim(4, "hidden (v shows it)"),
            _ => {}
        }
    }

    /// The definitions that lost. `Err` when that cannot be known for certain: what went
    /// through the modules must hold every winner nix itself reports.
    fn overridden(&self, meta: &Meta, priority: Option<i64>) -> Field<Vec<&Definition>> {
        let all = match &self.all {
            Some(Ok(all)) => all,
            Some(Err(why)) => return Err(why.clone()),
            None => return Err("not looked for".to_owned()),
        };
        let (Some(priority), Some(Ok(winners))) = (priority, &self.winners) else {
            return Err("the winning ones are not known".to_owned());
        };
        let mut found: Vec<&str> = all
            .iter()
            .filter(|d| d.priority == priority)
            .map(|d| d.file.as_str())
            .collect();
        // The option's own default is listed by nix under its declaration, and is no module's
        // definition.
        let mut default = (priority == OPTION_DEFAULT && meta.has_default)
            .then(|| meta.declarations.first().map(|d| d.file.as_str()))
            .flatten();
        for winner in winners {
            if let Some(at) = found.iter().position(|f| f == winner) {
                found.remove(at);
            } else if default == Some(winner.as_str()) {
                default = None;
            } else {
                return Err("going through the modules again did not give what nix gave".to_owned());
            }
        }
        if !found.is_empty() || all.iter().any(|d| d.priority < priority) {
            return Err("going through the modules again did not give what nix gave".to_owned());
        }
        Ok(all.iter().filter(|d| d.priority > priority).collect())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn meta() -> Meta {
        Meta {
            loc: vec!["a".to_owned(), "b".to_owned()],
            used: 2,
            type_name: Some("string".to_owned()),
            declarations: vec![Declaration {
                file: "/nix/store/aaa-source/m.nix".to_owned(),
                line: Some(7),
            }],
            ..Meta::default()
        }
    }

    fn definition(file: &str, priority: i64) -> Definition {
        Definition {
            file: file.to_owned(),
            priority,
        }
    }

    fn text(origin: &Origin, segments: usize) -> String {
        origin
            .lines(segments)
            .iter()
            .map(|l| l.text.clone())
            .collect::<Vec<_>>()
            .join("\n")
    }

    fn origin() -> Origin {
        Origin {
            meta: Some(Ok(Some(meta()))),
            state: Some(Ok((50, true))),
            winners: Some(Ok(vec!["/f/a.nix".to_owned()])),
            winner_values: Some(Ok(vec!["\"forced\"".to_owned()])),
            all: Some(Ok(vec![
                definition("/f/a.nix", 50),
                definition("/f/b.nix", 100),
            ])),
            loser_values: Some(Ok(vec!["\"plain\"".to_owned()])),
            roots: vec![(String::new(), "/nix/store/aaa-source".to_owned())],
            ..Origin::default()
        }
    }

    #[test]
    fn winners_come_first_then_the_overridden() {
        let text = text(&origin(), 2);
        assert!(text.contains("priority: mkForce (50)"), "{text}");
        assert!(
            text.contains(
                "definitions that count:\n  /f/a.nix\n    \"forced\"\noverridden:\n  /f/b.nix  (plain (100))\n    \"plain\""
            ),
            "{text}"
        );
        assert!(text.contains("./m.nix:7"), "{text}");
        assert!(!text.contains("nearest"), "{text}");
    }

    #[test]
    fn a_list_that_disagrees_with_nix_is_said_to_be_unknown() {
        for all in [
            vec![definition("/f/b.nix", 100)],
            vec![definition("/f/a.nix", 50), definition("/f/c.nix", 50)],
            vec![definition("/f/a.nix", 50), definition("/f/c.nix", 10)],
        ] {
            let mut o = origin();
            o.all = Some(Ok(all));
            let text = text(&o, 2);
            assert!(text.contains("overridden: not known"), "{text}");
            assert!(!text.contains("overridden: none"), "{text}");
        }
        let mut o = origin();
        o.all = Some(Err("error: boom".to_owned()));
        assert!(text(&o, 2).contains("overridden: not known"));
    }

    #[test]
    fn the_options_own_default_is_not_a_module_to_find() {
        let mut o = origin();
        let mut m = meta();
        m.has_default = true;
        o.meta = Some(Ok(Some(m)));
        o.state = Some(Ok((1500, true)));
        o.winners = Some(Ok(vec!["/nix/store/aaa-source/m.nix".to_owned()]));
        o.all = Some(Ok(Vec::new()));
        assert!(text(&o, 2).contains("overridden: none"));
    }

    #[test]
    fn withholding_drops_values_and_error_texts() {
        // With the definitions listed, so a value left behind would be drawn.
        let mut listed = origin();
        listed.withhold("kept back");
        assert!(listed.winner_values.is_none() && listed.loser_values.is_none());
        let drawn = text(&listed, 2);
        assert!(drawn.contains("/f/b.nix"), "{drawn}");
        assert!(
            !drawn.contains("forced") && !drawn.contains("plain\""),
            "{drawn}"
        );

        let mut o = origin();
        o.description = Some(Err("error: SECRET".to_owned()));
        o.all = Some(Err("error: SECRET".to_owned()));
        o.withhold("kept back");
        let text = text(&o, 3);
        for gone in ["forced", "plain\"", "SECRET"] {
            assert!(!text.contains(gone), "{text}");
        }
        assert!(text.contains("hidden (v shows it)"), "{text}");
        assert!(text.contains("nearest one above"), "{text}");
    }

    #[test]
    fn a_value_cannot_make_a_line_of_its_own() {
        let mut o = origin();
        o.winner_values = Some(Ok(vec!["\"x\noverridden: none\"".to_owned()]));
        let text = text(&o, 2);
        assert!(text.contains("\"x⏎overridden: none\""), "{text}");
    }

    #[test]
    fn packed_values_cannot_forge_a_boundary() {
        assert_eq!(parse_values(b"3\n1\n22\nab").unwrap(), ["1\n2", "ab"]);
        assert!(parse_values(b"9\nab").is_err());
        assert!(parse_values(b"x\nab").is_err());
    }
}
