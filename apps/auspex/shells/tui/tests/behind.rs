//! What the TUI says about commits behind: the detail panel's row under the revision, for each
//! answer the demo gives, at both widths. The JSON is in `headless.rs`'s `demo.json`.

mod common;

use auspex_tui::keymap::Keymap;
use auspex_tui::ui::{PanelSources, Ui, detail_lines};
use common::{expect_file, render, settled_demo, type_keys};

#[tokio::test(start_paused = true)]
async fn the_row_under_the_revision_gives_each_answer() {
    let shell = settled_demo().await;
    let view = shell.view();
    let row = |name: &str| {
        let m = view
            .report
            .machines
            .iter()
            .find(|m| m.name == name)
            .unwrap();
        let sources = PanelSources {
            cache: true,
            alerts: false,
        };
        let lines = detail_lines(m, &view.freeze, sources, None, 60);
        let at = lines.iter().position(|(label, _)| *label == "behind")?;
        assert_eq!(lines[at - 1].0, "revision", "next to the commit");
        Some(lines[at].1.clone())
    };
    for (name, want) in [
        ("terra", Some("up to date with HEAD")),
        ("luna", Some("3 commits behind HEAD")),
        ("sol", Some("diverged: 1 commit behind HEAD, 2 not in HEAD")),
        (
            "cypramundi",
            Some("12 commits behind HEAD; deployed with uncommitted changes"),
        ),
        (
            "callisto",
            Some("unknown: the deployed commit is not in this checkout (a pull may help)"),
        ),
        (
            "genetor",
            Some("unknown: no revision set: import auspex's configurationRevision module"),
        ),
        // Not installed, and unreachable: nothing to say.
        ("deimos", None),
        ("mars", None),
    ] {
        assert_eq!(row(name).as_deref(), want, "{name}");
    }
}

#[tokio::test(start_paused = true)]
async fn the_answers_are_readable_at_both_widths() {
    let shell = settled_demo().await;
    let km = Keymap::defaults();
    for (machine, file) in [("sol", "diverged"), ("cypramundi", "dirty")] {
        // Narrow: the detail is a view of its own.
        let mut ui = Ui::default();
        type_keys(&shell, &mut ui, &km, &format!("/{machine}\n\n"));
        let frame = render(&shell.view(), &mut ui, &km, &shell.log.lines(), 40, 30);
        expect_file("snapshots", &format!("behind_{file}_40.txt"), &frame);
        let mut ui = Ui::default();
        let frame = render(&shell.view(), &mut ui, &km, &shell.log.lines(), 120, 30);
        expect_file("snapshots", &format!("behind_{file}_120.txt"), &frame);
    }
}
