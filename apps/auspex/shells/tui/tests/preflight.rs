//! What the operator sees and presses between `u` and the confirmation, and what the shell
//! runs for it.
//!
//! Two halves. The dialog: driven through the keymap against the scripted demo with time
//! paused (refusals first, then warnings, then the question; the typed name for the demo's
//! public machine; snapshots at 40 and 120 columns). The adapters: the real [`Backend`]'s
//! checks against a fake `git` and a fake `nix`, pinning what is run and what is answered.
//!
//! Nothing here runs a real `clan`, `nix` or ssh, or touches a real fleet.

mod common;

use std::fs;
use std::time::Duration;

use auspex_core::effects::{PreflightRequest, RequestId};
use auspex_core::{
    ActionStatus, ConfirmKind, ConfirmView, Mode, PreflightAnswer, TypedView, ViewModel,
};
use auspex_domain::observe::StorePath;
use auspex_domain::preflight::{Edits, TreeState, Upstream};
use auspex_effects::CancellationToken;
use auspex_tui::backend::{Backend, Real};
use auspex_tui::demo::{Demo, PUBLIC_MACHINE};
use auspex_tui::keymap::{Key, Keymap};
use auspex_tui::ui::Ui;
use common::{
    Tools, expect_file, press, render, render_with, settled_demo, settled_demo_with, tempdir,
    tools, type_keys, type_keys_seen, until_asked, until_checked,
};
use crossterm::event::KeyCode;

/// After the confirmation the shell reads the freeze state before the core asks for the update
/// to run: wait (time is paused, so this is instant) until it has.
async fn until_action_starts(shell: &std::sync::Arc<auspex_tui::shell::Shell>) {
    while shell.view().action.is_none() {
        shell.changed().await;
    }
}

fn dirty_and_unpushed() -> PreflightAnswer {
    PreflightAnswer {
        tree: Ok(TreeState {
            changed_files: 2,
            upstream: Upstream::Tracking {
                name: "origin/main".to_owned(),
                ahead: 1,
                behind: 0,
            },
            head: Some(HEAD.to_owned()),
            edits: Edits::Digest(DIGEST.to_owned()),
        }),
        closure: Ok(vec![(StorePath::new(GLIBC).unwrap(), 2_469_606_195)]),
        present: None,
    }
}

fn act_on(shell: &std::sync::Arc<auspex_tui::shell::Shell>, ui: &mut Ui, km: &Keymap) {
    type_keys_seen(shell, ui, km, "Ay");
    assert_eq!(shell.view().mode, Mode::Act);
}

// ---------------------------------------------------------------------------------------
// The dialog
// ---------------------------------------------------------------------------------------

#[tokio::test(start_paused = true)]
async fn while_the_checks_run_the_dialog_says_so_and_any_key_cancels_them() {
    let shell = settled_demo().await;
    let mut ui = Ui::default();
    let km = Keymap::defaults();
    act_on(&shell, &mut ui, &km);
    type_keys_seen(&shell, &mut ui, &km, "/luna\nu");
    let confirm = shell.view().confirm.expect("a dialog");
    assert_eq!(confirm.kind, ConfirmKind::Checking);
    let frame = render(&shell.view(), &mut ui, &km, &shell.log.lines(), 120, 30);
    assert!(
        frame.contains("checking luna before the update") && frame.contains("any key cancels"),
        "{frame}"
    );
    expect_file("snapshots", "preflight_checking_120.txt", &frame);
    // `y` is not a yes to a question nobody has seen.
    type_keys(&shell, &mut ui, &km, "y");
    until_asked(&shell, &mut ui, &km).await;
    assert!(shell.view().confirm.is_none(), "cancelled");
    assert!(shell.view().action.is_none(), "nothing ran");
    // The demo's late answer for the cancelled check opens nothing.
    for _ in 0..5 {
        tokio::time::sleep(Duration::from_millis(500)).await;
    }
    assert!(shell.view().confirm.is_none());
}

#[tokio::test(start_paused = true)]
async fn refusals_come_first_then_warnings_then_the_question_and_nothing_proceeds() {
    // europa and io are the demo's two lab names that answer with one address: refused. The
    // shell also reports a dirty, unpushed tree: two warnings, shown with the refusal.
    let shell = settled_demo_with(Demo {
        preflight_answer: Some(dirty_and_unpushed()),
        ..Demo::default()
    })
    .await;
    let mut ui = Ui::default();
    let km = Keymap::defaults();
    act_on(&shell, &mut ui, &km);
    type_keys_seen(&shell, &mut ui, &km, "/europa\nu");
    until_checked(&shell).await;
    // The dialog is open and has not been drawn: a key is discarded, not an answer to it.
    type_keys(&shell, &mut ui, &km, "y");
    assert!(
        shell.view().confirm.is_some(),
        "a key before the frame is not an answer"
    );
    common::frame(&shell, &mut ui, &km);
    common::elapse(auspex_tui::ui::QUESTION_DWELL);
    let confirm = shell.view().confirm.expect("a dialog");
    assert_eq!(confirm.kind, ConfirmKind::Refused);
    assert_eq!(confirm.refusals.len(), 1, "{:?}", confirm.refusals);
    assert!(
        confirm.refusals[0].contains("192.168.1.30")
            && confirm.refusals[0].contains("io and vulcan also resolve to"),
        "{:?}",
        confirm.refusals
    );
    assert_eq!(confirm.warnings.len(), 2, "{:?}", confirm.warnings);

    let wide = render(&shell.view(), &mut ui, &km, &shell.log.lines(), 120, 30);
    let at = |needle: &str| {
        wide.find(needle)
            .unwrap_or_else(|| panic!("{needle:?} is not on screen:\n{wide}"))
    };
    assert!(
        at("refused:") < at("warning:") && at("warning:") < at("will not be updated"),
        "refusals, then warnings, then the question:\n{wide}"
    );
    assert!(wide.contains("any key closes"), "{wide}");
    assert!(!wide.contains("y confirms"), "no way to proceed:\n{wide}");
    expect_file("snapshots", "preflight_refused_120.txt", &wide);
    let narrow = render(&shell.view(), &mut ui, &km, &shell.log.lines(), 40, 30);
    assert!(
        narrow.contains("refused") && narrow.contains("warning") && narrow.contains("any key"),
        "{narrow}"
    );
    expect_file("snapshots", "preflight_refused_40.txt", &narrow);

    // `y` closes it and nothing runs.
    // It has been on screen for the dwell: `y` closes it.
    type_keys(&shell, &mut ui, &km, "y");
    type_keys(&shell, &mut ui, &km, "y");
    assert!(shell.view().confirm.is_none());
    assert!(shell.view().action.is_none());
}

#[tokio::test(start_paused = true)]
async fn warnings_alone_are_shown_with_the_question_and_y_still_confirms() {
    let shell = settled_demo_with(Demo {
        preflight_answer: Some(dirty_and_unpushed()),
        ..Demo::default()
    })
    .await;
    let mut ui = Ui::default();
    let km = Keymap::defaults();
    act_on(&shell, &mut ui, &km);
    type_keys_seen(&shell, &mut ui, &km, "/luna\nu");
    until_asked(&shell, &mut ui, &km).await;
    let confirm = shell.view().confirm.expect("a dialog");
    assert_eq!(confirm.kind, ConfirmKind::Update);
    assert_eq!(confirm.refusals, Vec::<String>::new());
    assert_eq!(confirm.warnings.len(), 2);
    let frame = render(&shell.view(), &mut ui, &km, &shell.log.lines(), 120, 30);
    assert!(
        frame.contains("warning: the fleet repository has uncommitted changes to 2 tracked")
            && frame.contains("y confirms"),
        "{frame}"
    );
    expect_file("snapshots", "preflight_warnings_120.txt", &frame);
    type_keys(&shell, &mut ui, &km, "y");
    until_action_starts(&shell).await;
    assert!(shell.view().action.is_some(), "a warning does not stop it");
}

#[tokio::test(start_paused = true)]
async fn the_public_machine_asks_for_its_name_and_only_the_name_runs_the_update() {
    let shell = settled_demo().await;
    let mut ui = Ui::default();
    let km = Keymap::defaults();
    act_on(&shell, &mut ui, &km);
    type_keys_seen(&shell, &mut ui, &km, &format!("/{PUBLIC_MACHINE}\nu"));
    until_asked(&shell, &mut ui, &km).await;
    let confirm = shell.view().confirm.expect("a dialog");
    assert_eq!(confirm.kind, ConfirmKind::UpdateTyped);

    // `y`, then Enter: the text is "y", which is not the name.
    type_keys(&shell, &mut ui, &km, "y\n");
    assert!(shell.view().action.is_none());
    let frame = render(&shell.view(), &mut ui, &km, &shell.log.lines(), 120, 30);
    assert!(
        frame.contains(&format!("that is not {PUBLIC_MACHINE}")),
        "{frame}"
    );
    expect_file("snapshots", "preflight_typed_mismatch_120.txt", &frame);

    // Backspace deletes it (a key, not a character), and a prefix is still not the name.
    press(&shell, &mut ui, &km, Key::plain(KeyCode::Backspace));
    assert_eq!(shell.view().confirm.unwrap().typed.unwrap().text, "");
    let name_minus_one = &PUBLIC_MACHINE[..PUBLIC_MACHINE.len() - 1];
    type_keys(&shell, &mut ui, &km, name_minus_one);
    type_keys(&shell, &mut ui, &km, "\n");
    assert!(shell.view().action.is_none(), "a prefix is not the name");
    let frame = render(&shell.view(), &mut ui, &km, &shell.log.lines(), 40, 24);
    expect_file("snapshots", "preflight_typed_mismatch_40.txt", &frame);
    // The last letter, then Enter.
    type_keys(
        &shell,
        &mut ui,
        &km,
        &PUBLIC_MACHINE[PUBLIC_MACHINE.len() - 1..],
    );
    let typing = render(&shell.view(), &mut ui, &km, &shell.log.lines(), 120, 30);
    assert!(typing.contains(&format!("> {PUBLIC_MACHINE}")), "{typing}");
    expect_file("snapshots", "preflight_typed_120.txt", &typing);
    type_keys(&shell, &mut ui, &km, "\n");
    until_action_starts(&shell).await;
    let action = shell.view().action.expect("the update runs");
    assert_eq!(action.machine, PUBLIC_MACHINE);
    assert!(matches!(
        action.status,
        ActionStatus::Running | ActionStatus::Ended(_)
    ));
}

// ---------------------------------------------------------------------------------------
// What the real backend runs
// ---------------------------------------------------------------------------------------

const SYSTEM: &str = "/nix/store/2123456789abcdfghijklmnpqrsvwxyz-nixos-system-terra-25.11";
const GLIBC: &str = "/nix/store/0123456789abcdfghijklmnpqrsvwxyz-glibc-2.40-66";

/// The commit the fake git says `HEAD` is, and a digest for tests that need one.
const HEAD: &str = "1a2b3c4d5e6f708192a3b4c5d6e7f8091a2b3c4d";
const DIGEST: &str = "9f8e7d6c5b4a39281706f5e4d3c2b1a09f8e7d6c5b4a39281706f5e4d3c2b1a0";

fn request(flake: &str) -> PreflightRequest {
    PreflightRequest {
        target: None,
        id: RequestId(1),
        machine: "luna".to_owned(),
        flake: flake.to_owned(),
        store_path: StorePath::new(SYSTEM).unwrap(),
        timeout_seconds: 20,
    }
}

fn backend(
    t: &Tools,
    dir: &std::path::Path,
    git_body: &str,
    nix_body: &str,
    cache: Option<&str>,
) -> Backend {
    let git = t.script(
        dir,
        "git",
        // `rev-parse` is answered before anything is recorded, so the record is still of the
        // status: `HEAD`'s id, and a failure for the one question the fingerprint of a dirty tree
        // asks (the fake has no repository).
        &format!(
            "case \" $* \" in *\" rev-parse --verify \"*) printf '{HEAD}\\n'; exit 0;; \
             *\" rev-parse \"*) exit 1;; esac\n\
             printf '%s\\n' \"$@\" > '@dir@/git-argv'\npwd > '@dir@/git-cwd'\n{git_body}"
        ),
    );
    let nix = t.script(
        dir,
        "nix",
        &format!("printf '%s\\n' \"$@\" >> '@dir@/nix-argv'\n{nix_body}"),
    );
    Backend::Real(Box::new(
        Real::for_actions(nix.into_os_string(), None)
            .with_git_and_cache(git.into_os_string(), cache.map(str::to_owned)),
    ))
}

#[tokio::test]
async fn the_real_backend_answers_both_checks_from_git_and_nix_and_runs_exactly_these() {
    let Some(t) = tools(&["cat"]) else { return };
    let dir = tempdir();
    let fleet = tempdir();
    let b = backend(
        &t,
        dir.path(),
        "printf '## main...origin/main [ahead 3]\\0 M flake.nix\\0'",
        &format!("printf '%s\\t%s\\n' '{GLIBC}' 1000 '{SYSTEM}' 2000"),
        None,
    );
    let mut answer = b
        .preflight(
            &request(fleet.path().to_str().unwrap()),
            &CancellationToken::new(),
        )
        .await
        .unwrap();
    // The fake has no repository to fingerprint: the reason is git's own text.
    if let Ok(t) = &mut answer.tree
        && matches!(t.edits, Edits::Unavailable(_))
    {
        t.edits = Edits::Unavailable(String::new());
    }
    assert_eq!(
        answer,
        PreflightAnswer {
            tree: Ok(TreeState {
                changed_files: 1,
                upstream: Upstream::Tracking {
                    name: "origin/main".to_owned(),
                    ahead: 3,
                    behind: 0,
                },
                head: Some(HEAD.to_owned()),
                edits: Edits::Unavailable(String::new()),
            }),
            closure: Ok(vec![
                (StorePath::new(GLIBC).unwrap(), 1000),
                (StorePath::new(SYSTEM).unwrap(), 2000)
            ]),
            present: None,
        }
    );
    // git: one status, in the fleet directory.
    let argv = fs::read_to_string(dir.path().join("git-argv")).unwrap();
    assert!(
        argv.starts_with("-c\ncore.fsmonitor=false\n--no-optional-locks\n")
            && argv.contains("\nstatus\n--porcelain=v1\n-b\n-z\n"),
        "{argv}"
    );
    assert_eq!(
        fs::read_to_string(dir.path().join("git-cwd"))
            .unwrap()
            .trim()
            .to_owned(),
        fleet.path().canonicalize().unwrap().to_str().unwrap()
    );
    // nix: the local size query, and nothing else (the answer was there).
    assert_eq!(
        fs::read_to_string(dir.path().join("nix-argv")).unwrap(),
        format!("path-info\n--recursive\n--size\n--\n{SYSTEM}\n")
    );
}

#[tokio::test]
async fn a_failing_check_is_one_line_in_its_own_half_of_the_answer_and_never_the_other() {
    let Some(t) = tools(&["cat"]) else { return };
    let dir = tempdir();
    let fleet = tempdir();
    // git fails; nix has the closure in the cache only.
    let b = backend(
        &t,
        dir.path(),
        "printf 'fatal: not a git repository\\n' >&2\nexit 128",
        &format!("case \"$*\" in *--store*) printf '%s\\t%s\\n' '{SYSTEM}' 5;; *) exit 1;; esac"),
        Some("https://cache.example"),
    );
    let answer = b
        .preflight(
            &request(fleet.path().to_str().unwrap()),
            &CancellationToken::new(),
        )
        .await
        .unwrap();
    let why = answer.tree.unwrap_err();
    assert!(why.contains("not a git repository"), "{why}");
    assert_eq!(
        answer.closure,
        Ok(vec![(StorePath::new(SYSTEM).unwrap(), 5)])
    );
    let argv = fs::read_to_string(dir.path().join("nix-argv")).unwrap();
    assert!(
        argv.contains("--store\nhttps://cache.example/\n--\n"),
        "the cache is asked when the local store does not have it:\n{argv}"
    );

    // A fleet that is not a local directory: no git is run, and that is said.
    let dir = tempdir();
    let b = backend(&t, dir.path(), "printf '## main\\0'", "exit 1", None);
    let answer = b
        .preflight(&request("github:example/fleet"), &CancellationToken::new())
        .await
        .unwrap();
    assert!(
        answer.tree.unwrap_err().contains("not a local directory"),
        "no working tree to check"
    );
    assert!(!dir.path().join("git-argv").exists());
    assert!(
        answer
            .closure
            .unwrap_err()
            .contains("no binary cache is configured")
    );
}

#[tokio::test]
async fn a_cancelled_check_answers_nothing() {
    let Some(t) = tools(&["cat", "sleep"]) else {
        return;
    };
    let dir = tempdir();
    let fleet = tempdir();
    let b = backend(&t, dir.path(), "@sleep@ 30", "@sleep@ 30", None);
    let cancel = CancellationToken::new();
    let canceller = {
        let cancel = cancel.clone();
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(300)).await;
            cancel.cancel();
        })
    };
    let started = std::time::Instant::now();
    let answer = b
        .preflight(&request(fleet.path().to_str().unwrap()), &cancel)
        .await;
    canceller.await.unwrap();
    assert!(answer.is_err(), "cancelled, not answered");
    assert!(started.elapsed() < Duration::from_secs(10));
}

/// A paste is a no to a drawn question, and the machine's name pasted into a typed
/// confirmation is not typing it: it cancels (the typed name is a deliberate act, and
/// bracketed paste is how the terminal says "this was not typed").
#[tokio::test(start_paused = true)]
async fn a_paste_answers_the_checks_dialogs_no_and_never_yes() {
    let shell = settled_demo().await;
    let mut ui = Ui::default();
    let km = Keymap::defaults();
    act_on(&shell, &mut ui, &km);
    // The typed confirmation: pasting the exact name, newline and all, deploys nothing.
    type_keys_seen(&shell, &mut ui, &km, &format!("/{PUBLIC_MACHINE}\nu"));
    until_asked(&shell, &mut ui, &km).await;
    assert_eq!(
        shell.view().confirm.map(|c| c.kind),
        Some(ConfirmKind::UpdateTyped)
    );
    common::paste(&shell, &mut ui, &km, &format!("{PUBLIC_MACHINE}\n"));
    assert!(shell.view().action.is_none());
    assert!(shell.view().confirm.is_none(), "answered no");
    // A warning dialog: a pasted `y` is a no.
    type_keys_seen(&shell, &mut ui, &km, "/luna\nu");
    until_asked(&shell, &mut ui, &km).await;
    common::paste(&shell, &mut ui, &km, "y");
    assert!(shell.view().action.is_none());
    assert!(shell.view().confirm.is_none());
}

// ---------------------------------------------------------------------------------------
// Fix round 1 (review 7): a box that does not fit keeps the question, the input and the hint
// ---------------------------------------------------------------------------------------

/// The demo's settled view with its open question replaced by `confirm`: what the drawing does
/// with a dialog of any size, without building the fleet that would produce it.
fn view_asking(
    shell: &std::sync::Arc<auspex_tui::shell::Shell>,
    confirm: ConfirmView,
) -> ViewModel {
    let mut view = shell.view();
    view.confirm = Some(confirm);
    view
}

fn sentences(what: &str, n: usize) -> Vec<String> {
    (1..=n)
        .map(|i| format!("{what} number {i} says something that is long enough to wrap onto lines"))
        .collect()
}

fn question(kind: ConfirmKind, typed: bool) -> ConfirmView {
    ConfirmView {
        kind,
        question: if typed {
            "update cypramundi to g1j4m7qa nixos-system-cypramundi-25.11? it is marked public: \
             type cypramundi, then Enter. Esc cancels"
                .to_owned()
        } else {
            "update luna to g1j4m7qa nixos-system-luna-25.11? y/N".to_owned()
        },
        serial: 1,
        refusals: Vec::new(),
        warnings: Vec::new(),
        access: Vec::new(),
        lines: Vec::new(),
        typed: typed.then(|| TypedView {
            expected: "cypramundi".to_owned(),
            text: "cypra".to_owned(),
            mismatch: true,
        }),
    }
}

async fn drawn(view: &ViewModel, w: u16, h: u16) -> (String, bool) {
    let shell = settled_demo().await;
    let mut ui = Ui::default();
    let km = Keymap::defaults();
    let frame = render_with(view, &mut ui, &km, &[], shell.output(), w, h);
    (frame, ui.confirm_seen.is_some())
}

#[tokio::test(start_paused = true)]
async fn a_typed_dialog_that_does_not_fit_keeps_the_input_line_and_the_hint() {
    // The reviewer's case (a public machine, three warnings) in a pane too short for them all.
    let shell = settled_demo().await;
    let mut confirm = question(ConfirmKind::UpdateTyped, true);
    confirm.warnings = sentences("warning", 3);
    let (frame, whole) = drawn(&view_asking(&shell, confirm), 40, 20).await;
    assert!(
        whole,
        "the question fitted, so it counts as drawn:\n{frame}"
    );
    assert!(
        frame.contains("> cypra"),
        "the typed name is shown:\n{frame}"
    );
    assert!(frame.contains("that is not cypramundi"), "{frame}");
    assert!(frame.contains("Enter confirms"), "the hint:\n{frame}");
    assert!(frame.contains("type cypramundi"), "the question:\n{frame}");
    assert!(
        frame.contains("…and ") && frame.contains(" more warning"),
        "what is not shown is counted:\n{frame}"
    );
    expect_file("snapshots", "preflight_clipped_typed_40.txt", &frame);
}

#[tokio::test(start_paused = true)]
async fn a_y_n_dialog_with_many_warnings_keeps_its_y_n_line() {
    let shell = settled_demo().await;
    let mut confirm = question(ConfirmKind::Update, false);
    confirm.warnings = sentences("warning", 4);
    let (frame, whole) = drawn(&view_asking(&shell, confirm), 40, 16).await;
    assert!(whole);
    assert!(frame.contains("y/N"), "the question's own y/N:\n{frame}");
    assert!(frame.contains("y confirms"), "{frame}");
    assert!(frame.contains("…and "), "{frame}");
    expect_file("snapshots", "preflight_clipped_yn_40.txt", &frame);
}

#[tokio::test(start_paused = true)]
async fn refusals_are_kept_and_warnings_give_way() {
    let shell = settled_demo().await;
    let mut confirm = question(ConfirmKind::Refused, false);
    confirm.question = "luna will not be updated.".to_owned();
    confirm.refusals = sentences("refusal", 2);
    confirm.warnings = sentences("warning", 3);
    let (frame, whole) = drawn(&view_asking(&shell, confirm), 40, 17).await;
    assert!(whole);
    assert!(frame.contains("refused: refusal number 1"), "{frame}");
    assert!(frame.contains("refused: refusal number 2"), "{frame}");
    assert!(frame.contains("any key closes"), "{frame}");
    assert!(frame.contains("…and 3 more warnings"), "{frame}");
    assert!(
        !frame.contains("warning number 1"),
        "no room for a warning at all:\n{frame}"
    );
}

#[tokio::test(start_paused = true)]
async fn when_even_the_refusals_do_not_fit_the_line_says_so_and_asks_for_a_larger_terminal() {
    let shell = settled_demo().await;
    let mut confirm = question(ConfirmKind::Refused, false);
    confirm.question = "luna will not be updated.".to_owned();
    confirm.refusals = sentences("refusal", 5);
    let (frame, whole) = drawn(&view_asking(&shell, confirm), 40, 16).await;
    assert!(whole);
    assert!(
        frame.contains("refused: refusal number 1"),
        "at least the first refusal is shown:\n{frame}"
    );
    assert!(frame.contains("refused: enlarge"), "{frame}");
    assert!(frame.contains("any key closes"), "{frame}");
}

#[tokio::test(start_paused = true)]
async fn a_dialog_whose_own_question_does_not_fit_is_still_too_small_to_ask() {
    let shell = settled_demo().await;
    let mut confirm = question(ConfirmKind::UpdateTyped, true);
    confirm.warnings = sentences("warning", 3);
    let (frame, whole) = drawn(&view_asking(&shell, confirm), 40, 8).await;
    assert!(!whole, "nothing can be answered here:\n{frame}");
    assert!(frame.contains("terminal too small to ask"), "{frame}");
}

#[tokio::test(start_paused = true)]
async fn a_dialog_that_fits_is_drawn_unchanged() {
    let shell = settled_demo().await;
    let mut confirm = question(ConfirmKind::Update, false);
    confirm.warnings = sentences("warning", 2);
    let (frame, whole) = drawn(&view_asking(&shell, confirm), 120, 40).await;
    assert!(whole);
    assert!(frame.contains("warning number 1") && frame.contains("warning number 2"));
    assert!(!frame.contains("…and "), "{frame}");
}

/// `timeout_seconds: 0` is one second, never "no time at all" (the reviewer's M10: the loader
/// rejects 0, but the shell must not rely on that).
#[tokio::test]
async fn a_timeout_of_zero_is_one_second_not_none() {
    let Some(t) = tools(&["cat"]) else { return };
    let dir = tempdir();
    let fleet = tempdir();
    let b = backend(
        &t,
        dir.path(),
        "printf '## main\\0'",
        &format!("printf '%s\\t%s\\n' '{SYSTEM}' 7"),
        None,
    );
    let mut op = request(fleet.path().to_str().unwrap());
    op.timeout_seconds = 0;
    let answer = b.preflight(&op, &CancellationToken::new()).await.unwrap();
    assert_eq!(
        answer.closure,
        Ok(vec![(StorePath::new(SYSTEM).unwrap(), 7)])
    );
    assert!(answer.tree.is_ok(), "{:?}", answer.tree);
}

// ---------------------------------------------------------------------------------------
// Fix round 2 (re-review 1): a dialog that cannot show its findings is not "drawn whole"
// ---------------------------------------------------------------------------------------

/// The re-reviewer's reproduction: one warning, 40 columns. At two heights of a y/N dialog (8 and
/// 9), one of a typed dialog (14) and two of a refusal (7 and 8) the box used to have no line
/// left for the warning or for "…and N more", yet counted as drawn, so `y` answered a clean-looking
/// question. The invariant, at every height: a dialog that counts as drawn shows its findings, or
/// at least says how many are not shown.
#[tokio::test(start_paused = true)]
async fn a_dialog_that_counts_as_drawn_shows_its_findings_or_counts_them_at_every_height() {
    let shell = settled_demo().await;
    let cases: [(&str, ConfirmView); 3] = [
        ("y/N", {
            let mut c = question(ConfirmKind::Update, false);
            c.warnings = vec!["the fleet repository has 1 uncommitted change".to_owned()];
            c
        }),
        ("typed", {
            let mut c = question(ConfirmKind::UpdateTyped, true);
            c.warnings = vec!["the fleet repository has 1 uncommitted change".to_owned()];
            c
        }),
        ("refused", {
            let mut c = question(ConfirmKind::Refused, false);
            c.question = "luna will not be updated.".to_owned();
            c.refusals = vec!["luna's /nix/store is full".to_owned()];
            c.warnings = vec!["the fleet repository has 1 uncommitted change".to_owned()];
            c
        }),
    ];
    for (name, confirm) in cases {
        let mut counted_at_a_tight_height = false;
        for height in 4..=26 {
            let (frame, whole) = drawn(&view_asking(&shell, confirm.clone()), 40, height).await;
            if !whole {
                // Not asked at all: no key can answer it (the box says so where it has room).
                continue;
            }
            let shows_findings = frame.contains("warning:") || frame.contains("refused:");
            let counts_them = frame.contains("…and ");
            assert!(
                shows_findings || counts_them,
                "{name} at {height} counts as drawn but shows no finding and no count:\n{frame}"
            );
            counted_at_a_tight_height |= counts_them;
        }
        assert!(
            counted_at_a_tight_height,
            "{name}: some height is tight enough to need the count line"
        );
    }
}

/// With exactly one spare line the count takes it, and the blank between the parts goes.
#[tokio::test(start_paused = true)]
async fn with_one_spare_line_the_count_line_is_drawn_without_the_blank() {
    let shell = settled_demo().await;
    let mut confirm = question(ConfirmKind::Update, false);
    confirm.warnings = vec!["the fleet repository has 1 uncommitted change and more".to_owned()];
    let mut seen = false;
    for height in 6..=16 {
        let (frame, whole) = drawn(&view_asking(&shell, confirm.clone()), 40, height).await;
        if !whole {
            continue;
        }
        let lines: Vec<&str> = frame.lines().collect();
        let Some(at) = lines.iter().position(|l| l.contains("…and 1 more warning")) else {
            continue;
        };
        // The line after the count is the question itself, not a blank: no spare line was left
        // for one.
        if lines[at + 1].contains("update luna") {
            assert!(frame.contains("y confirms"), "{frame}");
            seen = true;
        }
    }
    assert!(seen, "some height leaves exactly one spare line");
}

/// Two lockout risks in a pane too short for both: the first is cut, not dropped, the second
/// is counted as a lockout, and on a public machine they are red.
#[tokio::test(start_paused = true)]
async fn a_lockout_risk_is_never_dropped_for_room_and_is_red_on_a_public_machine() {
    let shell = settled_demo().await;
    let lockout = |text: &str| auspex_core::AccessLine {
        text: text.to_owned(),
        lockout: true,
        alarm: true,
        checking: false,
    };
    let mut confirm = question(ConfirmKind::UpdateTyped, true);
    confirm.access = vec![
        lockout(
            "lockout risk: the network changes: interfaces, defaultGateway, defaultGateway6, \
             useDHCP, networkmanager.enable, network.networks, network.netdevs",
        ),
        lockout("lockout risk: ssh ports 22 → 2222"),
    ];
    let view = view_asking(&shell, confirm);
    for height in [24, 20] {
        let (frame, whole) = drawn(&view, 40, height).await;
        assert!(whole, "{frame}");
        assert!(
            frame.contains("warning: lockout risk"),
            "{height}:\n{frame}"
        );
        assert!(frame.contains("> cypra"), "{frame}");
    }
    // One row left: it counts them, as lockouts.
    let (frame, _) = drawn(&view, 40, 16).await;
    assert!(frame.contains("2 lockout risk"), "{frame}");

    let (mut ui, km) = (Ui::default(), Keymap::defaults());
    let buffer = common::draw(&view, &mut ui, &km, &[], shell.output(), 120, 40);
    let red = auspex_tui::theme::Theme::Ansi
        .style(auspex_tui::theme::Role::Error)
        .fg;
    let cell = (0..40)
        .flat_map(|y| (0..110).map(move |x| (x, y)))
        .find(|&(x, y)| {
            (0..7u16)
                .map(|i| buffer[(x + i, y)].symbol())
                .collect::<String>()
                == "warning"
        })
        .expect("the warning is drawn");
    assert_eq!(Some(buffer[cell].fg), red);
}
