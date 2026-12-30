//! Where a value was set: the panel's questions, in the same repl as the tree's.
//!
//! The option is found by walking `options`, into submodules through the `valueMeta` the module
//! system keeps of each value. Nix keeps only the winning definitions of an option, so the
//! others are recovered by collecting the evaluation's modules once more, with its already
//! evaluated `config` as their argument, and following each one's definitions to the option:
//! nothing of the machine is evaluated a second time. The result is checked against the winners
//! nix reports, and where it cannot be had the panel says so.
//!
//! Each field is a question of its own, so one that throws costs only itself. All of them share
//! the request's one deadline; when the repl dies part way, what was read is kept.

use auspex_domain::inspect::origin::{
    Field, Origin, parse_definitions, parse_entry, parse_files, parse_meta, parse_roots,
    parse_state, parse_values,
};
use auspex_domain::inspect::{HIDDEN_ERROR, Segment, secret_path};
use tokio::time::Instant;
use tokio_util::sync::CancellationToken;

use super::{Broken, Job, Repl, clean, name_expr, unquote};

/// The definitions every question uses; one repl line each, none evaluated until used.
///
/// `__auspex_find` gives the nearest option on the way to a path, `__auspex_raw` every
/// definition of it with its priority. `__auspex_entry` goes on below an option whose type
/// settles the priority entry by entry (`attrsOf`, `lazyAttrsOf`, a freeform type), giving each
/// definition of the entry with the priority it had at every level; `null` where it cannot, as
/// for a type with a `merge` of its own (told apart only where nixpkgs' types carry `merge.v2`).
/// A repl binding cannot name itself, so a recursive one is a `let`.
pub(super) const DEFINITIONS: &str = r#"__auspex_bump = r: if r == null then null else r // { used = r.used + 1; }
__auspex_inner = let __auspex_inner = meta: rest: if meta ? configuration && meta.configuration ? options then { scope = meta.configuration; inherit rest; used = 0; } else if rest == [ ] then null else let h = builtins.head rest; in if meta ? attrs && builtins.isString h && meta.attrs ? ${h} then __auspex_bump (__auspex_inner meta.attrs.${h} (builtins.tail rest)) else if meta ? list && builtins.isInt h && h < builtins.length meta.list then __auspex_bump (__auspex_inner (builtins.elemAt meta.list h) (builtins.tail rest)) else null; in __auspex_inner
__auspex_go = let __auspex_go = scope: node: rel: rest: used: last: sub: if node._type or null == "option" then let here = { inherit scope rel used sub; opt = node; }; inner = if rest == [ ] || node ? apply then null else __auspex_inner (node.valueMeta or { }) rest; in if inner == null then here else __auspex_go inner.scope inner.scope.options [ ] inner.rest (used + inner.used) here true else if rest != [ ] && builtins.isString (builtins.head rest) && builtins.isAttrs node && node ? ${builtins.head rest} then __auspex_go scope node.${builtins.head rest} (rel ++ [ (builtins.head rest) ]) (builtins.tail rest) (used + 1) last sub else last; in __auspex_go
__auspex_find = path: __auspex_go __auspex_m __auspex_m.options [ ] path 0 null false
__auspex_group = path: builtins.foldl' (n: s: if n != false && builtins.isString s && n ? ${s} then n.${s} else false) __auspex_m.options path != false
__auspex_meta = path: o: builtins.toJSON (if o == null then { none = true; group = __auspex_group path; } else { used = o.used; sub = o.sub; hasApply = o.opt ? apply; loc = map builtins.toString o.opt.loc; type = o.opt.type.description or null; hasDefault = o.opt ? default; hasDefaultText = o.opt ? defaultText; decl = if o.opt ? declarationPositions then map (d: { file = builtins.toString d.file; line = d.line or null; }) o.opt.declarationPositions else map (f: { file = builtins.toString f; line = null; }) o.opt.declarations; })
__auspex_cut = n: s: if builtins.stringLength s > n then builtins.substring 0 n s + "…" else s
__auspex_b = v: let t = builtins.typeOf v; in if t == "set" && v ? type && (builtins.tryEval (v.type == "derivation")).value then "«derivation " + (if v ? name then builtins.toString v.name else "?") + "»" else if t == "set" then "{ " + builtins.toString (builtins.length (builtins.attrNames v)) + " attributes }" else if t == "list" then "[ " + builtins.toString (builtins.length v) + " items ]" else if t == "lambda" then "«function»" else if t == "string" then "\"" + __auspex_cut 200 v + "\"" else if t == "path" then __auspex_cut 200 (builtins.toString v) else builtins.toJSON v
__auspex_one = s: builtins.toString (builtins.stringLength s) + "\n" + s
__auspex_pack = vs: builtins.concatStringsSep "" (map (v: __auspex_one (__auspex_b v)) vs)
__auspex_fod = h: builtins.unsafeDiscardStringContext (builtins.derivation { name = "source"; system = "builtin"; builder = "none"; outputHash = h; outputHashMode = "recursive"; }).outPath
__auspex_roots = x: let file = __auspex_f.outPath + "/flake.lock"; nodes = if builtins.pathExists file then (builtins.fromJSON (builtins.readFile file)).nodes else { }; names = builtins.filter (n: nodes.${n}.locked.narHash or null != null) (builtins.attrNames nodes); in builtins.toJSON ([ { n = ""; p = __auspex_f.sourceInfo.outPath; } ] ++ map (n: { inherit n; p = __auspex_fod nodes.${n}.locked.narHash; }) names)
__auspex_mods = s: let l = __auspex_m.lib or __auspex_m.pkgs.lib; t = s.type or s._module.args.moduleType; sa = t.functor.payload.specialArgs or { }; r = l.modules.collectModules (sa.modulesPath or "") t.getSubModules ({ lib = l; options = s.options; specialArgs = sa; _class = s.class or null; _prefix = [ ]; config = s.config // { _module = s._module; }; } // sa); in if builtins.isList r then r else r.modules
__auspex_mm = __auspex_mods __auspex_m
__auspex_strip = let __auspex_strip = file: v: if v._type or null == "definition" then __auspex_strip (builtins.toString v.file) v.value else if v._type or null == "order" then __auspex_strip file v.content else if v._type or null == "override" then { inherit file; prio = v.priority; value = (__auspex_strip file v.content).value; } else { inherit file; prio = 100; value = v; }; in __auspex_strip
__auspex_raw = o: let l = __auspex_m.lib or __auspex_m.pkgs.lib; start = map (m: { file = builtins.toString m._file; value = m.config; }) (if o.sub then __auspex_mods o.scope else __auspex_mm); step = ds: n: builtins.concatMap (d: builtins.concatMap (c: if builtins.isAttrs c && c ? ${n} then [ { inherit (d) file; value = c.${n}; } ] else [ ]) (l.modules.pushDownProperties d.value)) ds; in builtins.concatMap (d: map (__auspex_strip d.file) (l.modules.dischargeProperties d.value)) (builtins.foldl' step start o.rel)
__auspex_level = cands: h: let l = __auspex_m.lib or __auspex_m.pkgs.lib; parts = map (c: { inherit c; sets = l.modules.pushDownProperties c.value; }) cands; in if builtins.any (p: builtins.any (v: !builtins.isAttrs v) p.sets) parts then null else builtins.concatMap (p: builtins.concatMap (v: if v ? ${h} then map (x: let s = __auspex_strip p.c.file x; in { inherit (s) file value; prios = p.c.prios ++ [ s.prio ]; }) (l.modules.dischargeProperties v.${h}) else [ ]) p.sets) parts
__auspex_stock = t: let l = __auspex_m.lib or __auspex_m.pkgs.lib; in !((l.types.attrsOf l.types.raw).merge ? v2) || (t.merge or null) ? v2
__auspex_settings = c: let l = __auspex_m.lib or __auspex_m.pkgs.lib; in builtins.all (v: builtins.isAttrs v && builtins.all (n: !(v ? ${n})) [ "_file" "_module" "config" "disabledModules" "freeformType" "imports" "key" "meta" "options" ]) (l.modules.pushDownProperties c.value)
__auspex_walk = let __auspex_walk = t: cands: rem: if cands == null then null else if rem == [ ] then cands else if !(__auspex_stock t) then null else let n = t.name or null; in if n == "nullOr" then __auspex_walk t.nestedTypes.elemType cands rem else if (n == "attrsOf" || n == "lazyAttrsOf") && builtins.isString (builtins.head rem) then __auspex_walk t.nestedTypes.elemType (__auspex_level cands (builtins.head rem)) (builtins.tail rem) else null; in __auspex_walk
__auspex_cands = o: map (d: { inherit (d) file value; prios = [ d.prio ]; }) (__auspex_raw o) ++ (if o.opt ? default then [ { file = builtins.toString (builtins.head o.opt.declarations); value = o.opt.default; prios = [ 1500 ]; } ] else [ ])
__auspex_entry = o: rem: if o == null || o.opt ? apply || rem == [ ] then null else let c = o.opt.valueMeta.configuration or null; free = if c == null then null else c._module.freeformType or null; h = builtins.head rem; in if free != null then (if builtins.isString h && !(c.options ? ${h}) then let p = o.opt.highestPrio; won = map (m: { file = builtins.toString m._file; prios = [ p ]; value = m.config; }) (__auspex_mods c); lost = builtins.filter (d: builtins.head d.prios != p) (__auspex_cands o); in if builtins.all __auspex_settings lost then __auspex_walk free (won ++ lost) rem else null else null) else __auspex_walk o.opt.type (__auspex_cands o) rem"#;

const STATE: &str =
    "builtins.toJSON { prio = __auspex_o.opt.highestPrio; defined = __auspex_o.opt.isDefined; }";
const WINNERS: &str =
    "builtins.toJSON (map (d: builtins.toString d.file) __auspex_o.opt.definitionsWithLocations)";
const WINNER_VALUES: &str =
    "__auspex_pack (map (d: d.value) __auspex_o.opt.definitionsWithLocations)";
const DEFAULT: &str = "__auspex_pack [ __auspex_o.opt.default ]";
const DEFAULT_TEXT: &str = "let d = __auspex_o.opt.defaultText; in __auspex_one (__auspex_cut 400 \
                            (if builtins.isString d then d else d.text or \"not said\"))";
const DESCRIPTION: &str = "let d = __auspex_o.opt.description or null; in __auspex_cut 4000 (if d == null then \"\" else if builtins.isString d then d else d.text or \"\")";
const ROOTS: &str = "__auspex_roots null";
const ALL: &str = "builtins.toJSON (map (d: { inherit (d) file prio; }) __auspex_r)";
const ENTRY: &str = "builtins.toJSON (if __auspex_e == null then null else map (d: { inherit (d) file prios; }) __auspex_e)";
const ENTRY_VALUES: &str = "__auspex_pack (map (d: d.value) __auspex_e)";
const LOSER_VALUES: &str = "__auspex_pack (map (d: d.value) (builtins.filter (d: d.prio > __auspex_o.opt.highestPrio) __auspex_r))";

/// The questions of one panel, and why the repl must be ended once one of them killed it.
struct Asking<'a> {
    repl: &'a mut Repl,
    deadline: Instant,
    cancel: &'a CancellationToken,
    dead: Option<String>,
}

impl Asking<'_> {
    /// The string `lines` end in, read by `parse`.
    async fn field<T>(
        &mut self,
        lines: &str,
        parse: impl FnOnce(&[u8]) -> Field<T>,
    ) -> Result<Field<T>, Broken> {
        if let Some(why) = &self.dead {
            return Ok(Err(why.clone()));
        }
        match self.repl.ask(lines, self.deadline, self.cancel).await {
            Ok(said) => Ok(match said.out.as_deref().and_then(unquote) {
                Some(bytes) => parse(&bytes),
                None => Err(clean::error_text(&said.err, false)),
            }),
            Err(Broken::Cancelled) => Err(Broken::Cancelled),
            Err(Broken::Failed(why)) => {
                self.dead = Some(why.clone());
                Ok(Err(why))
            }
        }
    }
}

/// The list of a path's segments.
pub(super) fn segments(path: &[Segment]) -> String {
    let items: Vec<String> = path
        .iter()
        .map(|s| match s {
            Segment::Index(i) => i.to_string(),
            Segment::Attr(name) => name_expr(name),
        })
        .collect();
    format!("[ {} ]", items.join(" "))
}

fn one(values: &[u8]) -> Field<String> {
    parse_values(values)?
        .pop()
        .ok_or_else(|| "the evaluator's answer was not understood".to_owned())
}

#[expect(clippy::unnecessary_wraps, reason = "read like the other fields")]
fn text(bytes: &[u8]) -> Field<String> {
    Ok(String::from_utf8_lossy(bytes).into_owned())
}

/// Asks everything the panel shows. The second value is set when the repl must be ended.
///
/// For a secret-looking path that is not revealed, no value is asked for.
pub(super) async fn look(
    repl: &mut Repl,
    job: &Job,
    deadline: Instant,
    cancel: &CancellationToken,
) -> Result<(Origin, bool), Broken> {
    let mut asking = Asking {
        repl,
        deadline,
        cancel,
        dead: None,
    };
    let hidden = !job.reveal && secret_path(&job.path);
    let mut origin = Origin {
        hidden,
        ..Origin::default()
    };
    let names = segments(&job.path);
    let first = format!(
        "__auspex_o = __auspex_find {names}\n__auspex_r = __auspex_raw __auspex_o\n\
         __auspex_meta {names} __auspex_o"
    );
    let meta = match asking.field(&first, parse_meta).await? {
        Ok((found, group)) => {
            origin.group = group;
            Ok(found)
        }
        Err(why) => Err(why),
    };
    if let Ok(Some(found)) = &meta {
        let below = job.path.get(found.used..).unwrap_or_default();
        let entry = (!below.is_empty() && !found.has_apply).then(|| {
            format!(
                "__auspex_e = __auspex_entry __auspex_o {}\n{ENTRY}",
                segments(below)
            )
        });
        let (has_default, has_text) = (found.has_default, found.has_default_text);
        origin.state = Some(asking.field(STATE, parse_state).await?);
        origin.winners = Some(asking.field(WINNERS, parse_files).await?);
        origin.description = Some(asking.field(DESCRIPTION, text).await?);
        // A failure here only leaves the paths as nix wrote them.
        origin.roots = asking.field(ROOTS, parse_roots).await?.unwrap_or_default();
        origin.all = Some(asking.field(ALL, parse_definitions).await?);
        if let Some(entry) = entry {
            origin.entry = Some(asking.field(&entry, parse_entry).await?);
        }
        if !hidden {
            if matches!(origin.entry, Some(Ok(Some(_)))) {
                origin.entry_values = Some(asking.field(ENTRY_VALUES, parse_values).await?);
            }
            origin.winner_values = Some(asking.field(WINNER_VALUES, parse_values).await?);
            origin.loser_values = Some(asking.field(LOSER_VALUES, parse_values).await?);
            if has_default {
                origin.default = Some(asking.field(DEFAULT, one).await?);
            } else if has_text {
                origin.default = Some(asking.field(DEFAULT_TEXT, one).await?);
            }
        }
    }
    origin.meta = Some(meta);
    if hidden {
        origin.withhold(HIDDEN_ERROR);
    }
    Ok((origin, asking.dead.is_some()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_hostile_name_is_a_string_and_nothing_else() {
        let path = [
            Segment::Attr("${abort 1}\"; x".to_owned()),
            Segment::Index(3),
            Segment::Attr("e\u{1b}".to_owned()),
        ];
        let list = segments(&path);
        assert!(
            list.starts_with(r#"[ "\${abort 1}\"; x" 3 (builtins.fromJSON "#),
            "{list}"
        );
        assert!(!list.contains('\u{1b}'));
    }

    #[test]
    fn every_definition_is_one_line() {
        for line in DEFINITIONS.lines() {
            assert!(line.starts_with("__auspex_"), "{line}");
        }
    }
}
