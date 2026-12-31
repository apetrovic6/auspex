//! The config inspector (`i`) on screen: its keys and its drawing. What the tree holds and
//! what a key does to it are the core's; this keeps only what is typed and scrolled here.

use std::time::{Duration, Instant};

use auspex_core::{Event, InspectEvent, InspectorView};
use auspex_domain::inspect::compare::{CompareRow, CompareView, Verdict};
use auspex_domain::inspect::files::{FileLine, FilesView};
use auspex_domain::inspect::origin::Tone;
use auspex_domain::inspect::{PanelView, Row, RowKind};
use crossterm::event::KeyCode;
use ratatui::Frame;
use ratatui::layout::Rect;
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, Borders, Clear, Paragraph};
use unicode_width::UnicodeWidthStr as _;

use crate::keymap::{Action, Key, Keymap, Lookup};
use crate::theme::{Role, Theme};
use crate::ui::{cut, spinner, wrap};

/// The rows the value under the cursor gets, below the tree.
const DETAIL_ROWS: usize = 4;

/// Inside a pane of this many rows or fewer the value under the tree goes.
const SHORT_ROWS: usize = 6;

/// Cuts `lines` to `height`, keeping the last: how to leave.
fn keep_last(lines: &mut Vec<Line>, height: usize) {
    if lines.len() > height
        && let Some(keys) = lines.pop()
    {
        lines.truncate(height.saturating_sub(1));
        lines.push(keys);
    }
}

/// After this long a running evaluation can be given up with `x`.
const SLOW: Duration = Duration::from_secs(2);

/// From this width the panel sits beside the tree; below it, over it.
const SPLIT_COLUMNS: u16 = 100;

/// The shell's own state of the view.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Inspector {
    /// The panel saying where a value was set is open: keys are its own.
    pub panel: bool,
    /// The files view is open: under the panel, its keys otherwise.
    pub files: bool,
    /// The comparison is shown, over everything, and keys are its own: its first row shown.
    compare: Option<usize>,
    /// The panel's first line shown.
    scroll: usize,
    /// `/` is open: printable keys are the filter's.
    pub typing: bool,
    /// The filter as typed.
    filter: String,
    /// The first key of a two-key binding.
    pending: Vec<Key>,
    /// The first row shown.
    top: usize,
    /// The same of the files view, and the view it belongs to.
    files_top: usize,
    files_shown: String,
    /// The rows the last frame showed, for paging.
    page: usize,
    /// What is being evaluated and since when, for the progress line.
    since: Option<(String, Instant)>,
}

fn send(event: InspectEvent) -> Vec<Event> {
    vec![Event::Inspect(event)]
}

impl Inspector {
    /// What the core says is open, before a key is taken: each layer has a filter of its own.
    pub fn follow(&mut self, view: &InspectorView) {
        self.files = view.files.is_some();
        let top = self.compare.unwrap_or_default();
        self.compare = view.compare.is_some().then_some(top);
        if self.compare.is_some() {
            self.typing = false;
        }
        let filter = view.files.as_ref().map_or(&view.filter, |f| &f.filter);
        // Also while typing: a layer can have been left since.
        filter.clone_into(&mut self.filter);
    }

    /// One key while the view is open.
    pub fn key(&mut self, key: Key, keymap: &Keymap) -> Vec<Event> {
        // Half a two-key binding lasts one key, whatever takes that key.
        let pending = std::mem::take(&mut self.pending);
        if self.compare.is_some() {
            return self.compare_key(pending, key, keymap);
        }
        if self.panel {
            return self.panel_key(pending, key, keymap);
        }
        let page = isize::try_from(self.page.max(1)).unwrap_or(1);
        // Keys that move the cursor work while typing too.
        match key.code {
            KeyCode::Up => return send(InspectEvent::Move(-1)),
            KeyCode::Down => return send(InspectEvent::Move(1)),
            KeyCode::PageUp => return send(InspectEvent::Move(-page)),
            KeyCode::PageDown => return send(InspectEvent::Move(page)),
            KeyCode::Home => return send(InspectEvent::First),
            KeyCode::End => return send(InspectEvent::Last),
            _ => {}
        }
        if key == Key::ctrl('c') {
            return vec![Event::Quit];
        }
        if self.typing {
            match key.code {
                KeyCode::Enter => self.typing = false,
                KeyCode::Esc => {
                    self.typing = false;
                    self.filter.clear();
                }
                KeyCode::Backspace => {
                    self.filter.pop();
                }
                _ => match key.text() {
                    Some(c) => self.filter.push(c),
                    None => return Vec::new(),
                },
            }
            return send(InspectEvent::Filter(self.filter.clone()));
        }
        match key.code {
            KeyCode::Enter | KeyCode::Right => return send(InspectEvent::Expand),
            KeyCode::Left if self.files => return send(InspectEvent::Back),
            KeyCode::Left => return send(InspectEvent::Collapse),
            KeyCode::Esc if !self.filter.is_empty() => {
                self.filter.clear();
                return send(InspectEvent::Filter(String::new()));
            }
            KeyCode::Esc if self.files => return send(InspectEvent::Back),
            KeyCode::Char('q' | 'h') if self.files && !key.ctrl => {
                return send(InspectEvent::Back);
            }
            KeyCode::Char('a') if self.files && !key.ctrl => return send(InspectEvent::Nixpkgs),
            KeyCode::Esc => return send(InspectEvent::Close),
            KeyCode::Char('v') if !key.ctrl => return send(InspectEvent::Reveal),
            KeyCode::Char('p') if !key.ctrl => {
                self.scroll = 0;
                return send(InspectEvent::Origin);
            }
            KeyCode::Char('x') if !key.ctrl && self.slow(Instant::now()) => {
                return send(InspectEvent::GiveUp);
            }
            _ => {}
        }
        if key == Key::plain(KeyCode::Char('f')) {
            return send(InspectEvent::Files);
        }
        if key == Key::plain(KeyCode::Char('c')) {
            return send(InspectEvent::Compare);
        }
        let mut keys = pending;
        keys.push(key);
        let action = match keymap.lookup(&keys) {
            Lookup::Prefix => {
                self.pending = keys;
                return Vec::new();
            }
            Lookup::None => None,
            Lookup::Action(a) => Some(a),
        };
        match action {
            Some(Action::Down) => send(InspectEvent::Move(1)),
            Some(Action::Up) => send(InspectEvent::Move(-1)),
            Some(Action::HalfPageDown) => send(InspectEvent::Move(page / 2 + 1)),
            Some(Action::HalfPageUp) => send(InspectEvent::Move(-(page / 2 + 1))),
            Some(Action::Top) => send(InspectEvent::First),
            Some(Action::Bottom) => send(InspectEvent::Last),
            Some(Action::Refresh) => send(InspectEvent::Again),
            Some(Action::Search) => {
                self.typing = true;
                Vec::new()
            }
            Some(Action::Quit) => send(InspectEvent::Close),
            // The other views of one machine open over this one. `v` is this view's own.
            Some(Action::Journal) => vec![Event::Journal],
            Some(Action::History) => vec![Event::History],
            Some(Action::Vars) => vec![Event::Vars],
            Some(Action::Detail) => send(InspectEvent::Expand),
            _ => match key.text() {
                Some('l') => send(InspectEvent::Expand),
                Some('h') => send(InspectEvent::Collapse),
                _ => Vec::new(),
            },
        }
    }

    /// A key while the panel is open. The tree does not move, so nothing is queued: the keys
    /// that moved it scroll the panel.
    fn panel_key(&mut self, pending: Vec<Key>, key: Key, keymap: &Keymap) -> Vec<Event> {
        if key == Key::ctrl('c') {
            return vec![Event::Quit];
        }
        let half = self.page / 2 + 1;
        match key.code {
            KeyCode::Up => self.scroll = self.scroll.saturating_sub(1),
            KeyCode::Down => self.scroll = self.scroll.saturating_add(1),
            KeyCode::PageUp => self.scroll = self.scroll.saturating_sub(self.page.max(1)),
            KeyCode::PageDown => self.scroll = self.scroll.saturating_add(self.page.max(1)),
            KeyCode::Home => self.scroll = 0,
            KeyCode::End => self.scroll = usize::MAX,
            KeyCode::Esc | KeyCode::Left => return send(InspectEvent::CloseOrigin),
            KeyCode::Char('p') if !key.ctrl => return send(InspectEvent::CloseOrigin),
            KeyCode::Char('f') if !key.ctrl => return send(InspectEvent::Files),
            KeyCode::Char('c') if !key.ctrl => return send(InspectEvent::Compare),
            KeyCode::Char('v') if !key.ctrl => return send(InspectEvent::Reveal),
            KeyCode::Char('x') if !key.ctrl && self.slow(Instant::now()) => {
                return send(InspectEvent::GiveUp);
            }
            _ => {
                let mut keys = pending;
                keys.push(key);
                match keymap.lookup(&keys) {
                    Lookup::Prefix => self.pending = keys,
                    Lookup::None => {}
                    Lookup::Action(action) => match action {
                        Action::Down => self.scroll = self.scroll.saturating_add(1),
                        Action::Up => self.scroll = self.scroll.saturating_sub(1),
                        Action::HalfPageDown => self.scroll = self.scroll.saturating_add(half),
                        Action::HalfPageUp => self.scroll = self.scroll.saturating_sub(half),
                        Action::Top => self.scroll = 0,
                        Action::Bottom => self.scroll = usize::MAX,
                        Action::Refresh => return send(InspectEvent::Again),
                        Action::Quit => return send(InspectEvent::CloseOrigin),
                        Action::Journal => return vec![Event::Journal],
                        Action::History => return vec![Event::History],
                        Action::Vars => return vec![Event::Vars],
                        _ => {}
                    },
                }
            }
        }
        Vec::new()
    }

    /// A key while the comparison is shown.
    fn compare_key(&mut self, pending: Vec<Key>, key: Key, keymap: &Keymap) -> Vec<Event> {
        if key == Key::ctrl('c') {
            return vec![Event::Quit];
        }
        let page = isize::try_from(self.page.max(1)).unwrap_or(1);
        match key.code {
            KeyCode::Up => return send(InspectEvent::Move(-1)),
            KeyCode::Down => return send(InspectEvent::Move(1)),
            KeyCode::PageUp => return send(InspectEvent::Move(-page)),
            KeyCode::PageDown => return send(InspectEvent::Move(page)),
            KeyCode::Home => return send(InspectEvent::First),
            KeyCode::End => return send(InspectEvent::Last),
            KeyCode::Esc | KeyCode::Left => return send(InspectEvent::Back),
            KeyCode::Char('q' | 'h') if !key.ctrl => return send(InspectEvent::Back),
            KeyCode::Char('v') if !key.ctrl => return send(InspectEvent::Reveal),
            KeyCode::Char('x') if !key.ctrl => return send(InspectEvent::GiveUp),
            KeyCode::Char('D') if !key.ctrl => return send(InspectEvent::Deployed),
            _ => {}
        }
        let mut keys = pending;
        keys.push(key);
        match keymap.lookup(&keys) {
            Lookup::Prefix => self.pending = keys,
            Lookup::None => {}
            Lookup::Action(action) => match action {
                Action::Down => return send(InspectEvent::Move(1)),
                Action::Up => return send(InspectEvent::Move(-1)),
                Action::HalfPageDown => return send(InspectEvent::Move(page / 2 + 1)),
                Action::HalfPageUp => return send(InspectEvent::Move(-(page / 2 + 1))),
                Action::Top => return send(InspectEvent::First),
                Action::Bottom => return send(InspectEvent::Last),
                Action::Refresh => return send(InspectEvent::Again),
                Action::Quit => return send(InspectEvent::Back),
                _ => {}
            },
        }
        Vec::new()
    }

    /// Forgets half a two-key binding: a question has taken the keyboard.
    pub fn forget_pending(&mut self) {
        self.pending.clear();
    }

    /// Whether the node being evaluated has taken long enough to be given up.
    fn slow(&self, now: Instant) -> bool {
        self.since
            .as_ref()
            .is_some_and(|(_, since)| now.saturating_duration_since(*since) >= SLOW)
    }

    /// The view, over the whole of `area`, the panel beside it or over it.
    pub fn draw(
        &mut self,
        frame: &mut Frame,
        area: Rect,
        view: &InspectorView,
        theme: &Theme,
        ticks: u64,
        now: Instant,
    ) {
        frame.render_widget(Clear, area);
        // Once a frame: it remembers since when the same node is being evaluated.
        if let Some(compare) = &view.compare {
            self.draw_compare(frame, area, view, compare, theme, ticks);
            return;
        }
        let progress = |this: &mut Self, width| this.progress(view, theme, ticks, now, width);
        let Some(panel) = &view.panel else {
            self.scroll = 0;
            match &view.files {
                Some(files) => self.draw_files(frame, area, view, files, theme, progress),
                None => self.draw_tree(frame, area, view, theme, progress),
            }
            return;
        };
        if area.width < SPLIT_COLUMNS {
            self.draw_panel(frame, area, panel, theme, progress);
            return;
        }
        let left = Rect {
            width: area.width * 2 / 5,
            ..area
        };
        let right = Rect {
            x: area.x + left.width,
            width: area.width - left.width,
            ..area
        };
        // The progress is the panel's: what is under it is not to be moved.
        match &view.files {
            Some(files) => {
                self.draw_files(frame, left, view, files, theme, |_, _| Line::default());
            }
            None => self.draw_tree(frame, left, view, theme, |_, _| Line::default()),
        }
        self.draw_panel(frame, right, panel, theme, progress);
    }

    fn draw_panel(
        &mut self,
        frame: &mut Frame,
        area: Rect,
        panel: &PanelView,
        theme: &Theme,
        progress: impl FnOnce(&mut Self, usize) -> Line<'static>,
    ) {
        let width = usize::from(area.width.saturating_sub(2));
        let title = cut(&format!(" set where: {} ", panel.title), width);
        let block = Block::default()
            .borders(Borders::ALL)
            .title(Span::styled(title, theme.style(Role::Title)))
            .border_style(theme.style(Role::Dim))
            .style(theme.base());
        let inner = block.inner(area);
        frame.render_widget(block, area);
        let rows = usize::from(inner.height).saturating_sub(2);
        self.page = rows.max(1);
        let lines: Vec<Line> = panel
            .lines
            .iter()
            .flat_map(|line| {
                let style = theme.style(tone_role(line.tone));
                wrap_hanging(&line.text, width.max(1))
                    .into_iter()
                    .map(move |l| Line::from(Span::styled(l, style)))
            })
            .collect();
        self.scroll = self.scroll.min(lines.len().saturating_sub(rows));
        let more = lines.len() > self.scroll + rows;
        let mut shown: Vec<Line> = lines.into_iter().skip(self.scroll).take(rows).collect();
        shown.resize(rows, Line::default());
        shown.push(progress(self, width));
        let keys = if more {
            "↓ more  v reveal  r again  f files  c compare  esc close"
        } else {
            "↑↓ scroll  v reveal  r again  f files  c compare  esc close"
        };
        shown.push(Line::from(Span::styled(
            cut(keys, width),
            theme.style(Role::Dim),
        )));
        keep_last(&mut shown, usize::from(inner.height));
        frame.render_widget(Paragraph::new(shown), inner);
    }

    fn draw_tree(
        &mut self,
        frame: &mut Frame,
        area: Rect,
        view: &InspectorView,
        theme: &Theme,
        progress: impl FnOnce(&mut Self, usize) -> Line<'static>,
    ) {
        let title = title(view, usize::from(area.width.saturating_sub(2)));
        let block = Block::default()
            .borders(Borders::ALL)
            .title(Span::styled(title, theme.style(Role::Title)))
            .border_style(theme.style(Role::Dim))
            .style(theme.base());
        let inner = block.inner(area);
        frame.render_widget(block, area);
        let width = usize::from(inner.width);
        let height = usize::from(inner.height);

        // The path, the tree, a divider, the value, the progress and the keys.
        // A short pane has no room for the value: the tree and how to leave come first.
        let short = height <= SHORT_ROWS;
        let detail_rows = if short {
            0
        } else {
            DETAIL_ROWS.min(height / 4)
        };
        let divider = usize::from(!short);
        self.page = height.saturating_sub(detail_rows + divider + 3).max(1);
        let cursor = view.tree.cursor;
        self.top = self
            .top
            .min(view.tree.rows.len().saturating_sub(self.page))
            .min(cursor);
        // One row past the cursor stays in sight, so a note that a list was cut is seen.
        if cursor + 1 >= self.top + self.page {
            self.top = (cursor + 2)
                .saturating_sub(self.page)
                .min(view.tree.rows.len().saturating_sub(self.page));
        }

        let at = format!("{}: {}", view.attribute, view.selected);
        let mut lines = vec![Line::from(Span::styled(
            cut(&at, width),
            theme.style(Role::Dim),
        ))];
        for (i, row) in view
            .tree
            .rows
            .iter()
            .enumerate()
            .skip(self.top)
            .take(self.page)
        {
            lines.push(row_line(row, i == cursor, width, theme));
        }
        lines.resize(self.page + 1, Line::default());
        if !short {
            lines.push(Line::from(Span::styled(
                "─".repeat(width),
                theme.style(Role::Dim),
            )));
        }
        let mut detail: Vec<Line> = view
            .tree
            .rows
            .get(cursor)
            .map(|row| {
                let role = if row.kind == RowKind::Error {
                    Role::Error
                } else {
                    Role::Text
                };
                row.detail
                    .iter()
                    .flat_map(|l| wrap_indented(l, width.max(1)))
                    .map(|l| Line::from(Span::styled(l, theme.style(role))))
                    .collect()
            })
            .unwrap_or_default();
        if detail.len() > detail_rows && detail_rows > 0 {
            detail.truncate(detail_rows - 1);
            detail.push(Line::from(Span::styled("…", theme.style(Role::Dim))));
        }
        detail.resize(detail_rows, Line::default());
        lines.extend(detail);
        lines.push(progress(self, width));
        let keys = if self.typing {
            format!("filter: {}_  (enter keep, esc clear)", self.filter)
        } else {
            footer(&view.filter, width)
        };
        lines.push(Line::from(Span::styled(
            cut(&keys, width),
            theme.style(Role::Dim),
        )));
        keep_last(&mut lines, height);
        frame.render_widget(Paragraph::new(lines), inner);
    }

    fn draw_files(
        &mut self,
        frame: &mut Frame,
        area: Rect,
        view: &InspectorView,
        files: &FilesView,
        theme: &Theme,
        progress: impl FnOnce(&mut Self, usize) -> Line<'static>,
    ) {
        let width = usize::from(area.width.saturating_sub(2));
        let title = cut(&format!(" {} · {} ", view.machine, files.title), width);
        let block = Block::default()
            .borders(Borders::ALL)
            .title(Span::styled(title, theme.style(Role::Title)))
            .border_style(theme.style(Role::Dim))
            .style(theme.base());
        let inner = block.inner(area);
        frame.render_widget(block, area);
        let width = usize::from(inner.width);
        let height = usize::from(inner.height);
        let dim = |text: &str| Line::from(Span::styled(cut(text, width), theme.style(Role::Dim)));

        // Where we are, what is said of the file, the rows, a divider, the row under the
        // cursor in full, the progress and the keys.
        let short = height <= SHORT_ROWS;
        let detail_rows = if short {
            0
        } else {
            DETAIL_ROWS.min(height / 4)
        };
        let divider = usize::from(!short);
        let mut lines = vec![dim(&format!("{}: {}", view.attribute, files.count))];
        for note in files.head.iter().take(if short { 0 } else { 3 }) {
            lines.extend(wrap_hanging(note, width.max(1)).iter().map(|l| dim(l)));
        }
        let above = lines.len();
        self.page = height
            .saturating_sub(above + detail_rows + divider + 2)
            .max(1);
        if self.files_shown != files.title {
            files.title.clone_into(&mut self.files_shown);
            self.files_top = 0;
        }
        self.files_top = self
            .files_top
            .min(files.lines.len().saturating_sub(self.page))
            .min(files.cursor);
        if files.cursor >= self.files_top + self.page {
            self.files_top = files.cursor + 1 - self.page;
        }
        if let Some((tone, why)) = &files.empty {
            let style = theme.style(tone_role(*tone));
            lines.extend(
                why.split('\n')
                    .flat_map(|l| wrap_indented(l, width.max(1)))
                    .take(self.page)
                    .map(|l| Line::from(Span::styled(l, style))),
            );
        }
        for (i, line) in files
            .lines
            .iter()
            .enumerate()
            .skip(self.files_top)
            .take(self.page)
        {
            lines.push(file_line(line, i == files.cursor, width, theme));
        }
        lines.resize(above + self.page, Line::default());
        if !short {
            lines.push(dim(&"─".repeat(width)));
        }
        let mut detail: Vec<Line> = files
            .lines
            .get(files.cursor)
            .map(|line| {
                let style = theme.style(tone_role(line.tone));
                [&line.label, &line.note]
                    .into_iter()
                    .filter(|t| !t.is_empty())
                    .flat_map(|t| wrap_hanging(t, width.max(1)))
                    .map(|l| Line::from(Span::styled(l, style)))
                    .collect()
            })
            .unwrap_or_default();
        if detail.len() > detail_rows && detail_rows > 0 {
            detail.truncate(detail_rows - 1);
            detail.push(dim("…"));
        }
        detail.resize(detail_rows, Line::default());
        lines.extend(detail);
        lines.push(progress(self, width));
        let keys = if self.typing {
            format!("filter: {}_  (enter keep, esc clear)", self.filter)
        } else {
            let keys = if files.rows {
                "enter tree  p origin  c compare  / filter  r again  esc back"
            } else {
                "enter open  a nixpkgs  / filter  r again  esc back"
            };
            if files.filter.is_empty() {
                keys.to_owned()
            } else {
                format!("[{}] {keys}", files.filter)
            }
        };
        lines.push(dim(&keys));
        keep_last(&mut lines, height);
        frame.render_widget(Paragraph::new(lines), inner);
    }

    fn draw_compare(
        &mut self,
        frame: &mut Frame,
        area: Rect,
        view: &InspectorView,
        compare: &CompareView,
        theme: &Theme,
        ticks: u64,
    ) {
        let width = usize::from(area.width.saturating_sub(2));
        let title = cut(&format!(" compare {} ", compare.title), width);
        let block = Block::default()
            .borders(Borders::ALL)
            .title(Span::styled(title, theme.style(Role::Title)))
            .border_style(theme.style(Role::Dim))
            .style(theme.base());
        let inner = block.inner(area);
        frame.render_widget(block, area);
        let width = usize::from(inner.width);
        let height = usize::from(inner.height);
        let dim = |text: &str| Line::from(Span::styled(cut(text, width), theme.style(Role::Dim)));

        // How far it is, the rows, a divider, the cursor's value in full, what runs and the
        // keys.
        let short = height <= SHORT_ROWS;
        // The value takes what the rows leave, and as much as under the tree when they leave
        // less.
        let detail_rows = if short {
            0
        } else {
            height
                .saturating_sub(compare.rows.len() + 5)
                .max(DETAIL_ROWS.min(height / 4))
        };
        let divider = usize::from(!short);
        let source = view.source.as_deref().unwrap_or_default();
        let head = format!(
            "{} · {}",
            compare.progress,
            compare.note.as_deref().unwrap_or(source)
        );
        let mut lines = vec![dim(&head)];
        self.page = height.saturating_sub(1 + detail_rows + divider + 2).max(1);
        let mut top = self
            .compare
            .unwrap_or_default()
            .min(compare.rows.len().saturating_sub(self.page))
            .min(compare.cursor);
        if compare.cursor >= top + self.page {
            top = compare.cursor + 1 - self.page;
        }
        self.compare = Some(top);
        let names = compare
            .rows
            .iter()
            .map(|r| r.machine.width())
            .max()
            .unwrap_or_default()
            .min(width / 3);
        for (i, row) in compare.rows.iter().enumerate().skip(top).take(self.page) {
            lines.push(compare_line(row, i == compare.cursor, names, width, theme));
        }
        lines.resize(1 + self.page, Line::default());
        if !short {
            lines.push(dim(&"─".repeat(width)));
        }
        let mut detail: Vec<Line> = compare
            .detail
            .iter()
            .flat_map(|l| wrap_indented(l, width.max(1)))
            .map(|l| Line::from(Span::styled(l, theme.style(Role::Text))))
            .collect();
        if detail.len() > detail_rows && detail_rows > 0 {
            detail.truncate(detail_rows - 1);
            detail.push(dim("…"));
        }
        detail.resize(detail_rows, Line::default());
        lines.extend(detail);
        lines.push(compare.evaluating.as_ref().map_or_else(Line::default, |m| {
            let text = format!("{} evaluating {m}", spinner(ticks));
            Line::from(Span::styled(cut(&text, width), theme.style(Role::Warning)))
        }));
        lines.push(dim(if compare.deployed {
            "↑↓ move  v reveal  r again  x skip  D/esc machines"
        } else {
            "↑↓ move  v reveal  r again  x skip  D deployed  esc back"
        }));
        keep_last(&mut lines, height);
        frame.render_widget(Paragraph::new(lines), inner);
    }

    fn progress(
        &mut self,
        view: &InspectorView,
        theme: &Theme,
        ticks: u64,
        now: Instant,
        width: usize,
    ) -> Line<'static> {
        let notice = view.notice.as_deref();
        let Some(node) = &view.evaluating else {
            self.since = None;
            return Line::from(Span::styled(
                cut(notice.unwrap_or_default(), width),
                theme.style(Role::Warning),
            ));
        };
        let since = match &self.since {
            Some((n, since)) if n == node => *since,
            _ => {
                self.since = Some((node.clone(), now));
                now
            }
        };
        let what = if view.loading {
            "starting nix repl and loading the flake".to_owned()
        } else {
            format!("evaluating {node}")
        };
        let secs = now.saturating_duration_since(since).as_secs();
        // Ahead of the name, which a narrow screen cuts.
        let hint = if self.slow(now) { ", x gives up" } else { "" };
        let mut text = format!("{} ({secs} s{hint}) {what}", spinner(ticks));
        if let Some(notice) = notice {
            text = format!("{notice} · {text}");
        }
        Line::from(Span::styled(cut(&text, width), theme.style(Role::Warning)))
    }

    /// Forgets the last view's filter and scrolling.
    pub fn reset(&mut self) {
        *self = Self::default();
    }
}

/// The title, the machine's name giving way before what is said about the revision.
fn title(view: &InspectorView, width: usize) -> String {
    let source = view.source.as_deref().unwrap_or("revision not known yet");
    let full = format!(" config: {} · {source} ", view.machine);
    if full.width() <= width {
        return full;
    }
    let room = width.saturating_sub(source.width() + 5);
    if room >= 2 {
        format!(" {} · {source} ", cut(&view.machine, room))
    } else {
        cut(&format!(" {source} "), width)
    }
}

/// Keys of this rank or more are not dropped from a narrow footer.
const KEPT: u8 = 5;

/// The keys, as many as fit: `v` and `esc` are kept longest.
fn footer(filter: &str, width: usize) -> String {
    // Each with when it is dropped: the lowest first.
    let mut keys = vec![
        ("enter open", 3),
        ("← close", 2),
        ("/ filter", 1),
        ("r again", 0),
        ("p origin", 4),
        ("f files", 3),
        ("c compare", 3),
        ("v reveal", 5),
        ("esc leave", 6),
    ];
    let mut filtered = if filter.is_empty() {
        String::new()
    } else {
        format!("[{filter}] ")
    };
    loop {
        let shown: Vec<&str> = keys.iter().map(|(k, _)| *k).collect();
        let text = format!("{filtered}{}", shown.join("  "));
        if text.width() <= width {
            return text;
        }
        let Some(lowest) = keys.iter().map(|(_, p)| *p).min().filter(|p| *p < KEPT) else {
            if filtered.is_empty() {
                return cut(&text, width);
            }
            filtered.clear();
            continue;
        };
        keys.retain(|(_, p)| *p != lowest);
    }
}

/// [`wrap_indented`], the lines run on to two further in: what wraps cannot pass for a line of
/// the panel's own.
fn wrap_hanging(line: &str, width: usize) -> Vec<String> {
    let mut lines = wrap_indented(line, width);
    if lines.len() > 1 {
        let indent = line.len() - line.trim_start_matches(' ').len();
        let rest = line.trim_start_matches(' ');
        let first = lines.swap_remove(0);
        let after = rest
            .strip_prefix(first.trim_start_matches(' '))
            .unwrap_or_default()
            .trim_start_matches(' ');
        lines = vec![first];
        let hang = (indent + 2).min(width / 2);
        lines.extend(
            wrap(after, (width - hang).max(1))
                .into_iter()
                .map(|l| format!("{:hang$}{l}", "")),
        );
    }
    lines
}

/// [`wrap`], keeping a line's indentation, on the lines it runs on to as well.
fn wrap_indented(line: &str, width: usize) -> Vec<String> {
    let rest = line.trim_start_matches(' ');
    let indent = (line.len() - rest.len()).min(width / 2);
    wrap(rest, (width - indent).max(1))
        .into_iter()
        .map(|l| format!("{:indent$}{l}", ""))
        .collect()
}

const fn tone_role(tone: Tone) -> Role {
    match tone {
        Tone::Head => Role::Title,
        Tone::Text => Role::Text,
        Tone::Dim => Role::Dim,
        Tone::Error => Role::Error,
    }
}

/// A machine of the comparison: its name, what is said of it, its value.
fn compare_line(
    row: &CompareRow,
    selected: bool,
    names: usize,
    width: usize,
    theme: &Theme,
) -> Line<'static> {
    const WORD: usize = "no such option".len();
    let cursor = if selected { ">" } else { " " };
    let name = cut(&row.machine, names);
    let pad = names.saturating_sub(name.width());
    let head = cut(&format!("{cursor} {name}{:pad$}  ", ""), width);
    let word = cut(
        &format!("{:WORD$}  ", row.verdict.word()),
        width.saturating_sub(head.width()),
    );
    let rest = cut(
        &row.value,
        width.saturating_sub(head.width() + word.width()),
    );
    let role = match row.verdict {
        Verdict::Differs => Role::Warning,
        Verdict::NotKnown => Role::Error,
        Verdict::Reference | Verdict::Equal => Role::Text,
        _ => Role::Dim,
    };
    let line = Line::from(vec![
        Span::styled(head, theme.style(Role::Text)),
        Span::styled(word, theme.style(role)),
        Span::styled(rest, theme.style(Role::Text)),
    ]);
    if selected {
        line.style(theme.style(Role::Selected))
    } else {
        line
    }
}

/// A line of the files view: the name, then what is said of it, the name giving way first.
fn file_line(line: &FileLine, selected: bool, width: usize, theme: &Theme) -> Line<'static> {
    let cursor = if selected { ">" } else { " " };
    // Half the line is the note's, more where the name is short.
    let room = width.saturating_sub(line.note.width() + 3).max(width / 2);
    let head = format!("{cursor} {}  ", cut(&line.label, room));
    let head = cut(&head, width);
    let rest = cut(&line.note, width.saturating_sub(head.width()));
    let out = Line::from(vec![
        Span::styled(head, theme.style(Role::Text)),
        Span::styled(rest, theme.style(tone_role(line.tone))),
    ]);
    if selected {
        out.style(theme.style(Role::Selected))
    } else {
        out
    }
}

fn row_line(row: &Row, selected: bool, width: usize, theme: &Theme) -> Line<'static> {
    let marker = match row.kind {
        RowKind::Branch if row.open => "▾",
        RowKind::Branch => "▸",
        RowKind::Error => "✗",
        RowKind::Waiting => "·",
        RowKind::Leaf | RowKind::Hidden | RowKind::Note => " ",
    };
    // Deep rows stop indenting before the indent leaves no room for the name.
    let indent = "  ".repeat(row.depth.min(width / 6));
    let cursor = if selected { ">" } else { " " };
    let head = if row.label.is_empty() {
        format!("{cursor}{indent}{marker} ")
    } else {
        format!("{cursor}{indent}{marker} {}  ", row.label)
    };
    let head = cut(&head, width);
    let rest = cut(&row.summary, width.saturating_sub(head.width()));
    let role = match row.kind {
        RowKind::Error => Role::Error,
        RowKind::Hidden | RowKind::Waiting | RowKind::Note => Role::Dim,
        RowKind::Branch | RowKind::Leaf => Role::Text,
    };
    let line = Line::from(vec![
        Span::styled(head, theme.style(Role::Text)),
        Span::styled(rest, theme.style(role)),
    ]);
    if selected {
        line.style(theme.style(Role::Selected))
    } else {
        line
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn key(inspector: &mut Inspector, c: char) -> Vec<Event> {
        inspector.key(Key::plain(KeyCode::Char(c)), &Keymap::defaults())
    }

    /// What the core is asked, by name: its events are not comparable.
    fn asked(inspector: &mut Inspector, c: char) -> String {
        format!("{:?}", key(inspector, c))
    }

    #[test]
    fn r_asks_again() {
        assert_eq!(asked(&mut Inspector::default(), 'r'), "[Inspect(Again)]");
    }

    #[test]
    fn x_in_the_panel_gives_up_what_has_taken_a_while() {
        let mut inspector = Inspector {
            panel: true,
            ..Inspector::default()
        };
        assert_eq!(asked(&mut inspector, 'x'), "[]");
        inspector.since = Instant::now()
            .checked_sub(SLOW)
            .map(|since| ("c.a".to_owned(), since));
        assert_eq!(asked(&mut inspector, 'x'), "[Inspect(GiveUp)]");
    }

    #[test]
    fn what_wraps_hangs_two_further_in() {
        let lines = wrap_hanging("aaa overridden: none", 18);
        assert!(lines.len() > 1, "{lines:?}");
        assert!(lines[1..].iter().all(|l| l.starts_with("  ")), "{lines:?}");
    }

    #[test]
    fn half_a_binding_does_not_outlive_the_next_key() {
        let mut inspector = Inspector::default();
        assert_eq!(asked(&mut inspector, 'g'), "[]");
        inspector.key(Key::plain(KeyCode::Down), &Keymap::defaults());
        assert_eq!(asked(&mut inspector, 'g'), "[]", "a new first half");
        assert_eq!(asked(&mut inspector, 'g'), "[Inspect(First)]");
    }

    #[test]
    fn x_gives_up_only_what_has_taken_a_while() {
        let mut inspector = Inspector::default();
        assert_eq!(asked(&mut inspector, 'x'), "[]");
        inspector.since = Some(("c.a".to_owned(), Instant::now()));
        assert_eq!(asked(&mut inspector, 'x'), "[]");
        inspector.since = Instant::now()
            .checked_sub(SLOW)
            .map(|since| ("c.a".to_owned(), since));
        assert_eq!(asked(&mut inspector, 'x'), "[Inspect(GiveUp)]");
    }

    #[test]
    fn a_narrow_screen_keeps_v_esc_and_the_uncommitted_changes() {
        let footer = footer("", 38);
        assert!(footer.ends_with("v reveal  esc leave"), "{footer}");
        assert!(footer.width() <= 38);
        assert_eq!(super::footer("abc", 20), "v reveal  esc leave");
        let view = InspectorView {
            machine: "a-rather-long-machine".to_owned(),
            attribute: String::new(),
            source: Some("rev 9f3c2a1 + uncommitted changes".to_owned()),
            tree: auspex_domain::inspect::Rows {
                rows: Vec::new(),
                cursor: 0,
            },
            selected: String::new(),
            filter: String::new(),
            panel: None,
            files: None,
            compare: None,
            evaluating: None,
            notice: None,
            loading: false,
        };
        let title = title(&view, 38);
        assert!(title.contains("+ uncommitted changes"), "{title}");
        assert!(title.width() <= 38, "{title}");
    }

    #[test]
    fn wrapped_lines_keep_their_indentation() {
        assert_eq!(wrap_indented("  aaa bbb", 6), ["  aaa", "  bbb"]);
    }
}
