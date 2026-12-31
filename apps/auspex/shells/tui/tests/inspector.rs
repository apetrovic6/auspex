//! The config inspector (`i`) on screen: the demo's tree at 80x24, its keys, secrets kept out
//! of every log, and no `nix` left behind after Esc or quit.
//!
//! The expected frames are in `tests/fixtures/snapshots/`; set `AUSPEX_UPDATE_SNAPSHOTS=1`
//! to rewrite them after a deliberate change, and review the diff.

mod common;

use std::sync::Arc;
use std::time::Duration;

use auspex_core::{Event, InspectorView};
use auspex_tui::demo::Demo;
use auspex_tui::headless;
use auspex_tui::keymap::{Key, Keymap};
use auspex_tui::shell::Shell;
use auspex_tui::ui::Ui;
use common::{
    PATIENT, expect_file, press, render, settled_demo, settled_demo_with, tempdir, tools,
    type_keys, wait_for_pids,
};
use crossterm::event::KeyCode;

/// The made-up value behind the demo's `hashedPassword`.
const SECRET: &str = "not-a-real-hash";

struct View {
    shell: Arc<Shell>,
    ui: Ui,
    keymap: Keymap,
}

impl View {
    /// The inspector, open on the first machine of the demo.
    async fn open() -> Self {
        let mut view = Self {
            shell: settled_demo().await,
            ui: Ui::default(),
            keymap: Keymap::defaults(),
        };
        view.keys("i").await;
        view
    }

    /// Lets the demo answer everything it was asked (time is paused).
    async fn answered(&self) {
        tokio::time::sleep(Duration::from_secs(60)).await;
        assert_eq!(self.inspector().evaluating, None);
    }

    async fn keys(&mut self, keys: &str) {
        type_keys(&self.shell, &mut self.ui, &self.keymap, keys);
        if self.shell.view().inspector.is_some() {
            self.answered().await;
        }
    }

    async fn key(&mut self, code: KeyCode) {
        press(&self.shell, &mut self.ui, &self.keymap, Key::plain(code));
        if self.shell.view().inspector.is_some() {
            self.answered().await;
        }
    }

    fn inspector(&self) -> InspectorView {
        self.shell.view().inspector.expect("the inspector is open")
    }

    /// Puts the cursor on the node at `path` (as shown) by moving down to it.
    async fn go(&mut self, path: &str) {
        self.key(KeyCode::Home).await;
        for _ in 0..200 {
            if self.inspector().selected == path {
                return;
            }
            self.key(KeyCode::Down).await;
        }
        panic!("no {path} on screen");
    }

    fn frame(&mut self) -> String {
        render(&self.shell.view(), &mut self.ui, &self.keymap, &[], 80, 24)
    }
}

#[tokio::test(start_paused = true)]
async fn the_tree_an_error_and_a_hidden_value_at_80x24() {
    let shell = settled_demo().await;
    let (mut ui, keymap) = (Ui::default(), Keymap::defaults());
    type_keys(&shell, &mut ui, &keymap, "i");
    let loading = render(&shell.view(), &mut ui, &keymap, &[], 80, 24);
    assert!(loading.contains("loading the flake"), "{loading}");
    drop(shell);

    let mut v = View::open().await;
    let top = v.frame();
    assert!(top.contains("rev 9f3c2a1 + uncommitted changes"), "{top}");
    expect_file("snapshots", "inspector_80.txt", &top);

    v.go("config.services").await;
    v.key(KeyCode::Enter).await;
    v.go("config.services.nginx").await;
    v.key(KeyCode::Right).await;
    v.go("config.services.nginx.virtualHosts").await;
    let error = v.frame();
    assert!(error.contains("was accessed but has no value"), "{error}");
    expect_file("snapshots", "inspector_error_80.txt", &error);

    v.go("config.users").await;
    v.key(KeyCode::Enter).await;
    v.go("config.users.users").await;
    v.key(KeyCode::Enter).await;
    v.go("config.users.users.root").await;
    v.key(KeyCode::Enter).await;
    v.go("config.users.users.root.hashedPassword").await;
    let hidden = v.frame();
    assert!(!hidden.contains(SECRET), "{hidden}");
    // Looked at directly: `Debug` leaves values out, so it would prove nothing here.
    let fetched = v
        .inspector()
        .tree
        .rows
        .iter()
        .any(|r| r.summary.contains(SECRET) || r.detail.iter().any(|l| l.contains(SECRET)));
    assert!(!fetched, "the value is not even fetched");
    expect_file("snapshots", "inspector_hidden_80.txt", &hidden);
}

#[tokio::test(start_paused = true)]
async fn a_revealed_secret_is_shown_and_reaches_no_log() {
    let shell = settled_demo().await;
    let dir = tempdir();
    let log = dir.path().join("log.sqlite");
    shell.set_action_log(auspex_effects::deploylog::OpenParams::new(
        log,
        auspex_effects::deploylog::Identity::current("test"),
        dir.path().to_path_buf(),
    ));
    let mut v = View {
        shell,
        ui: Ui::default(),
        keymap: Keymap::defaults(),
    };
    v.keys("i").await;
    for name in ["users", "users.users", "users.users.root"] {
        v.go(&format!("config.{name}")).await;
        v.key(KeyCode::Enter).await;
    }
    v.go("config.users.users.root.hashedPassword").await;
    v.keys("v").await;
    let shown = v.frame();
    assert!(shown.contains(SECRET), "{shown}");

    let view = v.shell.view();
    assert!(!headless::json(&view.report).contains(SECRET));
    assert!(!format!("{:?}", view.inspector).contains(SECRET));
    v.keys("v").await;
    assert!(!v.frame().contains(SECRET));
    v.shell.terminate().await;
    let lines = v.shell.log.lines().join("\n");
    assert!(!lines.contains(SECRET), "{lines}");
    for entry in std::fs::read_dir(dir.path()).unwrap() {
        let bytes = std::fs::read(entry.unwrap().path()).unwrap();
        assert!(
            !bytes.windows(SECRET.len()).any(|w| w == SECRET.as_bytes()),
            "the action log holds the value"
        );
    }
}

#[tokio::test(start_paused = true)]
async fn lists_filter_close_and_leave() {
    let mut v = View::open().await;
    let selected = v.shell.view().selected;
    v.go("config.environment").await;
    v.key(KeyCode::Enter).await;
    v.go("config.environment.systemPackages").await;
    v.key(KeyCode::Enter).await;
    v.key(KeyCode::PageDown).await;
    assert!(v.frame().contains("«derivation demo-package-"));
    v.key(KeyCode::End).await;
    assert_eq!(v.inspector().selected, "config.users");
    for _ in 0..4 {
        v.key(KeyCode::Up).await;
    }
    let cut = v.frame();
    assert!(cut.contains("… 1000 more not shown"), "{cut}");

    // Typed into the filter, not taken as keys.
    v.keys("/syst").await;
    assert_eq!(v.inspector().filter, "syst");
    let filtered = v.frame();
    assert!(filtered.contains("filter: syst_"), "{filtered}");
    assert!(!filtered.contains("users"), "{filtered}");
    assert!(
        filtered.contains("system"),
        "what matches stays: {filtered}"
    );
    v.keys("\n").await;
    v.key(KeyCode::Esc).await;
    assert_eq!(v.inspector().filter, "", "Esc clears the filter first");

    v.go("config.environment").await;
    v.key(KeyCode::Left).await;
    assert!(!v.frame().contains("systemPackages  ["));

    // Keys of the list behind do nothing.
    v.keys("AuX").await;
    assert_eq!(v.shell.view().selected, selected);
    assert!(v.shell.view().confirm.is_none());
    v.key(KeyCode::Esc).await;
    assert_eq!(v.shell.view().inspector, None);
    assert!(!v.shell.view().quit);
}

#[tokio::test(start_paused = true)]
async fn q_leaves_and_ctrl_c_quits() {
    let mut v = View::open().await;
    v.keys("q").await;
    assert_eq!(v.shell.view().inspector, None);
    assert!(!v.shell.view().quit);
    v.keys("i").await;
    press(&v.shell, &mut v.ui, &v.keymap, Key::ctrl('c'));
    assert!(v.shell.view().quit);
}

#[tokio::test(start_paused = true)]
async fn the_panel_beside_the_tree_and_over_it() {
    let mut v = View::open().await;
    v.go("config.networking").await;
    v.key(KeyCode::Enter).await;
    v.go("config.networking.hostName").await;
    v.keys("p").await;
    let narrow = v.frame();
    assert!(narrow.contains("overridden:"), "{narrow}");
    expect_file("snapshots", "origin_80.txt", &narrow);
    let wide = render(&v.shell.view(), &mut v.ui, &v.keymap, &[], 120, 40);
    assert!(wide.contains("domain  null"), "{wide}");
    expect_file("snapshots", "origin_120.txt", &wide);

    // Beside the tree from 100 columns, over it below that.
    let split = render(&v.shell.view(), &mut v.ui, &v.keymap, &[], 100, 40);
    assert!(split.contains("domain  null"), "{split}");
    let over = render(&v.shell.view(), &mut v.ui, &v.keymap, &[], 99, 40);
    assert!(!over.contains("domain  null"), "{over}");

    // The tree does not move while the panel is open: the same keys scroll the panel.
    v.keys("jjG").await;
    assert_eq!(v.inspector().selected, "config.networking.hostName");
    let scrolled = v.frame();
    assert!(scrolled.contains("What the demo says"), "{scrolled}");
    // Esc closes the panel first and the inspector next.
    v.key(KeyCode::Esc).await;
    assert_eq!(v.inspector().panel, None);
    v.key(KeyCode::Esc).await;
    assert_eq!(v.shell.view().inspector, None);
}

#[tokio::test(start_paused = true)]
async fn the_panel_keeps_a_secret_until_v() {
    let mut v = View::open().await;
    for name in ["users", "users.users", "users.users.root"] {
        v.go(&format!("config.{name}")).await;
        v.key(KeyCode::Enter).await;
    }
    v.go("config.users.users.root.hashedPassword").await;
    v.keys("p").await;
    let all = |v: &View| {
        format!(
            "{:?}",
            v.inspector()
                .panel
                .map(|p| p.lines.iter().map(|l| l.text.clone()).collect::<Vec<_>>())
        )
    };
    assert!(!all(&v).contains("$y$demo"), "{}", all(&v));
    assert!(all(&v).contains("hidden (v shows it)"), "{}", all(&v));
    assert!(!format!("{:?}", v.inspector()).contains(SECRET));
    v.keys("v").await;
    assert!(all(&v).contains(SECRET), "{}", all(&v));
    assert!(all(&v).contains("an-older-one"), "{}", all(&v));
    assert!(!format!("{:?}", v.inspector()).contains(SECRET));
    v.keys("v").await;
    assert!(!all(&v).contains("$y$demo"), "{}", all(&v));
    assert!(v.shell.view().inspector.is_some());
    v.keys("q").await;
    assert_eq!(v.inspector().panel, None);
}

#[tokio::test(start_paused = true)]
async fn the_files_one_of_them_and_a_row_of_it() {
    let mut v = View::open().await;
    v.keys("f").await;
    let list = v.frame();
    assert!(list.contains("./modules/base.nix"), "{list}");
    assert!(list.contains("of nixpkgs hidden"), "{list}");
    assert!(!list.contains("sshd.nix"), "{list}");
    expect_file("snapshots", "files_80.txt", &list);
    v.keys("a").await;
    assert!(v.frame().contains("sshd.nix"));
    v.keys("a").await;

    // The filter is the list's own: the tree keeps none.
    v.keys("/base\n").await;
    v.key(KeyCode::Enter).await;
    let rows = v.frame();
    assert!(rows.contains("overridden: mkDefault (1000)"), "{rows}");
    assert!(rows.contains("counts: plain (100)"), "{rows}");
    expect_file("snapshots", "file_rows_80.txt", &rows);
    let wide = render(&v.shell.view(), &mut v.ui, &v.keymap, &[], 120, 40);
    expect_file("snapshots", "file_rows_120.txt", &wide);

    // `p` on a row: the panel over the rows, and Esc back to them.
    v.key(KeyCode::End).await;
    v.keys("p").await;
    assert!(v.inspector().panel.is_some());
    let split = render(&v.shell.view(), &mut v.ui, &v.keymap, &[], 120, 40);
    assert!(split.contains("set where:"), "{split}");
    assert!(split.contains("set by ./modules/base.nix"), "{split}");
    v.key(KeyCode::Esc).await;
    assert!(v.inspector().panel.is_none() && v.inspector().files.is_some());

    // Back to the list with its filter, then the filter cleared, then out to the tree.
    v.key(KeyCode::Esc).await;
    assert_eq!(
        v.inspector().files.map(|f| f.filter),
        Some("base".to_owned())
    );
    v.key(KeyCode::Esc).await;
    assert_eq!(v.inspector().files.map(|f| f.filter), Some(String::new()));
    v.key(KeyCode::Esc).await;
    assert!(v.inspector().files.is_none());
    v.key(KeyCode::Esc).await;
    assert_eq!(v.shell.view().inspector, None);
}

#[tokio::test(start_paused = true)]
async fn a_file_that_sets_nothing_says_so() {
    let mut v = View::open().await;
    v.keys("f/options\n").await;
    v.key(KeyCode::Enter).await;
    let empty = v.frame();
    assert!(empty.contains("it sets no option"), "{empty}");
    assert!(empty.contains("also declares options"), "{empty}");
}

#[tokio::test(start_paused = true)]
async fn from_the_panel_to_the_file_and_enter_to_the_tree() {
    let mut v = View::open().await;
    v.go("config.networking").await;
    v.key(KeyCode::Enter).await;
    v.go("config.networking.hostName").await;
    v.keys("p").await;
    v.keys("f").await;
    let choice = v.frame();
    assert!(choice.contains("files that define it"), "{choice}");
    assert!(choice.contains("2 of 2"), "{choice}");
    // The second is `base.nix`, whose first row is the firewall's ports.
    v.key(KeyCode::Down).await;
    v.key(KeyCode::Enter).await;
    v.key(KeyCode::Enter).await;
    assert!(v.inspector().files.is_none() && v.inspector().panel.is_none());
    assert_eq!(
        v.inspector().selected,
        "config.networking.firewall.allowedTCPPorts"
    );
}

#[tokio::test(start_paused = true)]
async fn a_short_pane_still_says_how_to_leave() {
    let mut v = View::open().await;
    for rows in 4..=10 {
        let frame = render(&v.shell.view(), &mut v.ui, &v.keymap, &[], 80, rows);
        assert!(frame.contains("esc leave"), "{rows} rows:\n{frame}");
    }
    v.keys("p").await;
    for rows in 4..=10 {
        let frame = render(&v.shell.view(), &mut v.ui, &v.keymap, &[], 80, rows);
        assert!(frame.contains("esc close"), "{rows} rows:\n{frame}");
    }
    v.keys("qf").await;
    for rows in 4..=10 {
        let frame = render(&v.shell.view(), &mut v.ui, &v.keymap, &[], 80, rows);
        assert!(frame.contains("esc back"), "{rows} rows:\n{frame}");
    }
}

/// `wait_for_pids` blocks, so not on the runtime.
async fn pids(path: &std::path::Path, n: usize) -> Vec<i32> {
    let path = path.to_owned();
    tokio::task::spawn_blocking(move || wait_for_pids(&path, n))
        .await
        .unwrap()
}

/// Real time: the children are real processes.
#[tokio::test(flavor = "multi_thread")]
async fn esc_and_quit_leave_no_nix_behind() {
    let Some(tools) = tools(&["sleep"]) else {
        return;
    };
    let dir = tempdir();
    // Never answers, with a child of its own in its group.
    let nix = tools.script(
        dir.path(),
        "nix",
        "echo $$ >> '@dir@/pids'\n'@sleep@' 150 &\necho $! >> '@dir@/pids'\nwait",
    );
    let demo = Demo {
        inspect_with: Some(auspex_effects::inspect::Params {
            program: nix.into_os_string(),
            git: "git".into(),
            timeout: PATIENT,
            max_memory_mib: 256,
        }),
        ..Demo::default()
    };
    let shell = settled_demo_with(demo).await;
    let pids = dir.path().join("pids");

    let (mut ui, keymap) = (Ui::default(), Keymap::defaults());
    type_keys(&shell, &mut ui, &keymap, "i");
    let first = self::pids(&pids, 2).await;
    type_keys(&shell, &mut ui, &keymap, "\u{1b}");
    assert_eq!(common::still_alive_after_wait(&first), [0i32; 0]);

    type_keys(&shell, &mut ui, &keymap, "i");
    let second = self::pids(&pids, 4).await;
    shell.send(Event::Quit);
    shell.shutdown().await;
    assert_eq!(common::still_alive_after_wait(&second), [0i32; 0]);
}

#[tokio::test(start_paused = true)]
async fn an_option_across_the_machines() {
    let mut v = View::open().await;
    v.go("config.networking").await;
    v.key(KeyCode::Enter).await;
    v.go("config.networking.firewall").await;
    v.key(KeyCode::Enter).await;
    v.go("config.networking.firewall.enable").await;
    v.keys("c").await;
    let narrow = v.frame();
    let rows = v.inspector().compare.expect("the comparison").rows;
    let said = |name: &str| {
        let row = rows.iter().find(|r| r.machine == name).expect("a row");
        row.verdict.word()
    };
    for (machine, word) in [
        ("alfrost", "reference"),
        ("callisto", "equal"),
        ("io", "no such option"),
        ("luna", "differs"),
        ("mars", "not known"),
    ] {
        assert_eq!(said(machine), word, "{machine}");
    }
    expect_file("snapshots", "compare_80.txt", &narrow);
    let wide = render(&v.shell.view(), &mut v.ui, &v.keymap, &[], 120, 40);
    expect_file("snapshots", "compare_120.txt", &wide);

    // `D` on the reference: deployed beside pending.
    v.keys("D").await;
    let pair = v.inspector().compare.expect("the pair");
    let said: Vec<&str> = pair.rows.iter().map(|r| r.verdict.word()).collect();
    assert_eq!(said, ["reference", "differs"]);
    expect_file("snapshots", "compare_deployed_80.txt", &v.frame());
    let wide = render(&v.shell.view(), &mut v.ui, &v.keymap, &[], 120, 40);
    expect_file("snapshots", "compare_deployed_120.txt", &wide);
    v.keys("D").await;
    assert!(!v.inspector().compare.expect("the machines").deployed);

    // Esc is back where `c` was pressed.
    v.key(KeyCode::Esc).await;
    let inspector = v.inspector();
    assert!(inspector.compare.is_none());
    assert_eq!(inspector.selected, "config.networking.firewall.enable");
}

#[tokio::test(start_paused = true)]
async fn a_compared_secret_is_hidden_until_v() {
    let mut v = View::open().await;
    for path in [
        "config.users",
        "config.users.users",
        "config.users.users.root",
    ] {
        v.go(path).await;
        v.key(KeyCode::Enter).await;
    }
    v.go("config.users.users.root.hashedPassword").await;
    v.keys("c").await;
    let hidden = v.frame();
    assert!(hidden.contains("v shows it"), "{hidden}");
    for word in ["equal", "differs", SECRET] {
        assert!(!hidden.contains(word), "{word}: {hidden}");
    }
    v.keys("v").await;
    let shown = v.frame();
    assert!(shown.contains(SECRET) && shown.contains("equal"), "{shown}");
    v.keys("v").await;
    assert!(!v.frame().contains(SECRET));
}

#[tokio::test(start_paused = true)]
async fn c_on_a_group_says_to_open_one() {
    let mut v = View::open().await;
    v.go("config.services").await;
    v.keys("c").await;
    let frame = v.frame();
    assert!(frame.contains("a group of options: open one"), "{frame}");
}

/// A repl for the tree, which answers that every node is a set of one name; a comparison's,
/// which runs with no network, never answers and has a child of its own.
const COMPARE_HANGS: &str = r#"case "$*" in
  *--offline*) echo $$ >> '@dir@/pids'; '@sleep@' 150 & echo $! >> '@dir@/pids'; wait ;;
esac
while IFS= read -r line; do
  case "$line" in
    'builtins.trace "'*)
      m=${line#'builtins.trace "'}; m=${m%%'"'*}
      printf 'trace: %s\n' "$m" >&2
      printf '"%s"\n' "$m" ;;
    '__auspex_d '*) printf '%s\n' '"{\"t\":\"set\",\"n\":1}\n[\"a\"]"' ;;
    builtins.toJSON*) printf '%s\n' '"{\"rev\":\"abc\",\"full\":\"abc\"}"' ;;
  esac
done"#;

/// Real time: the children are real processes.
#[tokio::test(flavor = "multi_thread")]
async fn a_comparison_left_or_quit_leaves_no_nix_behind() {
    let Some(tools) = tools(&["sleep"]) else {
        return;
    };
    let dir = tempdir();
    let nix = tools.script(dir.path(), "nix", COMPARE_HANGS);
    let demo = Demo {
        inspect_with: Some(auspex_effects::inspect::Params {
            program: nix.into_os_string(),
            git: "git".into(),
            timeout: PATIENT,
            max_memory_mib: 256,
        }),
        ..Demo::default()
    };
    let shell = settled_demo_with(demo).await;
    let path = dir.path().join("pids");
    let (mut ui, keymap) = (Ui::default(), Keymap::defaults());
    type_keys(&shell, &mut ui, &keymap, "i");
    let asked = async |shell: &Arc<Shell>| {
        let deadline = std::time::Instant::now() + PATIENT;
        loop {
            let inspector = shell.view().inspector.expect("open");
            if inspector.evaluating.is_none() && inspector.tree.rows.len() > 1 {
                return;
            }
            assert!(std::time::Instant::now() < deadline, "no tree");
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    };
    asked(&shell).await;
    type_keys(&shell, &mut ui, &keymap, "jc");
    let first = pids(&path, 2).await;
    type_keys(&shell, &mut ui, &keymap, "\u{1b}");
    assert_eq!(common::still_alive_after_wait(&first), [0i32; 0]);
    assert!(shell.view().inspector.unwrap().compare.is_none());

    type_keys(&shell, &mut ui, &keymap, "c");
    let second = pids(&path, 4).await;
    shell.send(Event::Quit);
    shell.shutdown().await;
    assert_eq!(common::still_alive_after_wait(&second), [0i32; 0]);
}
