//! The config inspector's evaluator against a fake `nix` that plays a repl: answers, errors, a
//! hang, a crash, a huge answer, output that looks like the framing, and the child's end.

#![cfg(unix)]

mod common;

use std::fs;
use std::path::Path;
use std::time::Duration;

use auspex_domain::fleet::MachineClass;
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
echo 'Nix fake' >&2
while IFS= read -r line; do
  printf '%s\n' "$line" >> '@dir@/lines'
  case "$line" in
    'builtins.trace "'*)
      m=${line#'builtins.trace "'}; m=${m%%'"'*}
      printf 'trace: %s\n' "$m" >&2
      printf '\033[35;1m"%s"\033[0m\n' "$m" ;;
    '__auspex_'*' = '*) ;;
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
                cancel: cancel.clone(),
                reply,
            })
            .unwrap();
        (cancel, answer)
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
        lines.contains("__auspex_c = __auspex_f.nixosConfigurations.\"luna\".config"),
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
    let unescaped = lines
        .match_indices("${")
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
        cancel: CancellationToken::new(),
        reply,
    })
    .unwrap();
    let answer = answer.await.unwrap().unwrap();
    assert!(why(&answer).contains("cannot start nix repl"), "{answer:?}");
    drop(jobs);
    task.await.unwrap();
}
