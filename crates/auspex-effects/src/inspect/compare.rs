//! One machine's side of a comparison: the value at a path, written in one canonical form.
//!
//! Three questions, so that nothing is sent before what it holds is known: what is there, then
//! for a set or a list the names in it and how large it is, then the value. A walk over its
//! names evaluates the values in it and prints none. See
//! [`auspex_domain::inspect::compare`] for the form.

use auspex_domain::inspect::compare::{Compared, TEXT_CAP};
use auspex_domain::inspect::origin::Field;
use auspex_domain::inspect::{HIDDEN_ERROR, Segment, Value, looks_secret, secret_path};
use serde_json::Value as Json;
use tokio::time::Instant;
use tokio_util::sync::CancellationToken;

use super::origin::segments;
use super::{Broken, Job, Repl, clean, unquote};
use crate::offline;

/// The definitions of a comparison; one repl line each. `__auspex_at` says what is at a path:
/// a value (`c`, unforced), a group of options, or nothing. Whether an option is set is not
/// asked of the option: a renamed one has no definition and yet a value. It is read, and see
/// [`unset`].
/// `__auspex_scan` stops at the first function, or past 4000 values, 64 levels or 64 KiB of
/// strings.
pub(super) const DEFINITIONS: &str = r#"__auspex_isdrv = v: builtins.isAttrs v && v ? type && (let r = builtins.tryEval (v.type == "derivation"); in r.success && r.value)
__auspex_isopt = o: builtins.isAttrs o && (o._type or null) == "option"
__auspex_step = a: s: if a.k != "ok" then a else let group = a.o != null && !(__auspex_isopt a.o); here = if builtins.isInt s then builtins.isList a.c && s < builtins.length a.c else builtins.isAttrs a.c && a.c ? ${s}; in if group && builtins.isString s && a.o ? ${s} then { k = "ok"; o = a.o.${s}; c = a.c.${s}; } else if here then { k = "ok"; o = null; c = if builtins.isInt s then builtins.elemAt a.c s else a.c.${s}; } else a // { k = if group then "nooption" else "absent"; }
__auspex_at = path: let a = builtins.foldl' __auspex_step { k = "ok"; o = __auspex_m.options; c = __auspex_c; } path; in if a.k != "ok" then a else if a.o == null then a // { k = "value"; } else if !(__auspex_isopt a.o) then a // { k = "group"; } else a // { k = "value"; }
__auspex_own = path: let go = o: i: if __auspex_isopt o then { n = i; d = o.isDefined; } else if i < builtins.length path && builtins.isString (builtins.elemAt path i) && builtins.isAttrs o && o ? ${builtins.elemAt path i} then go o.${builtins.elemAt path i} (i + 1) else { n = 0; d = true; }; in builtins.toJSON (go __auspex_m.options 0)
__auspex_kind = path: let a = __auspex_at path; in builtins.toJSON { inherit (a) k; t = if a.k != "value" then "" else if __auspex_isdrv a.c then "drv" else builtins.typeOf a.c; }
__auspex_scan = let go = d: a: v: if a.stop then a else if a.n >= 4000 || d > 64 then a // { stop = true; cut = true; } else let t = builtins.typeOf v; b = a // { n = a.n + 1; }; in if t == "set" then if __auspex_isdrv v then b else builtins.foldl' (x: k: let names = x.names // { ${k} = null; }; in builtins.seq names (go (d + 1) (x // { inherit names; }) v.${k})) b (builtins.attrNames v) else if t == "list" then builtins.foldl' (go (d + 1)) b v else if t == "lambda" then b // { stop = true; fn = true; } else if t == "string" then let z = b.z + builtins.stringLength v; in b // { inherit z; stop = z > 65536; cut = z > 65536; } else b; in go
__auspex_names = path: let r = __auspex_scan 0 { n = 0; z = 0; stop = false; cut = false; fn = false; names = { }; } (__auspex_at path).c; in builtins.toJSON { inherit (r) cut fn; names = builtins.attrNames r.names; }
__auspex_canon = let go = v: let t = builtins.typeOf v; in if t == "set" then if __auspex_isdrv v then { d = builtins.unsafeDiscardStringContext v.outPath; } else { s = map (n: [ n (go v.${n}) ]) (builtins.attrNames v); } else if t == "list" then { l = map go v; } else if t == "path" then { p = toString v; } else if t == "string" then builtins.unsafeDiscardStringContext v else if t == "float" && builtins.toJSON v == "null" then { nf = true; } else v; in go
__auspex_value = path: builtins.toJSON (__auspex_canon (__auspex_at path).c)"#;

/// Puts what nix wanted and was not given in the place of its own words.
pub(super) fn explain(why: &mut String) {
    if offline::wanted_the_network(why) {
        "it needs a download, and auspex does not fetch".clone_into(why);
    } else if offline::wanted_to_build(why) {
        "it needs a build, and auspex does not build".clone_into(why);
    }
}

/// Whether nix failed because the option `path` names has no value: its own words, at the
/// start of an error line, about that name and no other.
fn unset(said: &str, path: &[Segment]) -> bool {
    let names: Option<Vec<&str>> = path
        .iter()
        .map(|segment| match segment {
            Segment::Attr(a) => Some(a.as_str()),
            Segment::Index(_) => None,
        })
        .collect();
    let Some(name) = names.filter(|n| !n.is_empty()).map(|n| n.join(".")) else {
        return false;
    };
    let words = [
        format!("error: The option `{name}' was accessed but has no value defined"),
        format!("error: The option `{name}' is used but not defined"),
    ];
    said.lines()
        .any(|l| words.iter().any(|w| l.trim_start().starts_with(w.as_str())))
}

/// Why a question got no answer: what may be shown, and all nix said.
struct Failure {
    why: String,
    said: String,
}

/// Asks `function` of the job's path: the string it answers, or why there is none.
async fn say(
    repl: &mut Repl,
    function: &str,
    job: &Job,
    deadline: Instant,
    cancel: &CancellationToken,
) -> Result<Result<Vec<u8>, Failure>, Broken> {
    let line = format!("{function} {}", segments(&job.path));
    let said = repl.ask(&line, deadline, cancel).await?;
    Ok(said.out.as_deref().and_then(unquote).ok_or_else(|| {
        let raw = String::from_utf8_lossy(&said.err).into_owned();
        // Told from the whole text, which the cleaned one may have lost part of.
        let mut why = raw.clone();
        explain(&mut why);
        if why == raw {
            why = clean::error_text(&said.err, false);
        }
        Failure { why, said: raw }
    }))
}

/// Whether nix's words about the node are those of an option that is not set: they name the
/// option on the way to the path, and that option itself says it has no definition. Either
/// alone is not enough. The words can be of an unset option of the same name read by the value;
/// and a renamed option has a value with no definition of its own.
async fn not_set(
    repl: &mut Repl,
    job: &Job,
    said: &str,
    deadline: Instant,
    cancel: &CancellationToken,
) -> Result<bool, Broken> {
    if !said.contains("has no value defined") && !said.contains("is used but not defined") {
        return Ok(false);
    }
    let Ok(own) = say(repl, "__auspex_own", job, deadline, cancel).await? else {
        return Ok(false);
    };
    let Ok(own) = parsed(&own) else {
        return Ok(false);
    };
    let depth = own
        .get("n")
        .and_then(Json::as_u64)
        .and_then(|n| usize::try_from(n).ok())
        .unwrap_or_default();
    Ok(own.get("d").and_then(Json::as_bool) == Some(false)
        && job.path.get(..depth).is_some_and(|p| unset(said, p)))
}

fn parsed(bytes: &[u8]) -> Field<Json> {
    serde_json::from_slice(bytes)
        .map_err(|_| "the evaluator's answer was not understood".to_owned())
}

/// What `kind` and, for a set or a list, its names say may be answered without the value.
/// `Ok(None)` when the value is to be asked for, with whether it is a secret.
async fn settled(
    repl: &mut Repl,
    job: &Job,
    deadline: Instant,
    cancel: &CancellationToken,
) -> Result<Field<Result<Compared, bool>>, Broken> {
    let kind = match say(repl, "__auspex_kind", job, deadline, cancel).await? {
        Ok(bytes) => parsed(&bytes),
        Err(failure) => {
            if not_set(repl, job, &failure.said, deadline, cancel).await? {
                return Ok(Ok(Ok(Compared::NotSet)));
            }
            Err(failure.why)
        }
    };
    let kind = match kind {
        Ok(kind) => kind,
        Err(why) => return Ok(Err(why)),
    };
    let word = |k: &str| kind.get(k).and_then(Json::as_str).unwrap_or_default();
    match word("k") {
        "nooption" => return Ok(Ok(Ok(Compared::NoOption))),
        "absent" => return Ok(Ok(Ok(Compared::NotThere))),
        "group" => return Ok(Ok(Ok(Compared::Group))),
        "value" => {}
        _ => return Ok(Err("the evaluator's answer was not understood".to_owned())),
    }
    let mut secret = secret_path(&job.path);
    if secret && !job.reveal {
        return Ok(Ok(Ok(Compared::Hidden)));
    }
    match word("t") {
        "lambda" => return Ok(Err("it is a function".to_owned())),
        "set" | "list" => {}
        _ => return Ok(Ok(Err(secret))),
    }
    let names = match say(repl, "__auspex_names", job, deadline, cancel).await? {
        Ok(bytes) => parsed(&bytes),
        Err(failure) => Err(failure.why),
    };
    let names = match names {
        Ok(names) => names,
        // It failed somewhere inside, maybe at a value with a secret name.
        Err(_) if !job.reveal => return Ok(Err(HIDDEN_ERROR.to_owned())),
        Err(why) => return Ok(Err(why)),
    };
    let flag = |k: &str| names.get(k).and_then(Json::as_bool) == Some(true);
    secret |= names
        .get("names")
        .and_then(Json::as_array)
        .is_some_and(|n| n.iter().filter_map(Json::as_str).any(looks_secret));
    Ok(if secret && !job.reveal {
        Ok(Ok(Compared::Hidden))
    } else if flag("fn") {
        Err("it holds a function".to_owned())
    } else if flag("cut") {
        Err("it is too large or too deep to compare".to_owned())
    } else {
        Ok(Err(secret))
    })
}

/// The text with the flake's own source taken out, when it names it. The mark is a control
/// character, which the JSON text never holds raw.
fn rootless(text: &str, root: Option<&str>) -> Option<String> {
    let root = root?;
    text.contains(root).then(|| text.replace(root, "\u{1}"))
}

/// Answers for one machine.
pub(super) async fn look(
    repl: &mut Repl,
    job: &Job,
    deadline: Instant,
    cancel: &CancellationToken,
) -> Result<Field<Value>, Broken> {
    let found = match settled(repl, job, deadline, cancel).await? {
        Ok(Ok(found)) => found,
        Ok(Err(secret)) => {
            let text = say(repl, "__auspex_value", job, deadline, cancel).await?;
            match text.map_err(|f| f.why).map(String::from_utf8) {
                // Only the marker is written so: in a string the quotes are escaped.
                Ok(Ok(text)) if text.contains(r#"{"nf":true}"#) => {
                    return Ok(Err(
                        "it holds a number that cannot be written (infinity or NaN)".to_owned(),
                    ));
                }
                Ok(Ok(text)) if text.len() <= TEXT_CAP => Compared::Value {
                    rootless: rootless(&text, repl.root.as_deref()),
                    text,
                    secret,
                },
                Ok(Ok(_)) => return Ok(Err("it is too large to compare".to_owned())),
                Ok(Err(_)) => return Ok(Err("it holds text that is not UTF-8".to_owned())),
                Err(why) => return Ok(Err(why)),
            }
        }
        Err(why) => return Ok(Err(why)),
    };
    Ok(Ok(Value::Compared(Box::new(found))))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_the_options_own_name_counts_as_not_set() {
        let path = [Segment::Attr("a".to_owned()), Segment::Attr("b".to_owned())];
        let said = |name: &str| {
            format!("error: The option `{name}' was accessed but has no value defined.")
        };
        assert!(unset(&said("a.b"), &path));
        assert!(unset(
            &format!("error:\n       … x\n\n       {}", said("a.b")),
            &path
        ));
        assert!(!unset(&said("a"), &path), "not the option's name");
        assert!(!unset(&said("c.d"), &path), "another option's");
        assert!(!unset(&format!("error: it says {}", said("a.b")), &path));
        assert!(!unset(
            "error: The option `a.b' can no longer be used",
            &path
        ));
    }

    #[test]
    fn every_definition_is_one_line() {
        for line in DEFINITIONS.lines() {
            assert!(line.starts_with("__auspex_"), "{line}");
        }
    }
}
