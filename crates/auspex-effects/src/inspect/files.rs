//! What one file sets: the questions of the files view, in the same repl as the tree's.
//!
//! The modules are the ones [`super::origin`] collects. A file's rows come from walking each of
//! its modules' `config` beside `options`, stopping at an option: names only, so no condition is
//! evaluated and no value read. A mistake that nix cannot catch (a missing attribute, a wrong
//! type) fails the whole walk; then each top-level name is walked by itself, so that at best it
//! costs only its own row. Often it fails every name, the whole `config` failing with it. A row's
//! mark is one question more, about that file's modules alone: it evaluates the conditions and
//! the outermost form of the definitions, which can start a build.

use auspex_domain::fleet::MachineClass;
use auspex_domain::inspect::files::{
    FileRows, Found, RowFound, What, parse_file_list, parse_file_rows, parse_marked, parse_rows,
};
use auspex_domain::inspect::origin::{Field, parse_roots};
use auspex_domain::inspect::{HIDDEN_ERROR, Segment, Value, secret_path};
use serde_json::Value as Json;
use tokio::time::Instant;
use tokio_util::sync::CancellationToken;

use super::origin::segments;
use super::{Broken, Job, Repl, clean, name_expr, nix_string, unquote};

/// The definitions of the files view; one repl line each, after [`super::origin::DEFINITIONS`].
pub(super) const DEFINITIONS: &str = r#"__auspex_lib = __auspex_m.lib or __auspex_m.pkgs.lib
__auspex_modpath = let t = __auspex_m.type or __auspex_m._module.args.moduleType; in builtins.toString (t.functor.payload.specialArgs.modulesPath or "")
__auspex_anon = m: builtins.match ".*:anon-[0-9]+" (builtins.toString (m.key or "")) != null
__auspex_files = x: let p = builtins.tryEval __auspex_modpath; in builtins.toJSON { nixpkgs = if p.success then p.value else ""; mods = map (m: { f = builtins.toString m._file; a = __auspex_anon m; o = (m.options or { }) != { }; }) __auspex_mm; }
__auspex_of = f: builtins.filter (m: builtins.toString m._file == f) __auspex_mm
__auspex_free = let r = builtins.tryEval ((__auspex_m.options._module.freeformType.value or null) != null); in r.success && r.value
__auspex_walk_opts = let go = node: v: path: if node._type or null == "option" then [ { p = path; } ] else let r = builtins.tryEval (let s = __auspex_lib.modules.pushDownProperties v; in if builtins.all builtins.isAttrs s then s else null); in if !r.success || r.value == null then [ { p = path; e = true; } ] else builtins.concatMap (set: builtins.concatMap (n: if node ? ${n} then go node.${n} set.${n} (path ++ [ n ]) else [ { p = path ++ [ n ]; x = true; f = __auspex_free; } ]) (builtins.attrNames set)) r.value; in go
__auspex_rows = f: let ms = __auspex_of f; in builtins.toJSON { n = builtins.length ms; a = builtins.length (builtins.filter __auspex_anon ms); o = builtins.any (m: (m.options or { }) != { }) ms; rows = builtins.concatMap (m: __auspex_walk_opts __auspex_m.options m.config [ ]) ms; }
__auspex_counts = f: let ms = __auspex_of f; in builtins.toJSON { n = builtins.length ms; a = builtins.length (builtins.filter __auspex_anon ms); o = builtins.any (m: (m.options or { }) != { }) ms; rows = [ ]; }
__auspex_tops = f: builtins.toJSON (builtins.attrNames (builtins.listToAttrs (builtins.concatMap (m: builtins.concatMap (s: if builtins.isAttrs s then map (n: { name = n; value = null; }) (builtins.attrNames s) else [ ]) (__auspex_lib.modules.pushDownProperties m.config)) (__auspex_of f))))
__auspex_top = f: n: builtins.toJSON (builtins.concatMap (m: builtins.concatMap (s: if builtins.isAttrs s && s ? ${n} then (if __auspex_m.options ? ${n} then __auspex_walk_opts __auspex_m.options.${n} s.${n} [ n ] else [ { p = [ n ]; x = true; f = __auspex_free; } ]) else [ ]) (__auspex_lib.modules.pushDownProperties m.config)) (__auspex_of f))
__auspex_mark = f: path: let l = __auspex_lib; o = builtins.foldl' (n: s: n.${s}) __auspex_m.options path; found = builtins.foldl' (vs: n: builtins.concatMap (v: builtins.concatMap (c: if builtins.isAttrs c && c ? ${n} then [ c.${n} ] else [ ]) (l.modules.pushDownProperties v)) vs) (map (m: m.config) (__auspex_of f)) path; defs = builtins.concatMap (v: map (__auspex_strip f) (l.modules.dischargeProperties v)) found; about = o.description or null; text = if about == null then "" else if builtins.isString about then about else about.text or ""; alias = builtins.substring 0 18 text == "Alias of {option}`"; held = builtins.filter (v: builtins.isAttrs v && !(v ? type && (builtins.tryEval (v.type == "derivation")).value)) (map (d: d.value) defs); names = builtins.attrNames (builtins.listToAttrs (builtins.concatMap (v: map (n: { name = n; value = null; }) (builtins.attrNames v)) held)); count = builtins.length names; hidden = (o.visible or true) == false && !(o ? description); in builtins.toJSON { inherit hidden; alias = if alias then __auspex_cut 200 text else null; high = if alias || defs == [ ] then null else o.highestPrio; defs = map (d: { inherit (d) file prio; }) defs; won = if alias || defs == [ ] then [ ] else map (d: builtins.toString d.file) o.definitionsWithLocations; n = count; names = builtins.genList (builtins.elemAt names) (if count < 8 then count else 8); }"#;

/// Asks `lines`: the string they end in, or what nix said.
async fn say(
    repl: &mut Repl,
    lines: &str,
    deadline: Instant,
    cancel: &CancellationToken,
) -> Result<Field<Vec<u8>>, Broken> {
    let said = repl.ask(lines, deadline, cancel).await?;
    Ok(said
        .out
        .as_deref()
        .and_then(unquote)
        .ok_or_else(|| clean::error_text(&said.err, false)))
}

/// Walks a file's top-level names one at a time, once walking them together failed.
async fn by_top(
    repl: &mut Repl,
    file: &str,
    deadline: Instant,
    cancel: &CancellationToken,
) -> Result<Field<FileRows>, Broken> {
    let file = nix_string(file);
    let mut rows = match say(repl, &format!("__auspex_counts {file}"), deadline, cancel)
        .await?
        .and_then(|b| parse_file_rows(&b))
    {
        Ok(rows) => rows,
        Err(why) => return Ok(Err(why)),
    };
    let tops: Vec<String> = match say(repl, &format!("__auspex_tops {file}"), deadline, cancel)
        .await?
        .and_then(|b| serde_json::from_slice(&b).map_err(|e| e.to_string()))
    {
        Ok(tops) => tops,
        Err(why) => return Ok(Err(why)),
    };
    for top in tops {
        let name = [Segment::Attr(top.clone())];
        let line = format!("__auspex_top {file} {}", name_expr(&top));
        let walked = say(repl, &line, deadline, cancel).await?.and_then(|b| {
            let json: Json = serde_json::from_slice(&b).map_err(|e| e.to_string())?;
            parse_rows(&json)
        });
        match walked {
            Ok(found) => rows.rows.extend(found),
            Err(why) => rows.rows.push(RowFound {
                path: vec![top],
                found: Found::Broken(Some(if secret_path(&name) {
                    HIDDEN_ERROR.to_owned()
                } else {
                    why
                })),
            }),
        }
    }
    Ok(Ok(rows))
}

/// Answers a question of the files view.
pub(super) async fn look(
    repl: &mut Repl,
    job: &Job,
    deadline: Instant,
    cancel: &CancellationToken,
) -> Result<Field<Value>, Broken> {
    // The lock file's places only shorten paths: without them they are shown as nix wrote them.
    let roots = |said: Field<Vec<u8>>| said.and_then(|b| parse_roots(&b)).unwrap_or_default();
    Ok(match &job.what {
        What::Files => {
            let list = say(repl, "__auspex_files null", deadline, cancel)
                .await?
                .and_then(|b| parse_file_list(&b));
            match list {
                Ok(mut list) => {
                    list.roots = roots(say(repl, "__auspex_roots null", deadline, cancel).await?);
                    list.darwin = job.class == MachineClass::Darwin;
                    Ok(Value::Files(Box::new(list)))
                }
                Err(why) => Err(why),
            }
        }
        What::FileRows(file) => {
            let line = format!("__auspex_rows {}", nix_string(file));
            let walked = say(repl, &line, deadline, cancel)
                .await?
                .and_then(|b| parse_file_rows(&b));
            let walked = match walked {
                Ok(rows) => Ok(rows),
                Err(_) => by_top(repl, file, deadline, cancel).await?,
            };
            match walked {
                Ok(mut rows) => {
                    rows.roots = roots(say(repl, "__auspex_roots null", deadline, cancel).await?);
                    Ok(Value::FileRows(Box::new(rows)))
                }
                Err(why) => Err(why),
            }
        }
        What::FileRow(file) => {
            let line = format!("__auspex_mark {} {}", nix_string(file), segments(&job.path));
            say(repl, &line, deadline, cancel)
                .await?
                .and_then(|b| parse_marked(&b))
                .map(|m| Value::Marked(Box::new(m)))
        }
        What::Node | What::Origin | What::Compare | What::Source => {
            Err("not a question about files".to_owned())
        }
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_definition_is_one_line() {
        for line in DEFINITIONS.lines() {
            assert!(line.starts_with("__auspex_"), "{line}");
        }
    }
}
