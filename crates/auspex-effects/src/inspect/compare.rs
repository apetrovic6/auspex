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
__auspex_kind = path: let a = __auspex_at path; in builtins.toJSON { inherit (a) k; t = if a.k != "value" then "" else if __auspex_isdrv a.c then "drv" else builtins.typeOf a.c; }
__auspex_scan = let go = d: a: v: if a.stop then a else if a.n >= 4000 || d > 64 then a // { stop = true; cut = true; } else let t = builtins.typeOf v; b = a // { n = a.n + 1; }; in if t == "set" then if __auspex_isdrv v then b else builtins.foldl' (x: k: let names = x.names // { ${k} = null; }; in builtins.seq names (go (d + 1) (x // { inherit names; }) v.${k})) b (builtins.attrNames v) else if t == "list" then builtins.foldl' (go (d + 1)) b v else if t == "lambda" then b // { stop = true; fn = true; } else if t == "string" then let z = b.z + builtins.stringLength v; in b // { inherit z; stop = z > 65536; cut = z > 65536; } else b; in go
__auspex_names = path: let r = __auspex_scan 0 { n = 0; z = 0; stop = false; cut = false; fn = false; names = { }; } (__auspex_at path).c; in builtins.toJSON { inherit (r) cut fn; names = builtins.attrNames r.names; }
__auspex_canon = let go = v: let t = builtins.typeOf v; in if t == "set" then if __auspex_isdrv v then { d = builtins.unsafeDiscardStringContext v.outPath; } else { s = builtins.mapAttrs (_: go) v; } else if t == "list" then { l = map go v; } else if t == "path" then { p = toString v; } else if t == "string" then builtins.unsafeDiscardStringContext v else v; in go
__auspex_value = path: builtins.toJSON (__auspex_canon (__auspex_at path).c)"#;

/// What [`say`] answers in place of nix's words for an option with no value.
const NOT_SET: &str = "not set";

/// Puts what nix wanted and was not given in the place of its own words.
pub(super) fn explain(why: &mut String) {
    if offline::wanted_the_network(why) {
        "it needs a download, and auspex does not fetch".clone_into(why);
    } else if offline::wanted_to_build(why) {
        "it needs a build, and auspex does not build".clone_into(why);
    }
}

/// Whether nix failed because the option at the path, or one the path goes into, has no value.
/// The name must be that one's: an unset option read on the way to it is a failure.
fn unset(said: &str, path: &[Segment]) -> bool {
    let mut name = String::new();
    path.iter().any(|segment| {
        let Segment::Attr(a) = segment else {
            return false;
        };
        if !name.is_empty() {
            name.push('.');
        }
        name.push_str(a);
        [
            format!("The option `{name}' was accessed but has no value defined"),
            format!("The option `{name}' is used but not defined"),
        ]
        .iter()
        .any(|m| said.contains(m.as_str()))
    })
}

/// Asks `function` of the job's path: the string it answers, or what nix said.
async fn say(
    repl: &mut Repl,
    function: &str,
    job: &Job,
    deadline: Instant,
    cancel: &CancellationToken,
) -> Result<Field<Vec<u8>>, Broken> {
    let line = format!("{function} {}", segments(&job.path));
    let said = repl.ask(&line, deadline, cancel).await?;
    Ok(said.out.as_deref().and_then(unquote).ok_or_else(|| {
        let mut why = clean::error_text(&said.err, false);
        // Before the cleaned text loses what tells them apart.
        let raw = String::from_utf8_lossy(&said.err);
        if unset(&raw, &job.path) {
            return NOT_SET.to_owned();
        }
        if offline::wanted_the_network(&raw) || offline::wanted_to_build(&raw) {
            why = raw.into_owned();
            explain(&mut why);
        }
        why
    }))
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
    let kind = match say(repl, "__auspex_kind", job, deadline, cancel)
        .await?
        .and_then(|b| parsed(&b))
    {
        Ok(kind) => kind,
        Err(why) if why == NOT_SET => return Ok(Ok(Ok(Compared::NotSet))),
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
    let names = say(repl, "__auspex_names", job, deadline, cancel)
        .await?
        .and_then(|b| parsed(&b));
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
            match text.map(String::from_utf8) {
                Ok(Ok(text)) if text.len() <= TEXT_CAP => Compared::Value { text, secret },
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
    fn only_the_paths_own_option_counts_as_not_set() {
        let path = [Segment::Attr("a".to_owned()), Segment::Attr("b".to_owned())];
        let said = |name: &str| {
            format!("error: The option `{name}' was accessed but has no value defined.")
        };
        assert!(unset(&said("a.b"), &path));
        assert!(unset(&said("a"), &path));
        assert!(!unset(&said("c.d"), &path), "another option's");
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
