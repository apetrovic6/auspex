//! HTML from a template and values, escaped in one pass.
//!
//! A template is a `&'static str` (in practice an `include_str!` of a file the product restyles)
//! with `{{name}}` placeholders. [`render`] walks it once, left to right, and replaces each
//! placeholder with its value: [`Value::Text`] escaped, [`Value::Html`] as is. Output is never
//! scanned again, so a value that itself contains `{{lang}}` stays that literal text — user input
//! cannot reach another placeholder's value, or the template.
//!
//! The only way to get an [`Html`] is from [`render`] (or [`Html::default`], which is empty), so
//! unescaped markup can only come from a template.
//!
//! # Where a placeholder may stand
//!
//! Escaping `& < > " '` makes text safe in exactly two places, and [`render`] checks that every
//! placeholder stands in one of them:
//!
//! - **element content**, outside `<script>`, `<style>` and comments: [`Value::Text`] or
//!   [`Value::Html`];
//! - **a quoted attribute value** (`"…"` or `'…'`) whose attribute takes no URL, style or script —
//!   not `href`, `src`, `srcset`, `action`, `formaction`, `poster`, `data`, `cite`,
//!   `background`, `ping`, `content`, `xlink:href`, `style`, nor any `on…` handler:
//!   [`Value::Text`] only.
//!
//! Anywhere else escaping is not enough: an unquoted attribute (`value={{x}}` lets a space start
//! `onfocus=`), a URL (`href="{{x}}"` takes `javascript:`), script and style text, or a quote that
//! opens no value — one with no `name=` just before it (`<a ="{{x}}">`, `<a b=1 ="{{x}}">`, which
//! a browser reads as starting an attribute *name*), or one inside an unquoted value
//! (`title=x"{{x}}"`, where it is a character of that value). A placeholder there is a template
//! bug, found the way a missing value is (below). The page's CSP (`script-src 'self'`, no inline
//! script) is the second line behind this, not the first.

use std::fmt;

/// Markup that came from a template: safe to put in a page as is.
#[derive(Clone, Default, PartialEq, Eq)]
pub struct Html(String);

impl Html {
    /// The markup.
    #[must_use]
    pub fn as_str(&self) -> &str {
        &self.0
    }

    /// The markup, owned: a response body.
    #[must_use]
    pub fn into_string(self) -> String {
        self.0
    }
}

// The length only: a page can carry a link's token in a hidden input, so a `?page` in a log line
// must not print it.
impl fmt::Debug for Html {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "Html({} bytes)", self.0.len())
    }
}

impl fmt::Display for Html {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

/// A placeholder's value.
#[derive(Debug, Clone, Copy)]
pub enum Value<'a> {
    /// Text, escaped where it lands: user input, a translated string, a token. In element
    /// content or a quoted, non-URL attribute value (see the module docs).
    Text(&'a str),
    /// Markup another [`render`] made, inserted as is. In element content only.
    Html(&'a Html),
}

/// `text` with `& < > " '` replaced by entities.
///
/// Safe in element content and in a quoted
/// attribute value that is not a URL, a style or a script — and nowhere else (see the module
/// docs; [`render`] checks the context, this does not).
#[must_use]
pub fn escape(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    push_escaped(&mut out, text);
    out
}

fn push_escaped(out: &mut String, text: &str) {
    for c in text.chars() {
        match c {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            '\'' => out.push_str("&#x27;"),
            _ => out.push(c),
        }
    }
}

/// `template` with each `{{name}}` replaced by the value `values` gives `name`.
///
/// Template bugs panic in debug builds and tests, so a router test that renders every page finds
/// them:
///
/// - a placeholder with no value, or a `{{` with no `}}`: left in the output as written in a
///   release build, where a visible `{{name}}` is better than an aborted page;
/// - a placeholder where its value's escaping is not enough (the module docs): left **empty** in
///   a release build, which fails closed.
///
/// When `values` names a placeholder twice, the first wins.
///
/// # Panics
///
/// In debug builds only, for the template bugs above.
#[must_use]
pub fn render(template: &'static str, values: &[(&str, Value<'_>)]) -> Html {
    let mut out = String::with_capacity(template.len());
    let mut rest = template;
    while let Some(start) = rest.find("{{") {
        out.push_str(&rest[..start]);
        let after = &rest[start + 2..];
        let Some(end) = after.find("}}") else {
            leftover(&rest[start..]);
            out.push_str(&rest[start..]);
            return Html(out);
        };
        let name = &after[..end];
        let placeholder = &rest[start..start + 2 + end + 2];
        let at = template.len() - rest.len() + start;
        if let Some((_, value)) = values.iter().find(|(key, _)| *key == name) {
            match (context(&template[..at]), value) {
                (Context::Text | Context::QuotedAttribute, Value::Text(text)) => {
                    push_escaped(&mut out, text);
                }
                (Context::Text, Value::Html(html)) => out.push_str(html.as_str()),
                (Context::QuotedAttribute, Value::Html(_)) => {
                    misplaced(placeholder, "markup inside an attribute value");
                }
                (Context::Unsafe(why), _) => misplaced(placeholder, why),
            }
        } else {
            leftover(placeholder);
            out.push_str(placeholder);
        }
        rest = &after[end + 2..];
    }
    out.push_str(rest);
    Html(out)
}

#[cfg(debug_assertions)]
fn leftover(placeholder: &str) {
    panic!("a template placeholder has no value: {placeholder}");
}

#[cfg(not(debug_assertions))]
const fn leftover(_placeholder: &str) {}

#[cfg(debug_assertions)]
fn misplaced(placeholder: &str, why: &str) {
    panic!("a template placeholder stands where escaping is not enough ({why}): {placeholder}");
}

#[cfg(not(debug_assertions))]
const fn misplaced(_placeholder: &str, _why: &str) {}

/// Where a placeholder stands.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Context {
    /// Element content.
    Text,
    /// A quoted attribute value that is not a URL, a style or a script.
    QuotedAttribute,
    /// Anywhere else, and why.
    Unsafe(&'static str),
}

/// Attributes whose value is a URL, a style or a script: escaping does not make text safe there.
const URL_STYLE_OR_SCRIPT: &[&str] = &[
    "href",
    "src",
    "srcset",
    "action",
    "formaction",
    "poster",
    "data",
    "cite",
    "background",
    "ping",
    "content",
    "xlink:href",
    "style",
    // A whole document, parsed as HTML: escaping keeps it text only until the frame parses it.
    "srcdoc",
];

/// The context at the end of `prefix`, a template's text before a placeholder.
///
/// A small tokenizer over the template — trusted text — not a general HTML parser: data, tags
/// with quoted or unquoted attributes, comments, and `<script>`/`<style>` raw text.
fn context(prefix: &str) -> Context {
    let bytes = prefix.as_bytes();
    let mut state = State::Data;
    let mut i = 0;
    while i < bytes.len() {
        let here = &prefix[i..];
        match &mut state {
            State::Data => {
                if here.starts_with("<!--") {
                    state = State::Comment;
                    i += 4;
                    continue;
                }
                if bytes[i] == b'<' {
                    let closing = bytes.get(i + 1) == Some(&b'/');
                    let name_at = i + 1 + usize::from(closing);
                    if bytes.get(name_at).is_some_and(u8::is_ascii_alphabetic) {
                        let len = prefix[name_at..]
                            .bytes()
                            .take_while(|b| b.is_ascii_alphanumeric() || *b == b'-')
                            .count();
                        let name = &prefix[name_at..name_at + len];
                        state = State::Tag {
                            raw: if closing {
                                None
                            } else {
                                ["script", "style"]
                                    .into_iter()
                                    .find(|raw| name.eq_ignore_ascii_case(raw))
                            },
                            quote: None,
                            word: String::new(),
                            pending: String::new(),
                            attribute: String::new(),
                        };
                        i = name_at + len;
                        continue;
                    }
                }
            }
            State::Comment => {
                if here.starts_with("-->") {
                    state = State::Data;
                    i += 3;
                    continue;
                }
            }
            State::Raw(name) => {
                let close = format!("</{name}");
                if here.len() >= close.len()
                    && here.as_bytes()[..close.len()].eq_ignore_ascii_case(close.as_bytes())
                {
                    state = State::Tag {
                        raw: None,
                        quote: None,
                        word: String::new(),
                        pending: String::new(),
                        attribute: String::new(),
                    };
                    i += close.len();
                    continue;
                }
            }
            State::Tag {
                raw,
                quote,
                word,
                pending,
                attribute,
            } => {
                if quote.is_none() && bytes[i] == b'>' {
                    state = raw.map_or(State::Data, State::Raw);
                } else {
                    tag_byte(bytes[i], quote, word, pending, attribute);
                }
            }
        }
        i += here.chars().next().map_or(1, char::len_utf8);
    }
    match state {
        // `<` then a placeholder: the value would become a tag name, which escaping cannot stop.
        State::Data if prefix.ends_with('<') || prefix.ends_with("</") => {
            Context::Unsafe("a tag name")
        }
        State::Data => Context::Text,
        State::Comment => Context::Unsafe("inside an HTML comment"),
        State::Raw(_) => Context::Unsafe("inside <script> or <style>"),
        State::Tag { quote: None, .. } => Context::Unsafe("inside a tag, outside quotes"),
        // A quote with no `name=` before it: a browser reads it as the start of an attribute
        // *name*, where escaping stops neither whitespace nor `=` (recheck of #152, INFO-1).
        State::Tag { attribute, .. } if attribute.is_empty() => {
            Context::Unsafe("an attribute with no name")
        }
        State::Tag { attribute, .. }
            if attribute.starts_with("on") || URL_STYLE_OR_SCRIPT.contains(&attribute.as_str()) =>
        {
            Context::Unsafe("in a URL, style or event-handler attribute")
        }
        State::Tag { .. } => Context::QuotedAttribute,
    }
}

/// One byte inside a tag, other than the `>` that ends it outside quotes.
///
/// The HTML tokenizer's attribute states, as far as `context` needs them: inside quotes; after
/// `name=`, where a value is read; and between attributes, where a name is.
fn tag_byte(
    b: u8,
    quote: &mut Option<u8>,
    word: &mut String,
    pending: &mut String,
    attribute: &mut String,
) {
    if let Some(open) = *quote {
        // The value ends, and its attribute with it: a quote that opens next, with no `name=`
        // before it, starts no value (see `context`).
        if b == open {
            *quote = None;
            attribute.clear();
        }
        return;
    }
    let whitespace = b.is_ascii_whitespace();
    if !attribute.is_empty() {
        // After `name=`. Before the value, whitespace is skipped, a quote opens a quoted value,
        // and anything else starts an unquoted one. An unquoted value ends at whitespace, and its
        // attribute with it; until then every byte is the value's, a quote, `=` or `/` included
        // (the tokenizer's "attribute value (unquoted)" state), so a quote there opens nothing.
        if word.is_empty() {
            match b {
                _ if whitespace => {}
                b'"' | b'\'' => *quote = Some(b),
                _ => word.push(char::from(b)),
            }
        } else if whitespace {
            word.clear();
            pending.clear();
            attribute.clear();
        } else {
            word.push(char::from(b));
        }
        return;
    }
    // Between attributes, or in a name. A quote here opens no value: `attribute` is empty, which
    // `context` refuses.
    match b {
        b'"' | b'\'' => *quote = Some(b),
        // The name is the word just read or, across whitespace (`href = "…"`), the last one. With
        // neither (`<a ="…">`, `<a href /="…">`, `<a b=1 ="…">`), the attribute has no name and
        // stays empty.
        b'=' => {
            let name = if word.is_empty() {
                std::mem::take(pending)
            } else {
                pending.clear();
                std::mem::take(word)
            };
            *attribute = name.to_ascii_lowercase();
        }
        // Whitespace ends a name: the attribute's, if an `=` follows.
        _ if whitespace => {
            if !word.is_empty() {
                *pending = std::mem::take(word);
            }
        }
        b'/' => {
            word.clear();
            pending.clear();
        }
        _ => word.push(char::from(b)),
    }
}

enum State {
    Data,
    Comment,
    /// Inside `<script>` or `<style>`, until its closing tag.
    Raw(&'static str),
    Tag {
        /// An opening `<script>` or `<style>`: raw text follows it.
        raw: Option<&'static str>,
        quote: Option<u8>,
        /// The attribute name being read, or the unquoted value of `attribute`.
        word: String,
        /// The last word whitespace ended: the name, if an `=` follows the whitespace.
        pending: String,
        /// The attribute whose value is being read, lowercased: the name before the last `=`,
        /// until its value ends. Empty when that `=` had no name, or no `=` came before.
        attribute: String,
    },
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_special_character_is_escaped() {
        assert_eq!(
            escape(r#"<a href="x" title='y'>&amp;</a>"#),
            "&lt;a href=&quot;x&quot; title=&#x27;y&#x27;&gt;&amp;amp;&lt;/a&gt;"
        );
        assert_eq!(escape("plain čćžšđ text"), "plain čćžšđ text");
        let html = render(
            "<input value=\"{{email}}\"><p>{{email}}</p>",
            &[("email", Value::Text("\"><script>alert(1)</script>"))],
        );
        assert_eq!(
            html.as_str(),
            "<input value=\"&quot;&gt;&lt;script&gt;alert(1)&lt;/script&gt;\">\
             <p>&quot;&gt;&lt;script&gt;alert(1)&lt;/script&gt;</p>"
        );
    }

    #[test]
    fn a_value_is_never_expanded_again() {
        let html = render(
            "<html lang=\"{{lang}}\"><p>{{name}}</p>",
            &[
                ("lang", Value::Text("hr")),
                ("name", Value::Text("{{lang}}")),
            ],
        );
        assert_eq!(html.as_str(), "<html lang=\"hr\"><p>{{lang}}</p>");
        // Nor markup inserted as is.
        let inner = render("<b>{{x}}</b>", &[("x", Value::Text("{{y}}"))]);
        let outer = render(
            "{{inner}}{{y}}",
            &[("inner", Value::Html(&inner)), ("y", Value::Text("1"))],
        );
        assert_eq!(outer.as_str(), "<b>{{y}}</b>1");
    }

    #[test]
    fn markup_from_another_render_is_not_escaped_again() {
        let notice = render(
            "<p class=\"n\">{{text}}</p>",
            &[("text", Value::Text("a & b"))],
        );
        let page = render(
            "<main>{{notice}}</main>",
            &[("notice", Value::Html(&notice))],
        );
        assert_eq!(page.as_str(), "<main><p class=\"n\">a &amp; b</p></main>");
        let empty = render(
            "<main>{{notice}}</main>",
            &[("notice", Value::Html(&Html::default()))],
        );
        assert_eq!(empty.as_str(), "<main></main>");
    }

    #[test]
    fn text_without_placeholders_and_repeated_placeholders() {
        assert_eq!(render("no placeholders", &[]).as_str(), "no placeholders");
        assert_eq!(render("", &[]).as_str(), "");
        assert_eq!(
            render(
                "{{a}}-{{a}}-{{b}}",
                &[("a", Value::Text("1")), ("b", Value::Text("2"))]
            )
            .as_str(),
            "1-1-2"
        );
        assert_eq!(
            render(
                "{{a}}",
                &[("a", Value::Text("first")), ("a", Value::Text("second"))]
            )
            .as_str(),
            "first"
        );
        // A lone brace is text.
        assert_eq!(render("{ } }} {x}", &[]).as_str(), "{ } }} {x}");
    }

    #[test]
    #[should_panic(expected = "a template placeholder has no value: {{missing}}")]
    fn a_leftover_placeholder_panics() {
        let _ = render("<p>{{missing}}</p>", &[("other", Value::Text("x"))]);
    }

    #[test]
    #[should_panic(expected = "a template placeholder has no value: {{unterminated")]
    fn an_unterminated_placeholder_panics() {
        let _ = render("<p>{{unterminated</p>", &[]);
    }

    #[test]
    fn placeholders_where_escaping_is_enough_render() {
        let page = render(
            "<!doctype html><html lang=\"{{lang}}\"><head><title>{{title}}</title>\
             <link rel=\"stylesheet\" href=\"/auth/assets/auth.css\"></head>\
             <body><main><h1>{{title}}</h1>{{notice}}\
             <form method=\"post\" action=\"/auth/password/login\">\
             <input type=hidden name='token' value='{{token}}'>\
             <input id=\"email\" aria-describedby=\"email-error\" value=\"{{email}}\">\
             <button type=\"submit\">{{button}}</button></form>\
             <!-- a comment --><p>{{after}}</p></main></body></html>",
            &[
                ("lang", Value::Text("hr")),
                ("title", Value::Text("Prijava")),
                ("notice", Value::Html(&Html::default())),
                ("token", Value::Text("abc")),
                ("email", Value::Text("a@b")),
                ("button", Value::Text("OK")),
                ("after", Value::Text("x")),
            ],
        );
        assert!(page.as_str().contains("value='abc'"));
        assert!(page.as_str().contains("value=\"a@b\""));
        // After a script element closes, the text is data again.
        let after = render(
            "<script src=\"/auth/assets/strip-token.js\"></script><p>{{x}}</p>",
            &[("x", Value::Text("y"))],
        );
        assert_eq!(
            after.as_str(),
            "<script src=\"/auth/assets/strip-token.js\"></script><p>y</p>"
        );
    }

    /// Templates whose placeholder escaping does not make safe, and what each shows.
    const REFUSED: &[(&str, &str)] = &[
        ("<input value={{x}}>", "unquoted attribute"),
        ("<input {{x}}>", "an attribute of its own"),
        ("<{{x}}>", "a tag name"),
        ("<a href=\"{{x}}\">", "href"),
        ("<a HREF='{{x}}'>", "href, upper case"),
        ("<img src=\"{{x}}\">", "src"),
        ("<form action=\"{{x}}\">", "action"),
        ("<button formaction=\"{{x}}\">", "formaction"),
        ("<p style=\"{{x}}\">", "style attribute"),
        ("<p onclick=\"{{x}}\">", "event handler"),
        ("<body onLoad='{{x}}'>", "event handler, mixed case"),
        (
            "<meta http-equiv=\"refresh\" content=\"{{x}}\">",
            "meta content",
        ),
        ("<script>var x = \"{{x}}\";</script>", "script"),
        ("<SCRIPT type=\"module\">{{x}}", "script, upper case"),
        ("<style>p { color: {{x}} }</style>", "style element"),
        ("<!-- {{x}} -->", "comment"),
        // Whitespace around `=` still names the attribute (review of #152, LOW-3).
        ("<a href = \"{{x}}\">", "href, spaced"),
        ("<a\nhref\n=\n'{{x}}'>", "href, across lines"),
        ("<a title href = \"{{x}}\">", "href after a bare attribute"),
        ("<iframe srcdoc=\"{{x}}\">", "srcdoc"),
        ("<iframe srcdoc = '{{x}}'>", "srcdoc, spaced"),
        // A quoted value with no name before its `=` (recheck of #152, INFO-1).
        ("<a =\"{{x}}\">", "a nameless attribute"),
        (
            "<a b=\"1\" =\"{{x}}\">",
            "a nameless attribute after a value",
        ),
        ("<a href /=\"{{x}}\">", "a nameless attribute after a slash"),
        // A quote with no `=` before it at all, or after an unquoted value, or a second `=`.
        ("<a \"{{x}}\">", "a quote with no name"),
        ("<a b=\"1\" '{{x}}'>", "a quote after a value"),
        (
            "<input value=v \"{{x}}\">",
            "a quote after an unquoted value",
        ),
        ("<p title==\"{{x}}\">", "a doubled ="),
        // An `=` after an unquoted value and whitespace, and a quote or `/` inside an unquoted
        // value: the placeholder is outside quotes for a browser (review of #153, LOW-1).
        ("<input value=v =\"{{x}}\">", "an = after an unquoted value"),
        ("<a href=/x =\"{{x}}\">", "an = after an unquoted URL"),
        (
            "<a title=t = '{{x}}'>",
            "a spaced = after an unquoted value",
        ),
        (
            "<a b=1\n=\"{{x}}\">",
            "an = on the next line after an unquoted value",
        ),
        (
            "<p title=x\"{{x}}\">",
            "a double quote inside an unquoted value",
        ),
        (
            "<p title=x'{{x}}'>",
            "a single quote inside an unquoted value",
        ),
        (
            "<p title=/a/\"{{x}}\">",
            "a quote after a / inside an unquoted value",
        ),
        // And an `=` inside an unquoted value, which names nothing.
        (
            "<p title=a=\"{{x}}\">",
            "a quote after an = inside an unquoted value",
        ),
        (
            "<p title=a='{{x}}'>",
            "a single quote after an = inside an unquoted value",
        ),
    ];

    /// Templates whose placeholder stands in a quoted, non-URL attribute value.
    const ALLOWED: &[(&str, &str)] = &[
        ("<p title = \"{{x}}\">", "a spaced, non-URL attribute"),
        (
            "<a href=\"/x\" title = \"{{x}}\">",
            "a non-URL attribute after a URL one",
        ),
        (
            "<a href = \"/x\" title=\"{{x}}\">",
            "after a spaced URL attribute",
        ),
        ("<input disabled title=\"{{x}}\">", "after a bare attribute"),
        (
            "<img src=/a.png alt=\"{{x}}\">",
            "after an unquoted value with a /",
        ),
        (
            "<a href=\"/x\"/ title=\"{{x}}\">",
            "after a / that follows a quoted value",
        ),
        (
            "<input value=v title = \"{{x}}\">",
            "after an unquoted value",
        ),
    ];

    #[test]
    fn placeholders_where_escaping_is_not_enough_are_template_bugs() {
        fn misplaced(template: &'static str, value: Value<'_>) -> bool {
            std::panic::catch_unwind(|| render(template, &[("x", value)])).is_err()
        }
        let text = Value::Text("v");
        for &(template, what) in REFUSED {
            assert!(misplaced(template, text), "{what}: {template}");
        }
        for &(template, what) in ALLOWED {
            assert!(!misplaced(template, text), "{what}: {template}");
        }
        let markup = Html::default();
        assert!(
            misplaced("<p title=\"{{x}}\">", Value::Html(&markup)),
            "markup in an attribute"
        );
        assert!(
            !misplaced("<p title=\"{{x}}\">", text),
            "a quoted, non-URL attribute"
        );
        assert!(
            !misplaced("<p>{{x}}</p>", Value::Html(&markup)),
            "markup in content"
        );
    }

    #[test]
    fn a_page_never_prints_its_markup_through_debug() {
        let page = render(
            "<input type=\"hidden\" value=\"{{t}}\">",
            &[("t", Value::Text("tok3n"))],
        );
        let debug = format!("{page:?}");
        assert!(!debug.contains("tok3n"), "{debug}");
        assert_eq!(debug, format!("Html({} bytes)", page.as_str().len()));
    }
}
