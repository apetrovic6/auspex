//! The config inspector's evaluator against a fake `nix` that plays a repl: answers, errors, a
//! hang, a crash, a huge answer, output that looks like the framing, and the child's end.

#![cfg(unix)]

mod common;

use std::fs;
use std::path::Path;
use std::time::Duration;

use auspex_domain::behind::DeployedCommit;
use auspex_domain::fleet::MachineClass;
use auspex_domain::inspect::compare::Compared;
use auspex_domain::inspect::files::{Found, What};
use auspex_domain::inspect::{Answer, Segment, Value};
use auspex_effects::inspect::{Job, Params, session};
use auspex_effects::{CancellationToken, Cancelled};
use common::{PATIENT, still_alive_within, tempdir, tools, wait_for_pids};
use tokio::sync::{mpsc, oneshot};
use tokio::task::JoinHandle;

/// A repl that does what the looked-at name says.
const REPL: &str = r#"echo $$ >> '@dir@/pids'
printf '%s\n' "$*" >> '@dir@/argv'
printf '%s\n' "$GC_MAXIMUM_HEAP_SIZE" >> '@dir@/heap'
printf '%s %s\n' "${http_proxy:-none}" "${GIT_ALLOW_PROTOCOL:-none}" >> '@dir@/env'
case "$*" in
  *'flake metadata'*) [ -e '@dir@/metadata' ] && . '@dir@/metadata'; exit 0 ;;
esac
echo 'Nix fake' >&2
while IFS= read -r line; do
  printf '%s\n' "$line" >> '@dir@/lines'
  case "$line" in
    'builtins.trace "'*)
      m=${line#'builtins.trace "'}; m=${m%%'"'*}
      printf 'trace: %s\n' "$m" >&2
      printf '\033[35;1m"%s"\033[0m\n' "$m" ;;
    '__auspex_kind [ "one" ]') printf '%s\n' '"{\"k\":\"value\",\"t\":\"int\"}"' ;;
    '__auspex_value [ "one" ]') printf '%s\n' '"1"' ;;
    '__auspex_kind [ "unset" ]') echo "error: The option \`unset' was accessed but has no value defined." >&2 ;;
    '__auspex_kind [ "keys" ]'|'__auspex_kind [ "deep" ]'|'__auspex_kind [ "fun" ]') printf '%s\n' '"{\"k\":\"value\",\"t\":\"set\"}"' ;;
    '__auspex_names [ "keys" ]') printf '%s\n' '"{\"cut\":false,\"fn\":false,\"names\":[\"password\"]}"' ;;
    '__auspex_value [ "keys" ]') printf '%s\n' '"{\"s\":[[\"password\",\"HUNTER\"]]}"' ;;
    '__auspex_names [ "fun" ]') printf '%s\n' '"{\"cut\":false,\"fn\":true,\"names\":[]}"' ;;
    '__auspex_names [ "deep" ]') echo 'error: HUNTER is no good' >&2 ;;
    '__auspex_kind [ "builds" ]') echo "error: Unable to start any build; either increase '--max-jobs' or enable remote builds." >&2 ;;
    '__auspex_kind [ "fetches" ]') printf '%s\n' 'error:' "       … while fetching" '' "       error: unable to download 'https://example.invalid/x': Couldn't connect" >&2 ;;
    '__auspex_kind [ "slow" ]') '@sleep@' 150 & echo $! >> '@dir@/pids'; wait ;;
    '__auspex_own [ "unset" ]') printf '%s\n' '"{\"n\":1,\"d\":false}"' ;;
    '__auspex_own [ "inner" ]') printf '%s\n' '"{\"n\":1,\"d\":true}"' ;;
    '__auspex_kind [ "inner" ]') echo "error: The option \`inner' was accessed but has no value defined." >&2 ;;
    '__auspex_kind [ "big" ]') printf '%s\n' '"{\"k\":\"value\",\"t\":\"string\"}"' ;;
    '__auspex_value [ "big" ]') printf '"%070000d"\n' 0 ;;
    '__auspex_files null')
      printf '%s\n' '"{\"nixpkgs\":\"/np\",\"mods\":[{\"f\":\"/f/a.nix\",\"a\":false,\"o\":false}]}"' ;;
    '__auspex_rows "/f/ok.nix"') printf '%s\n' '"{\"n\":1,\"a\":0,\"o\":false,\"rows\":[{\"p\":[\"a\"]},{\"p\":[\"b\"],\"e\":true}]}"' ;;
    '__auspex_rows "/f/split.nix"') echo 'error: attribute missing' >&2 ;;
    '__auspex_counts "/f/split.nix"') printf '%s\n' '"{\"n\":1,\"a\":0,\"o\":true,\"rows\":[]}"' ;;
    '__auspex_tops "/f/split.nix"') printf '%s\n' '"[\"good\",\"password\",\"wrong\"]"' ;;
    '__auspex_top "/f/split.nix" "good"') printf '%s\n' '"[{\"p\":[\"good\",\"x\"]}]"' ;;
    '__auspex_top "/f/split.nix" '*) echo 'error: cannot coerce a set to a string: { a = "HUNTER"; }' >&2 ;;
    '__auspex_rows "/f/hang.nix"') '@sleep@' 150 & echo $! >> '@dir@/pids'; wait ;;
    '__auspex_rows "/f/huge.nix"') while :; do printf '%s\n' xxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxx; done ;;
    '__auspex_mark "/f/a.nix" [ "a" ]') printf '%s\n' '"{\"alias\":null,\"high\":100,\"defs\":[{\"file\":\"/f/a.nix\",\"prio\":100}],\"won\":[\"/f/a.nix\"],\"n\":0,\"names\":[]}"' ;;
    '__auspex_mark '*) echo 'error: cannot coerce a set to a string: { a = "HUNTER"; }' >&2 ;;
    '__auspex_o = '*) asked=$line ;;
    '__auspex_'*' = '*) ;;
    '__auspex_meta '*' __auspex_o')
      printf '%s\n' '"{\"used\":1,\"sub\":false,\"loc\":[\"a\"],\"type\":\"string\",\"hasDefault\":true,\"hasDefaultText\":false,\"hasApply\":false,\"decl\":[{\"file\":\"/f/o.nix\",\"line\":3}]}"' ;;
    'builtins.toJSON { prio = '*) printf '%s\n' '"{\"prio\":100,\"defined\":true}"' ;;
    'builtins.toJSON (map (d: builtins.toString d.file)'*) printf '%s\n' '"[\"/f/a.nix\"]"' ;;
    'let d = __auspex_o.opt.description'*)
      case "$asked" in
        *'"one_throws"'*) printf '%s\n' 'error: boom "HUNTER-description"' >&2 ;;
        *) printf '%s\n' '"About it."' ;;
      esac ;;
    '__auspex_roots null') printf '%s\n' '"[]"' ;;
    *'inherit (d) file prio; }) __auspex_r)')
      case "$asked" in
        *'"field_hangs"'*) '@sleep@' 150 & echo $! >> '@dir@/pids'; wait ;;
        *'"field_crashes"'*) echo 'error: stack overflow' >&2; exit 3 ;;
        *) printf '%s\n' '"[{\"file\":\"/f/a.nix\",\"prio\":100},{\"file\":\"/f/b.nix\",\"prio\":1000}]"' ;;
      esac ;;
    'builtins.toJSON (if __auspex_e == null'*) printf '%s\n' '"[{\"file\":\"/f/a.nix\",\"prios\":[100,100]}]"' ;;
    '__auspex_pack (map (d: d.value) __auspex_e)') printf '%s\n' '"6\n\"HUNT\""' ;;
    '__auspex_pack (map (d: d.value) __auspex_o'*) printf '%s\n' '"6\n\"HUNT\""' ;;
    '__auspex_pack (map (d: d.value) (builtins.filter'*) printf '%s\n' '"5\n\"low\""' ;;
    '__auspex_pack [ __auspex_o.opt.default ]') printf '%s\n' '"4\n\"d\"\n"' ;;
    builtins.toJSON*) printf '%s\n' '"{\"rev\":\"abc\",\"dirty\":null,\"full\":\"abcdef\"}"' ;;
    *'"leak"') printf '%s\n' 'error: cannot coerce a set to a string: { a = "HUNTER"; }' >&2 ;;
    *'"normal"') printf '\033[35;1m%s\033[0m\n\n' '"{\"t\":\"int\"}\n7"' ;;
    *'"error"') printf '%s\n' 'error:' '       … while evaluating' '' '       error: boom' >&2 ;;
    *'"hang"') '@sleep@' 150 & echo $! >> '@dir@/pids'; wait ;;
    *'"crash"') echo 'error: stack overflow' >&2; exit 3 ;;
    *'"huge"') while :; do printf '%s\n' xxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxx; done ;;
    *'"tricky"')
      echo 'trace: auspex-00000000000000000000000000000000' >&2
      printf '%s\n' '"{\"t\":\"string\",\"n\":9}\ntrace: auspex-0\n\"auspex-0\"\u001b[2J"' ;;
    *) echo 'error: attribute missing' >&2 ;;
  esac
done"#;

struct Fake {
    dir: tempfile::TempDir,
    jobs: mpsc::UnboundedSender<Job>,
    cancel: CancellationToken,
    task: JoinHandle<()>,
}

fn fake(timeout: Duration) -> Option<Fake> {
    let tools = tools(&["sleep"])?;
    let dir = tempdir();
    let program = tools.script(dir.path(), "nix", REPL).into_os_string();
    let (jobs, incoming) = mpsc::unbounded_channel();
    let cancel = CancellationToken::new();
    let params = Params {
        program,
        git: "git".into(),
        timeout,
        max_memory_mib: 256,
    };
    let task = tokio::spawn(session(params, incoming, cancel.clone()));
    Some(Fake {
        dir,
        jobs,
        cancel,
        task,
    })
}

impl Fake {
    fn send(
        &self,
        name: &str,
    ) -> (
        CancellationToken,
        oneshot::Receiver<Result<Answer, Cancelled>>,
    ) {
        self.send_as(name, true)
    }

    fn send_as(
        &self,
        name: &str,
        reveal: bool,
    ) -> (
        CancellationToken,
        oneshot::Receiver<Result<Answer, Cancelled>>,
    ) {
        let cancel = CancellationToken::new();
        let (reply, answer) = oneshot::channel();
        self.jobs
            .send(Job {
                flake: "github:o/r".to_owned(),
                machine: "luna".to_owned(),
                class: MachineClass::Nixos,
                path: vec![Segment::Attr(name.to_owned())],
                reveal,
                what: What::Node,
                at: None,
                cancel: cancel.clone(),
                reply,
            })
            .unwrap();
        (cancel, answer)
    }

    /// Asks where the value of `name` was set.
    fn panel(
        &self,
        name: &str,
        reveal: bool,
    ) -> (
        CancellationToken,
        oneshot::Receiver<Result<Answer, Cancelled>>,
    ) {
        self.panel_at(&[name], reveal)
    }

    fn panel_at(
        &self,
        names: &[&str],
        reveal: bool,
    ) -> (
        CancellationToken,
        oneshot::Receiver<Result<Answer, Cancelled>>,
    ) {
        let cancel = CancellationToken::new();
        let (reply, answer) = oneshot::channel();
        self.jobs
            .send(Job {
                flake: "github:o/r".to_owned(),
                machine: "luna".to_owned(),
                class: MachineClass::Nixos,
                path: names
                    .iter()
                    .map(|n| Segment::Attr((*n).to_owned()))
                    .collect(),
                reveal,
                what: What::Origin,
                at: None,
                cancel: cancel.clone(),
                reply,
            })
            .unwrap();
        (cancel, answer)
    }

    /// The panel's text.
    async fn shown(&self, name: &str, reveal: bool) -> String {
        let (_cancel, answer) = self.panel(name, reveal);
        let answer = tokio::time::timeout(PATIENT, answer)
            .await
            .unwrap()
            .unwrap()
            .unwrap();
        let Ok(Value::Origin(found)) = answer.node else {
            panic!("no panel: {answer:?}");
        };
        found
            .lines(&[Segment::Attr("a".to_owned())])
            .iter()
            .map(|l| l.text.clone())
            .collect::<Vec<_>>()
            .join("\n")
    }

    async fn ask(&self, name: &str) -> Answer {
        let (_cancel, answer) = self.send(name);
        tokio::time::timeout(PATIENT, answer)
            .await
            .unwrap()
            .unwrap()
            .unwrap()
    }

    fn pids(&self, n: usize) -> Vec<i32> {
        wait_for_pids(&self.dir.path().join("pids"), n)
    }

    fn read(&self, file: &str) -> String {
        fs::read_to_string(Path::new(self.dir.path()).join(file)).unwrap()
    }

    /// Ends the session and checks that nothing it started is left.
    async fn end(self) {
        let pids = self.pids(1);
        drop(self.jobs);
        tokio::time::timeout(PATIENT, self.task)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(still_alive_within(&pids, PATIENT), [0i32; 0]);
    }
}

fn why(answer: &Answer) -> &str {
    answer.node.as_ref().unwrap_err()
}

#[expect(clippy::unnecessary_wraps, reason = "compared with a node")]
fn seven() -> Result<Value, String> {
    Ok(Value::Scalar("7".to_owned()))
}

#[tokio::test]
async fn one_repl_answers_values_and_errors() {
    let Some(f) = fake(PATIENT) else { return };
    let first = f.ask("normal").await;
    assert_eq!(first.node, seven());
    assert_eq!(first.source.as_deref(), Some("rev abc"));
    let failed = f.ask("error").await;
    assert_eq!(why(&failed), "error: boom");
    assert_eq!(f.ask("normal").await.node, seven());
    assert_eq!(f.pids(1).len(), 1, "one child for the session");
    let argv = f.read("argv");
    assert!(argv.starts_with("repl --quiet"), "{argv}");
    // A flake's own `nixConfig` is not taken.
    assert!(
        argv.contains("--option accept-flake-config false"),
        "{argv}"
    );
    assert_eq!(f.read("heap"), format!("{}\n", 256 << 20));
    let lines = f.read("lines");
    assert!(
        lines.contains("__auspex_f = builtins.getFlake \"github:o/r\""),
        "{lines}"
    );
    assert!(
        lines.contains(
            "__auspex_m = __auspex_f.nixosConfigurations.\"luna\"\n__auspex_c = __auspex_m.config"
        ),
        "{lines}"
    );
    f.end().await;
}

#[tokio::test]
async fn errors_are_cleaned_and_say_nothing_for_a_secret_not_asked_for() {
    let Some(f) = fake(PATIENT) else { return };
    let shown = f.ask("leak").await;
    assert_eq!(why(&shown), "error: cannot coerce a set to a string: …");
    let (_cancel, answer) = f.send_as("password", false);
    let kept = answer.await.unwrap().unwrap();
    assert_eq!(why(&kept), auspex_domain::inspect::HIDDEN_ERROR);
    f.end().await;
}

#[tokio::test]
async fn each_repl_says_which_it_is_and_what_it_loaded() {
    let Some(f) = fake(PATIENT) else { return };
    let loaded = |a: &Answer| a.loaded.clone().unwrap();
    let first = loaded(&f.ask("normal").await);
    assert_eq!(first.fingerprint.as_deref(), Some("full \"abcdef\""));
    assert_eq!(loaded(&f.ask("normal").await), first);
    f.ask("crash").await;
    let second = loaded(&f.ask("normal").await);
    assert_ne!(second.repl, first.repl);
    assert_eq!(second.fingerprint, first.fingerprint);
    f.end().await;
}

#[tokio::test]
async fn output_that_looks_like_the_framing_is_part_of_the_value() {
    let Some(f) = fake(PATIENT) else { return };
    let Ok(Value::Str { text, .. }) = f.ask("tricky").await.node else {
        panic!("not a string");
    };
    // Raw: making it safe is the tree's, which draws it.
    assert!(
        text.starts_with("trace: auspex-0\n\"auspex-0\""),
        "{text:?}"
    );
    assert_eq!(f.ask("normal").await.node, seven());
    f.end().await;
}

#[tokio::test]
async fn a_hostile_name_is_only_ever_a_string() {
    let Some(f) = fake(PATIENT) else { return };
    f.ask("x\"; ${builtins.abort \"p\"}\n:q\u{1b}").await;
    let lines = f.read("lines");
    // The helpers interpolate names of their own; the looked-at one never does.
    let unescaped = lines
        .match_indices("${builtins.abort")
        .filter(|(at, _)| !lines[..*at].ends_with('\\'));
    assert_eq!(unescaped.count(), 0, "{lines}");
    assert!(!lines.contains('\u{1b}'), "{lines}");
    assert!(!lines.lines().any(|l| l.starts_with(':')), "{lines}");
    f.end().await;
}

#[tokio::test]
async fn a_hang_ends_the_repl_and_the_next_request_starts_another() {
    let Some(f) = fake(Duration::from_secs(5)) else {
        return;
    };
    let hung = f.ask("hang").await;
    assert!(why(&hung).contains("timed out"), "{hung:?}");
    let pids = f.pids(2);
    assert_eq!(still_alive_within(&pids, PATIENT), [0i32; 0]);
    assert_eq!(f.ask("normal").await.node, seven());
    assert_eq!(f.pids(3).len(), 3);
    f.end().await;
}

#[tokio::test]
async fn a_crash_is_an_error_on_that_node() {
    let Some(f) = fake(PATIENT) else { return };
    let crashed = f.ask("crash").await;
    assert!(why(&crashed).contains("stack overflow"), "{crashed:?}");
    assert_eq!(f.ask("normal").await.node, seven());
    f.end().await;
}

#[tokio::test]
async fn a_huge_answer_is_cut_off() {
    let Some(f) = fake(PATIENT) else { return };
    let huge = f.ask("huge").await;
    assert!(why(&huge).contains("larger than"), "{huge:?}");
    assert_eq!(f.ask("normal").await.node, seven());
    f.end().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn cancelling_a_request_or_the_session_leaves_no_child() {
    let Some(f) = fake(PATIENT) else { return };
    let (cancel, answer) = f.send("hang");
    let pids = f.pids(2);
    cancel.cancel();
    assert_eq!(answer.await.unwrap(), Err(Cancelled));
    assert_eq!(still_alive_within(&pids, PATIENT), [0i32; 0]);

    // The session's own end (quit) with a request in hand.
    let (_cancel, answer) = f.send("hang");
    let pids = f.pids(4);
    f.cancel.cancel();
    assert_eq!(answer.await.unwrap(), Err(Cancelled));
    f.task.await.unwrap();
    assert_eq!(still_alive_within(&pids, PATIENT), [0i32; 0]);
}

#[tokio::test]
async fn a_nix_that_cannot_be_run_is_an_error_on_the_node() {
    let (jobs, incoming) = mpsc::unbounded_channel();
    let params = Params {
        program: "/nonexistent/nix".into(),
        git: "git".into(),
        timeout: PATIENT,
        max_memory_mib: 256,
    };
    let task = tokio::spawn(session(params, incoming, CancellationToken::new()));
    let (reply, answer) = oneshot::channel();
    jobs.send(Job {
        flake: "github:o/r".to_owned(),
        machine: "luna".to_owned(),
        class: MachineClass::Nixos,
        path: Vec::new(),
        reveal: true,
        what: What::Node,
        at: None,
        cancel: CancellationToken::new(),
        reply,
    })
    .unwrap();
    let answer = answer.await.unwrap().unwrap();
    assert!(why(&answer).contains("cannot start nix repl"), "{answer:?}");
    drop(jobs);
    task.await.unwrap();
}

#[tokio::test]
async fn a_panel_is_answered_field_by_field() {
    let Some(f) = fake(PATIENT) else { return };
    let shown = f.shown("normal", true).await;
    for want in [
        "priority: plain (100)",
        "default: \"d\"",
        "  /f/a.nix\n    \"HUNT\"\noverridden:\n  /f/b.nix  (mkDefault (1000))\n    \"low\"",
        "/f/o.nix:3",
        "About it.",
    ] {
        assert!(shown.contains(want), "{want:?} in:\n{shown}");
    }
    let thrown = f.shown("one_throws", true).await;
    assert!(
        thrown.contains("description:\n  error: boom \"…"),
        "{thrown}"
    );
    assert!(!thrown.contains("HUNTER"), "{thrown}");
    assert!(thrown.contains("\"low\""), "the others stay: {thrown}");
    let kept = f.shown("password", false).await;
    assert!(!kept.contains("HUNT") && !kept.contains("low"), "{kept}");
    assert!(kept.contains("hidden (v shows it)"), "{kept}");
    let lines = f.read("lines");
    let asked_for_values = lines
        .split("__auspex_o = ")
        .last()
        .is_some_and(|after| after.contains("__auspex_pack"));
    assert!(!asked_for_values, "a secret's values are not asked for");
    assert_eq!(f.pids(1).len(), 1);
    f.end().await;
}

#[tokio::test]
async fn a_secret_entry_keeps_its_values_unasked() {
    const VALUES: &str = "__auspex_pack (map (d: d.value) __auspex_e)";
    let Some(f) = fake(PATIENT) else { return };
    for (reveal, asked) in [(false, false), (true, true)] {
        let (_cancel, answer) = f.panel_at(&["a", "password"], reveal);
        let answer = tokio::time::timeout(PATIENT, answer).await;
        assert!(answer.unwrap().unwrap().is_ok());
        assert_eq!(f.read("lines").contains(VALUES), asked);
    }
    f.end().await;
}

#[tokio::test]
async fn a_field_that_kills_the_repl_keeps_the_others() {
    let Some(f) = fake(PATIENT) else { return };
    let shown = f.shown("field_crashes", true).await;
    for want in [
        "priority: plain (100)",
        "stack overflow",
        "overridden: not known",
    ] {
        assert!(shown.contains(want), "{want:?} in:\n{shown}");
    }
    assert_eq!(f.ask("normal").await.node, seven());
    assert_eq!(f.pids(2).len(), 2, "a new repl");
    f.end().await;
}

/// Whatever the time limit allows before the hang: only that it ends and leaves nothing.
#[tokio::test]
async fn a_hanging_field_ends_the_repl() {
    let Some(f) = fake(Duration::from_secs(5)) else {
        return;
    };
    let (_cancel, answer) = f.panel("field_hangs", true);
    let answer = answer.await.unwrap().unwrap();
    assert!(format!("{answer:?}").starts_with("Answer("), "{answer:?}");
    let pids = f.pids(1);
    assert_eq!(still_alive_within(&pids, PATIENT), [0i32; 0]);
    assert_eq!(f.ask("normal").await.node, seven());
    f.end().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_cancelled_panel_leaves_no_child() {
    let Some(f) = fake(PATIENT) else { return };
    let (cancel, answer) = f.panel("field_hangs", true);
    let pids = f.pids(2);
    cancel.cancel();
    assert_eq!(answer.await.unwrap(), Err(Cancelled));
    assert_eq!(still_alive_within(&pids, PATIENT), [0i32; 0]);
    f.end().await;
}

impl Fake {
    /// Asks one question about files.
    fn files(
        &self,
        what: What,
        path: &[&str],
        reveal: bool,
    ) -> (
        CancellationToken,
        oneshot::Receiver<Result<Answer, Cancelled>>,
    ) {
        let cancel = CancellationToken::new();
        let (reply, answer) = oneshot::channel();
        self.jobs
            .send(Job {
                flake: "github:o/r".to_owned(),
                machine: "luna".to_owned(),
                class: MachineClass::Nixos,
                path: path
                    .iter()
                    .map(|n| Segment::Attr((*n).to_owned()))
                    .collect(),
                reveal,
                what,
                at: None,
                cancel: cancel.clone(),
                reply,
            })
            .unwrap();
        (cancel, answer)
    }

    async fn asked(&self, what: What, path: &[&str], reveal: bool) -> Result<Value, String> {
        let (_cancel, answer) = self.files(what, path, reveal);
        tokio::time::timeout(PATIENT, answer)
            .await
            .unwrap()
            .unwrap()
            .unwrap()
            .node
    }
}

#[tokio::test]
async fn files_their_rows_and_a_mark_are_answered() {
    let Some(f) = fake(PATIENT) else { return };
    let Ok(Value::Files(list)) = f.asked(What::Files, &[], true).await else {
        panic!("no list");
    };
    assert_eq!((list.modules.len(), list.nixpkgs.as_str()), (1, "/np"));
    let ok = What::FileRows("/f/ok.nix".to_owned());
    let Ok(Value::FileRows(rows)) = f.asked(ok, &[], true).await else {
        panic!("no rows");
    };
    assert_eq!(rows.rows.len(), 2);
    assert_eq!(rows.rows[1].found, Found::Broken(None));
    let mark = What::FileRow("/f/a.nix".to_owned());
    let Ok(Value::Marked(marked)) = f.asked(mark.clone(), &["a"], true).await else {
        panic!("no mark");
    };
    assert_eq!(marked.high, Some(100));
    let why = f.asked(mark.clone(), &["b"], true).await.unwrap_err();
    assert_eq!(why, "error: cannot coerce a set to a string: …");
    // A secret-looking row: none of what nix said.
    let why = f.asked(mark, &["password"], false).await.unwrap_err();
    assert_eq!(why, auspex_domain::inspect::HIDDEN_ERROR);
    f.end().await;
}

#[tokio::test]
async fn a_walk_that_fails_is_done_name_by_name() {
    let Some(f) = fake(PATIENT) else { return };
    let split = What::FileRows("/f/split.nix".to_owned());
    let Ok(Value::FileRows(rows)) = f.asked(split, &[], true).await else {
        panic!("no rows");
    };
    assert!(rows.declares);
    let said: Vec<(String, Option<String>)> = rows
        .rows
        .iter()
        .map(|r| {
            let why = match &r.found {
                Found::Broken(why) => why.clone(),
                _ => None,
            };
            (r.path.join("."), why)
        })
        .collect();
    let cleaned = "error: cannot coerce a set to a string: …".to_owned();
    let hidden = auspex_domain::inspect::HIDDEN_ERROR.to_owned();
    assert_eq!(
        said,
        [
            ("good.x".to_owned(), None),
            ("password".to_owned(), Some(hidden)),
            ("wrong".to_owned(), Some(cleaned)),
        ]
    );
    f.end().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_walk_that_hangs_is_huge_or_cancelled_leaves_no_child() {
    let Some(f) = fake(PATIENT) else { return };
    let huge = What::FileRows("/f/huge.nix".to_owned());
    let why = f.asked(huge, &[], true).await.unwrap_err();
    assert!(why.contains("larger than"), "{why}");
    let (cancel, answer) = f.files(What::FileRows("/f/hang.nix".to_owned()), &[], true);
    let pids = f.pids(3);
    cancel.cancel();
    assert_eq!(answer.await.unwrap(), Err(Cancelled));
    assert_eq!(still_alive_within(&pids, PATIENT), [0i32; 0]);
    f.end().await;
}

impl Fake {
    fn compare(
        &self,
        name: &str,
        reveal: bool,
    ) -> (
        CancellationToken,
        oneshot::Receiver<Result<Answer, Cancelled>>,
    ) {
        let cancel = CancellationToken::new();
        let (reply, answer) = oneshot::channel();
        self.jobs
            .send(Job {
                flake: "github:o/r".to_owned(),
                machine: "luna".to_owned(),
                class: MachineClass::Nixos,
                path: vec![Segment::Attr(name.to_owned())],
                reveal,
                what: What::Compare,
                at: None,
                cancel: cancel.clone(),
                reply,
            })
            .unwrap();
        (cancel, answer)
    }

    async fn compared(&self, name: &str, reveal: bool) -> Result<Value, String> {
        let (_cancel, answer) = self.compare(name, reveal);
        tokio::time::timeout(PATIENT, answer)
            .await
            .unwrap()
            .unwrap()
            .unwrap()
            .node
    }
}

#[expect(clippy::unnecessary_wraps, reason = "compared with a node")]
fn compared(found: Compared) -> Result<Value, String> {
    Ok(Value::Compared(Box::new(found)))
}

#[tokio::test]
async fn a_comparison_runs_nix_with_no_network_and_no_builds() {
    let Some(f) = fake(PATIENT) else { return };
    let text = |text: &str, secret| {
        compared(Compared::Value {
            text: text.to_owned(),
            rootless: None,
            secret,
        })
    };
    assert_eq!(f.compared("one", false).await, text("1", false));
    assert_eq!(f.compared("unset", false).await, compared(Compared::NotSet));
    // nix's words alone are not enough: the option says it is defined.
    let why = f.compared("inner", false).await.unwrap_err();
    assert!(why.contains("no value defined"), "{why}");
    assert_eq!(
        f.compared("big", false).await,
        Err("it is too large to compare".to_owned())
    );
    assert_eq!(f.compared("keys", false).await, compared(Compared::Hidden));
    let lines = f.read("lines");
    assert!(!lines.contains("__auspex_value [ \"keys\" ]"), "{lines}");
    assert_eq!(
        f.compared("keys", true).await,
        text(r#"{"s":[["password","HUNTER"]]}"#, true)
    );
    assert_eq!(
        f.compared("fun", false).await,
        Err("it holds a function".to_owned())
    );
    assert_eq!(
        f.compared("deep", false).await,
        Err(auspex_domain::inspect::HIDDEN_ERROR.to_owned())
    );
    assert_eq!(
        f.compared("builds", false).await,
        Err("it needs a build, and auspex does not build".to_owned())
    );
    assert_eq!(
        f.compared("fetches", false).await,
        Err("it needs a download, and auspex does not fetch".to_owned())
    );
    let argv = f.read("argv");
    for flag in [
        "--offline",
        "--max-jobs 0",
        "--builders",
        "--download-attempts 1",
    ] {
        assert!(argv.contains(flag), "{argv}");
    }
    assert_eq!(f.read("env"), "http://127.0.0.1:1 file\n");
    f.end().await;
}

#[tokio::test]
async fn the_trees_repl_is_not_cut_off_from_the_network() {
    let Some(f) = fake(PATIENT) else { return };
    f.ask("normal").await;
    let argv = f.read("argv");
    assert!(!argv.contains("--offline"), "{argv}");
    f.end().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_comparison_that_hangs_or_is_cancelled_leaves_no_child() {
    let Some(f) = fake(Duration::from_secs(2)) else {
        return;
    };
    let why = f.compared("slow", false).await.unwrap_err();
    assert!(why.contains("timed out"), "{why}");
    assert_eq!(still_alive_within(&f.pids(2), PATIENT), [0i32; 0]);
    f.end().await;

    let Some(f) = fake(PATIENT) else { return };
    let (cancel, answer) = f.compare("slow", false);
    let pids = f.pids(2);
    cancel.cancel();
    assert_eq!(answer.await.unwrap(), Err(Cancelled));
    assert_eq!(still_alive_within(&pids, PATIENT), [0i32; 0]);
    f.end().await;
}

/// A local git repository with one commit, and that commit.
fn repo() -> (tempfile::TempDir, String) {
    let dir = tempdir();
    let git = |args: &[&str]| {
        let out = std::process::Command::new("git")
            .current_dir(dir.path())
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .args(["-c", "user.name=auspex", "-c", "user.email=auspex@invalid"])
            .args(args)
            .output()
            .unwrap();
        assert!(out.status.success(), "{args:?}");
        String::from_utf8(out.stdout).unwrap().trim().to_owned()
    };
    git(&["init", "-q"]);
    std::fs::write(dir.path().join("flake.nix"), "{ }").unwrap();
    git(&["add", "."]);
    git(&["commit", "-qm", "f"]);
    let head = git(&["rev-parse", "HEAD"]);
    (dir, head)
}

impl Fake {
    async fn at(&self, flake: &str, what: What, commit: Option<&str>, path: &str) -> Answer {
        let (reply, answer) = oneshot::channel();
        self.jobs
            .send(Job {
                flake: flake.to_owned(),
                machine: "luna".to_owned(),
                class: MachineClass::Nixos,
                path: vec![Segment::Attr(path.to_owned())],
                reveal: false,
                what,
                at: commit.map(|c| DeployedCommit::parse(c).expect("a commit")),
                cancel: CancellationToken::new(),
                reply,
            })
            .unwrap();
        tokio::time::timeout(PATIENT, answer)
            .await
            .unwrap()
            .unwrap()
            .unwrap()
    }
}

#[tokio::test]
async fn the_deployed_side_is_the_flake_at_the_commit_and_offline() {
    if tools(&["git"]).is_none() {
        return;
    }
    let Some(f) = fake(PATIENT) else { return };
    let (repo, head) = repo();
    let flake = repo.path().to_str().unwrap();

    // Every refusal comes before nix is started, also for a path that looks secret.
    let zeros = "0".repeat(40);
    let dirty = format!("{head}-dirty");
    for (flake, commit, words) in [
        (
            flake,
            zeros.as_str(),
            "the deployed commit 00000000 is not in the local fleet checkout",
        ),
        (
            flake,
            dirty.as_str(),
            "it was deployed from a tree with uncommitted changes",
        ),
        (
            "github:o/r",
            head.as_str(),
            "the fleet is not a local git repository, so the deployed commit cannot be read",
        ),
    ] {
        for what in [What::Source, What::Compare] {
            let answer = f.at(flake, what, Some(commit), "password").await;
            let why = answer.node.unwrap_err();
            // (A comparison of a secret path says nothing of why.)
            assert!(
                why == words || why == auspex_domain::inspect::HIDDEN_ERROR,
                "{why}"
            );
        }
        let why = f
            .at(flake, What::Source, Some(commit), "password")
            .await
            .node;
        assert_eq!(why, Err(words.to_owned()));
    }
    assert!(!f.dir.path().join("pids").exists(), "nix was started");

    // The first look loads the checkout itself and says which state it is in.
    let look = f.at(flake, What::Source, Some(&head), "one").await;
    assert_eq!(look.node, compared(Compared::Looked));
    assert_eq!(
        look.loaded.unwrap().fingerprint.as_deref(),
        Some("full \"abcdef\"")
    );
    assert!(!f.read("lines").contains("rev="), "{}", f.read("lines"));

    let side = f.at(flake, What::Compare, Some(&head), "one").await;
    assert!(side.node.is_ok(), "{side:?}");
    let lines = f.read("lines");
    // Not a shallow checkout, so not read as one.
    assert!(lines.contains(&format!("?rev={head}\"")), "{lines}");
    let argv = f.read("argv");
    assert!(
        argv.lines()
            .any(|l| l.contains("flake metadata") && l.contains("--no-update-lock-file")),
        "{argv}"
    );
    // Any other failure of that question is said in nix's words, and nothing is compared.
    // It runs under the comparison's rules.
    let asked = argv.lines().find(|l| l.contains("flake metadata")).unwrap();
    assert!(
        asked.contains("--offline --download-attempts 1 --max-jobs 0 --builders  "),
        "{asked}"
    );
    for (metadata, words) in [
        ("echo 'error: boom' >&2; exit 1", "error: boom"),
        (
            "echo \"warning: not writing lock file of flake 'x' because it has an unlocked input \
             ('y')\" >&2",
            "the deployed commit does not lock all its inputs",
        ),
    ] {
        std::fs::write(f.dir.path().join("metadata"), metadata).unwrap();
        let look = f.at(flake, What::Source, Some(&head), "one").await;
        assert_eq!(look.node, Err(words.to_owned()));
    }
    assert!(
        f.read("env")
            .lines()
            .all(|l| l == "http://127.0.0.1:1 file"),
        "{}",
        f.read("env")
    );
    f.end().await;
}

/// A lock question that gets no answer is not one that said yes.
#[tokio::test]
async fn a_lock_question_that_times_out_refuses() {
    if tools(&["git"]).is_none() {
        return;
    }
    let Some(f) = fake(common::scaled(Duration::from_secs(3))) else {
        return;
    };
    let (repo, head) = repo();
    let sleep = common::find_on_path("sleep").unwrap();
    let metadata = format!("exec '{}' 150", sleep.display());
    std::fs::write(f.dir.path().join("metadata"), metadata).unwrap();
    let flake = repo.path().to_str().unwrap();
    let look = f.at(flake, What::Source, Some(&head), "one").await;
    assert_eq!(
        look.node,
        Err("asking what the deployed commit locks timed out".to_owned())
    );
}
