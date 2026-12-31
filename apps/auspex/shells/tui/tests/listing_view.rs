//! `:filter` and `:group` as typed into the real shell, and the frames they draw. Set
//! `AUSPEX_UPDATE_SNAPSHOTS=1` to rewrite the frames, and review the diff.

mod common;

use std::sync::Arc;

use auspex_tui::keymap::Keymap;
use auspex_tui::shell::Shell;
use auspex_tui::ui::Ui;
use common::{expect_file, render, settled_demo, type_keys};

struct Screen {
    shell: Arc<Shell>,
    ui: Ui,
    km: Keymap,
}

impl Screen {
    async fn new() -> Self {
        Self {
            shell: settled_demo().await,
            ui: Ui::default(),
            km: Keymap::defaults(),
        }
    }

    fn keys(&mut self, keys: &str) {
        type_keys(&self.shell, &mut self.ui, &self.km, keys);
    }

    fn frame(&mut self, width: u16, height: u16) -> String {
        let view = self.shell.view();
        let log = self.shell.log.lines();
        render(&view, &mut self.ui, &self.km, &log, width, height)
    }

    fn cursor(&self) -> Option<String> {
        let v = self.shell.view();
        v.selected.map(|i| v.report.machines[i].name.clone())
    }

    fn shown(&self) -> usize {
        self.shell
            .view()
            .list
            .rows
            .iter()
            .filter(|r| matches!(r, auspex_domain::listing::ListRow::Machine(_)))
            .count()
    }

    fn snapshots(&mut self, name: &str) {
        for width in [40, 80, 120] {
            let frame = self.frame(width, 30);
            expect_file("snapshots", &format!("{name}_{width}.txt"), &frame);
        }
    }
}

#[tokio::test(start_paused = true)]
async fn a_filtered_list() {
    let mut s = Screen::new().await;
    s.keys(":filter tag=k8s\n");
    assert_eq!(s.shown(), 4);
    s.snapshots("filter");
}

#[tokio::test(start_paused = true)]
async fn a_grouped_list() {
    let mut s = Screen::new().await;
    s.keys(":group k8s-master k8s-server\n");
    s.snapshots("group");
}

#[tokio::test(start_paused = true)]
async fn a_filtered_and_grouped_list() {
    let mut s = Screen::new().await;
    s.keys(":group k8s-master k8s-server\n:filter tag=k8s\n");
    s.snapshots("filter_group");
}

#[tokio::test(start_paused = true)]
async fn a_filter_that_leaves_nothing_says_why() {
    let mut s = Screen::new().await;
    s.keys(":filter tag=k8s tag=base\n");
    assert_eq!(s.cursor(), None);
    s.snapshots("filter_empty");
    // No key of one machine does anything.
    for key in ["u", "b", "s", "f", "X", "J", "H", "v", "i", "d"] {
        s.keys(key);
        let v = s.shell.view();
        assert!(v.confirm.is_none(), "{key}");
        assert!(
            v.journal.is_none()
                && v.history.is_none()
                && v.vars.is_none()
                && v.inspector.is_none()
                && !s.ui.input.diff_open,
            "{key}"
        );
    }
}

#[tokio::test(start_paused = true)]
async fn slash_tag_and_enter_is_the_filter_and_keeps_the_cursor() {
    let mut s = Screen::new().await;
    // No search before it: the name search it goes back to must not be what puts the cursor
    // on `mars`.
    s.keys(":group k8s-master\ngg:group\n");
    assert_eq!(s.cursor().as_deref(), Some("mars"));
    s.keys("/tag=k8s\n");
    assert_eq!(s.shown(), 4);
    assert_eq!(
        s.cursor().as_deref(),
        Some("mars"),
        "typing moved it; the filter gives it back"
    );
    assert!(s.shell.view().search.is_none(), "no name search is left");
}

#[tokio::test(start_paused = true)]
async fn any_other_text_after_slash_is_still_the_name_search() {
    let mut s = Screen::new().await;
    s.keys("/sol\n/tag=k8s\n");
    // The search of before is still the one `n` repeats.
    assert_eq!(s.shell.view().search.unwrap().query, "sol");
    s.keys(":filter\n/sol\n");
    assert_eq!(s.cursor().as_deref(), Some("sol"));
    assert_eq!(s.shown(), s.shell.view().report.machines.len());
    assert_eq!(s.shell.view().list.filter.len(), 0);
}

#[tokio::test(start_paused = true)]
async fn counts_skip_headings_and_colon_alone_clears() {
    let mut s = Screen::new().await;
    s.keys(":group k8s-master k8s-server\n");
    s.keys("gg");
    assert_eq!(s.cursor().as_deref(), Some("mars"));
    s.keys("3gg");
    assert_eq!(s.cursor().as_deref(), Some("sol"), "mars, luna, sol");
    s.keys(":filter tag=k8s\n");
    s.keys("G");
    assert_eq!(s.cursor().as_deref(), Some("terra"));
    s.keys(":filter\n:group\n");
    assert_eq!(s.shell.view().list.filter.len(), 0);
    assert_eq!(s.shown(), s.shell.view().report.machines.len());
}

#[tokio::test(start_paused = true)]
async fn the_cursor_and_its_heading_stay_in_view_when_scrolling() {
    let mut s = Screen::new().await;
    s.keys(":group k8s-master k8s-server\nG");
    // Six rows of list: frame 10 high.
    let frame = s.frame(40, 10);
    let name = s.cursor().unwrap();
    assert!(frame.contains(&format!("{name} ")), "{name}: {frame}");
    s.keys("gg");
    let frame = s.frame(40, 10);
    assert!(
        frame.contains("k8s-master") && frame.contains("mars"),
        "{frame}"
    );
}

#[tokio::test(start_paused = true)]
async fn the_title_keeps_its_counts_when_the_tags_do_not_fit() {
    let mut s = Screen::new().await;
    s.keys(":filter tag=k8s tag=k8s-server\n");
    let frame = s.frame(40, 24);
    let title = frame.lines().next().unwrap();
    assert!(title.contains("machines (2/18, "), "{title}");
    assert!(title.contains("tag=") && title.contains('…'), "{title}");
    assert!(title.contains("hidden)"), "{title}");
}

#[tokio::test(start_paused = true)]
async fn an_unknown_tag_is_said_and_nothing_changes() {
    let mut s = Screen::new().await;
    s.keys(":filter tag=nope\n");
    let frame = s.frame(120, 30);
    assert!(frame.contains("no tag nope; tags: base"), "{frame}");
    assert_eq!(s.shell.view().list.filter.len(), 0);
}
