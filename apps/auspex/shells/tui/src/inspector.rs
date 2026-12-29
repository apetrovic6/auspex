//! The config inspector (`i`) on screen: its keys and its drawing. What the tree holds and
//! what a key does to it are the core's; this keeps only what is typed and scrolled here.

use std::time::Instant;

use auspex_core::{Event, InspectEvent, InspectorView};
use auspex_domain::inspect::{Row, RowKind};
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

/// The shell's own state of the view.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Inspector {
    /// `/` is open: printable keys are the filter's.
    pub typing: bool,
    /// The filter as typed.
    filter: String,
    /// The first key of a two-key binding.
    pending: Vec<Key>,
    /// The first row shown.
    top: usize,
    /// The rows the last frame showed, for paging.
    page: usize,
    /// What is being evaluated and since when, for the progress line.
    since: Option<(String, Instant)>,
}

fn send(event: InspectEvent) -> Vec<Event> {
    vec![Event::Inspect(event)]
}

impl Inspector {
    /// One key while the view is open.
    pub fn key(&mut self, key: Key, keymap: &Keymap) -> Vec<Event> {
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
            KeyCode::Left => return send(InspectEvent::Collapse),
            KeyCode::Esc if !self.filter.is_empty() => {
                self.filter.clear();
                return send(InspectEvent::Filter(String::new()));
            }
            KeyCode::Esc => return send(InspectEvent::Close),
            KeyCode::Char('v') if !key.ctrl => return send(InspectEvent::Reveal),
            _ => {}
        }
        let mut keys = std::mem::take(&mut self.pending);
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
            Some(Action::Detail) => send(InspectEvent::Expand),
            _ => match key.text() {
                Some('l') => send(InspectEvent::Expand),
                Some('h') => send(InspectEvent::Collapse),
                _ => Vec::new(),
            },
        }
    }

    /// The view, over the whole of `area`.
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
        let title = format!(
            " config: {} · {} ",
            view.machine,
            view.source.as_deref().unwrap_or("revision not known yet")
        );
        let block = Block::default()
            .borders(Borders::ALL)
            .title(Span::styled(
                cut(&title, usize::from(area.width.saturating_sub(2))),
                theme.style(Role::Title),
            ))
            .border_style(theme.style(Role::Dim))
            .style(theme.base());
        let inner = block.inner(area);
        frame.render_widget(block, area);
        let width = usize::from(inner.width);
        let height = usize::from(inner.height);

        // The path, the tree, a rule, the value, the progress and the keys.
        let detail_rows = DETAIL_ROWS.min(height / 4);
        self.page = height.saturating_sub(detail_rows + 4).max(1);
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
        lines.push(Line::from(Span::styled(
            "─".repeat(width),
            theme.style(Role::Dim),
        )));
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
                    .flat_map(|l| wrap(l, width.max(1)))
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
        lines.push(self.progress(view, theme, ticks, now, width));
        let keys = if self.typing {
            format!("filter: {}_  (enter keep, esc clear)", self.filter)
        } else {
            let filtered = if view.filter.is_empty() {
                String::new()
            } else {
                format!("[{}] ", view.filter)
            };
            format!("{filtered}enter open  ← close  / filter  r again  v reveal  esc leave")
        };
        lines.push(Line::from(Span::styled(
            cut(&keys, width),
            theme.style(Role::Dim),
        )));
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
        let Some(node) = &view.evaluating else {
            self.since = None;
            return Line::default();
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
        let text = format!(
            "{} {what} ({} s)",
            spinner(ticks),
            now.saturating_duration_since(since).as_secs()
        );
        Line::from(Span::styled(cut(&text, width), theme.style(Role::Warning)))
    }

    /// Forgets the last view's filter and scrolling.
    pub fn reset(&mut self) {
        *self = Self::default();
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
